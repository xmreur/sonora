//! Animated covers (Apple Motion) — old `<video>` HLS loops → GStreamer.
//!
//! Some albums ship motion renditions from the catalog's `editorialVideo`
//! field: short muted HLS loops. The old web build played one `<video>`
//! element per visible surface — fullscreen cover, immersive cover,
//! immersive background, album-detail head (the bar tile was deliberately
//! static: one less decoder for a 200px surface) — with the static cover
//! underneath showing through every failure.
//!
//! This port keeps that shape: one `playbin3` pipeline per distinct HLS
//! URL (fullscreen, immersive cover, and immersive background share it),
//! hardware decode where available, capped at the source's own 768px /
//! 24fps into an `appsink`, drained by the frame tick into one egui
//! texture. Render sites *demand* their slot each frame; `tick` sweeps what nobody asked for,
//! drains bus messages and frames, and follows playback state (the album
//! detail head free-runs, like the old detail video). Any failure — no
//! GStreamer, no HLS demux, no decoder, a stream error — tears the slot
//! down and the static cover shows through (`motionFailed` in the old app).
//!
//! Manifest URLs are session-cached and persisted for 30 days
//! (`sonora-motion-urls-v1` in the old localStorage). One album stores a
//! single manifest; song keys alias that entry, so a twelve-track album
//! does not keep twelve copies. Segments still stream. A transient fetch
//! failure is not a "no motion art" answer: it stays out of that cache
//! and retries on a short cooldown, so starting offline no longer hides
//! the animation for a month.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use apple_music_core::models::MotionArtwork;
use egui::{Color32, ColorImage, TextureHandle, TextureOptions};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use crate::backend::Backend;

/// Manifest cache TTL (old `MOTION_TTL_MS`): 30 days.
const TTL_MS: u64 = 30 * 24 * 3600 * 1000;
/// A transient manifest failure (offline, token refresh, 5xx) is retried
/// after this cooldown. It must never be cached as "no motion art" for the
/// full TTL — an offline start used to hide the animated cover for a month.
const RETRY_MS: u64 = 60_000;
/// Decode target height (width follows the source aspect) and frame rate.
/// Apple's square motion renditions are 768×768 at 24 fps — every cached
/// manifest and the HLS itself say so — and decoding below that was the
/// visible softness in animated covers. The stage draws the frame as a
/// vertex-alpha mesh, so a frame only costs one copy and one upload.
const FRAME_HEIGHT: i32 = 768;
const FRAME_RATE: (i32, i32) = (24, 1);
/// Repaint cadence while a slot is running: a little faster than the video,
/// so every decoded frame is pulled instead of being dropped by the
/// single-buffer appsink.
const FRAME_MS: u64 = 33;

/// The surfaces that can show motion (old slot names minus `np`/`detail`'s
/// ad-hoc element: everything here is demand-driven).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    /// Classic fullscreen cover (`#fsCoverVideo`).
    Fs,
    /// Immersive foreground cover (`#imCoverVideo`).
    Im,
    /// Immersive background (`#imBgVideo`).
    ImBg,
    /// Album-detail head (`#detailMotionVideo`).
    Detail,
}

/// One cached manifest (or a negative "no motion art" result), timestamped
/// for the 30-day disk TTL.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CacheEntry {
    #[serde(default)]
    m: Option<MotionArtwork>,
    at: u64,
    /// Another key that holds `m`. Song keys point at the album key so
    /// the manifest JSON is stored once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

/// `a:<album>` when the album is known, else `s:<song>`.
pub fn cache_key(song_id: &str, album_id: Option<&str>) -> String {
    match album_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(album) => format!("a:{album}"),
        None => format!("s:{song_id}"),
    }
}

/// A surface that wants a frame. Several slots showing the same URL share
/// one [`Decoder`] instead of each running a playbin.
struct SlotView {
    /// Cache key (`s:<song>` / `a:<album>`). A mismatch restarts the slot.
    key: String,
    url: String,
    /// Set by render sites each frame, cleared by the next sweep.
    demanded: bool,
    /// Album-detail head keeps looping while the track is paused.
    free_run: bool,
}

/// One decode of one HLS URL. Slots that show it clone `tex`.
struct Decoder {
    /// Wrapper we poll for bus messages (EOS → loop, Error → teardown).
    wrap: gst::Pipeline,
    /// The `playbin3` child (uri + sinks live here).
    play: gst::Element,
    sink: gst_app::AppSink,
    /// Last applied run state, so a steady frame does not call `set_state`.
    playing: bool,
    tex: Option<TextureHandle>,
    /// Texture pixel size (cover-crop math at paint time).
    size: [usize; 2],
}

impl Decoder {
    /// Tear the pipeline down cleanly (GStreamer wants NULL before free)
    /// and return reclaimed glibc pages to the OS.
    fn stop(self) {
        let _ = self.wrap.set_state(gst::State::Null);
        drop(self.tex);
        drop(self.sink);
        drop(self.play);
        drop(self.wrap);
        shell::trim_allocator();
    }
}

/// Animated-cover state for the whole app (fetch cache + running slots).
pub struct MotionUi {
    /// GStreamer init state, initialized lazily on first decoder demand so
    /// plugin registries and GLib buffers stay unloaded until needed.
    gst_ok: Option<bool>,
    slots: HashMap<Slot, SlotView>,
    /// Running pipelines, keyed by the HLS URL.
    decoders: HashMap<String, Decoder>,
    /// Session manifest cache, seeded from disk at startup; `None` = the
    /// catalog has no motion art for this key (also cached, like the old
    /// `motionCache.set(key, null)`).
    art: HashMap<String, CacheEntry>,
    inflight: HashSet<String>,
    /// Transient fetch failures, keyed by cache key: retry after
    /// [`RETRY_MS`] instead of persisting a negative result.
    retry_at: HashMap<String, u64>,
    tx: Sender<(String, Result<shell::commands::MotionFetch, String>)>,
    rx: Receiver<(String, Result<shell::commands::MotionFetch, String>)>,
    /// Last song the fetch driver saw (old `motionTrackId`).
    track: Option<String>,
    /// A UI frame ran since the last tick. Logic-only ticks (minimized or
    /// occluded) must not treat "not demanded yet this frame" as "gone".
    ui_since_tick: bool,
    /// Stage timings (ms, EMA) for SONORA_PERF diagnostics.
    perf_pull: f32,
    perf_copy: f32,
    perf_upload: f32,
}

impl MotionUi {
    /// Load the manifest cache; GStreamer itself initializes lazily on the
    /// first `demand()` with a URL (still on the main UI thread).
    pub fn new() -> Self {
        let (tx, rx) = channel();
        Self {
            gst_ok: None,
            slots: HashMap::new(),
            decoders: HashMap::new(),
            art: load_disk(),
            inflight: HashSet::new(),
            retry_at: HashMap::new(),
            tx,
            rx,
            track: None,
            ui_since_tick: false,
            perf_pull: 0.0,
            perf_copy: 0.0,
            perf_upload: 0.0,
        }
    }

    fn ensure_gst(&mut self) -> bool {
        *self.gst_ok.get_or_insert_with(|| {
            // Packaged installs (Windows setup, macOS .app) ship the runtime;
            // point GStreamer at their plugin dirs before the first init.
            crate::gst_bundle::ensure_plugin_path();
            if gstreamer::init().is_ok() {
                prefer_lightweight_video_decoders();
                true
            } else {
                false
            }
        })
    }

    /// Tear down every active GStreamer decoder (e.g. when minimized to tray).
    pub fn release_all(&mut self) {
        self.slots.clear();
        for (_, dec) in self.decoders.drain() {
            dec.stop();
        }
    }

    /// The UI pass is about to demand slots. `tick` only sweeps after this.
    pub fn note_ui_frame(&mut self) {
        self.ui_since_tick = true;
    }

    /// Manifest url for a surface, square-first with the tall fallback
    /// (old `motionUrlFor`: detail only ever took the square rendition).
    pub fn url(&self, key: &str, slot: Slot) -> Option<String> {
        if self.gst_ok == Some(false) {
            return None;
        }
        manifest(&self.art, key).and_then(|m| pick_url(m, slot))
    }

    pub(crate) fn cached(&self, key: &str) -> bool {
        self.art.contains_key(key)
    }

    /// Kick the catalog fetch for `key` unless it is cached or already in
    /// flight (old `fetchMotion`, session- and disk-cached). Results land
    /// through the channel and are drained on the next `tick`.
    pub fn ensure_art(
        &mut self,
        ctx: &egui::Context,
        backend: &Backend,
        key: &str,
        song: Option<String>,
        album: Option<String>,
    ) {
        if self.gst_ok == Some(false) || self.art.contains_key(key) {
            return;
        }
        if self.retry_at.get(key).is_some_and(|at| now_ms() < *at) {
            return;
        }
        if !self.inflight.insert(key.to_owned()) {
            return;
        }
        let tx = self.tx.clone();
        let state = backend.state.clone();
        let ctx = ctx.clone();
        let key = key.to_owned();
        backend.spawn(async move {
            let m = shell::commands::motion_artwork(&state, song, album).await;
            let _ = tx.send((key, m));
            ctx.request_repaint();
        });
    }

    /// Track-change driver (old `autoFetchMotion`): adopt the new id and,
    /// when animated covers are on, fetch its manifest for the overlay
    /// slots. Toggling the setting never fetches — the URL must already be
    /// in cache, exactly like the old "re-offer when we hold the URL".
    pub fn note_track(
        &mut self,
        ctx: &egui::Context,
        backend: &Backend,
        song_id: Option<&str>,
        key: Option<&str>,
        album: Option<&str>,
        fetch: bool,
    ) {
        let key = key.map(str::to_owned);
        let changed = self.track != key;
        self.track = key.clone();
        if !fetch {
            return;
        }
        let Some(key) = key else {
            return;
        };
        let album = album
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // Album fetches skip the per-song catalog hop. A song id is only
        // needed when we do not yet know which album it belongs to.
        let song = album.is_none().then(|| song_id.unwrap_or("").to_owned());
        let song = song.filter(|s| !s.is_empty());
        // A manifest that failed transiently (offline start) is retried
        // while the same track still plays; `ensure_art` throttles it.
        if changed || self.retry_at.contains_key(&key) {
            self.ensure_art(ctx, backend, &key, song, album);
        }
    }

    /// Keep one manifest per album. A song key becomes a link to `a:<id>`.
    fn store_hit(&mut self, key: &str, hit: shell::commands::MotionFetch, now: u64) {
        let Some(album) = hit
            .album_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            self.art.insert(
                key.to_owned(),
                CacheEntry {
                    m: hit.art,
                    at: now,
                    link: None,
                },
            );
            return;
        };
        let akey = format!("a:{album}");
        self.art.insert(
            akey.clone(),
            CacheEntry {
                m: hit.art,
                at: now,
                link: None,
            },
        );
        if key != akey {
            self.art.insert(
                key.to_owned(),
                CacheEntry {
                    m: None,
                    at: now,
                    link: Some(akey),
                },
            );
        }
    }

    /// Drop a slot. The shared decoder goes with it only when nothing else
    /// is still showing that URL.
    fn release(&mut self, slot: Slot) {
        let Some(view) = self.slots.remove(&slot) else {
            return;
        };
        if self.slots.values().any(|v| v.url == view.url) {
            return;
        }
        if let Some(dec) = self.decoders.remove(&view.url) {
            dec.stop();
        }
    }

    /// Record that a surface wants `slot` running for `key`. A different
    /// key/url detaches the slot; a missing url leaves the static cover.
    /// Slots that ask for the same URL share one pipeline.
    pub fn demand(&mut self, slot: Slot, key: &str, url: Option<&str>) {
        if self.gst_ok == Some(false) {
            return;
        }
        let Some(url) = url else {
            self.release(slot);
            return;
        };
        if !self.ensure_gst() {
            return;
        }
        if let Some(view) = self.slots.get_mut(&slot) {
            if view.key == key && view.url == url {
                view.demanded = true;
                return;
            }
        }
        self.release(slot);
        if !self.decoders.contains_key(url) {
            match start(url) {
                Ok(dec) => {
                    self.decoders.insert(url.to_owned(), dec);
                }
                Err(e) => {
                    eprintln!("motion: {slot:?} start failed: {e}");
                    return;
                }
            }
        }
        self.slots.insert(
            slot,
            SlotView {
                key: key.to_owned(),
                url: url.to_owned(),
                demanded: true,
                free_run: slot == Slot::Detail,
            },
        );
    }

    /// The slot's current frame for `key` — `None` while decoding, after a
    /// failure, or when the slot belongs to a different key (a stale frame
    /// from the previous track must never paint).
    pub fn tex(&self, slot: Slot, key: &str) -> Option<TextureHandle> {
        let view = self.slots.get(&slot).filter(|st| st.key == key)?;
        self.decoders.get(&view.url).and_then(|dec| dec.tex.clone())
    }

    /// Stage timings (ms, EMA) for the perf overlay.
    pub fn perf(&self) -> (f32, f32, f32) {
        (self.perf_pull, self.perf_copy, self.perf_upload)
    }

    /// Pixel size of the slot's texture, for cover-UV painting.
    pub fn tex_size(&self, slot: Slot, key: &str) -> Option<[usize; 2]> {
        let view = self.slots.get(&slot).filter(|st| st.key == key)?;
        self.decoders.get(&view.url).map(|dec| dec.size)
    }

    /// Per-frame maintenance, before the UI renders: sweep slots no
    /// surface demanded last frame, land fetched manifests, drain bus
    /// messages (loop on EOS, tear down on error), pull fresh frames into
    /// textures, follow playback state, and keep the repaint cadence.
    pub fn tick(&mut self, ctx: &egui::Context, playing: bool) {
        if self.gst_ok == Some(false) {
            return;
        }
        // Sweep only after a UI frame. A logic-only tick (window hidden)
        // never demands, and clearing the flag there would delete the
        // pipeline before the next paint.
        if self.ui_since_tick {
            let stale: Vec<Slot> = self
                .slots
                .iter()
                .filter(|(_, st)| !st.demanded)
                .map(|(s, _)| *s)
                .collect();
            for s in stale {
                self.release(s);
            }
            for st in self.slots.values_mut() {
                st.demanded = false;
            }
            self.ui_since_tick = false;
        }

        // Land finished manifest fetches (and persist the cache). A
        // transient failure is not a negative result: keep it out of the
        // 30-day cache and retry after a cooldown.
        let mut landed = false;
        while let Ok((key, m)) = self.rx.try_recv() {
            self.inflight.remove(&key);
            let now = now_ms();
            match m {
                Ok(hit) => {
                    self.store_hit(&key, hit, now);
                    self.retry_at.remove(&key);
                    landed = true;
                }
                Err(e) => {
                    eprintln!("motion: manifest fetch failed for {key}: {e}");
                    self.retry_at.insert(key, now.saturating_add(RETRY_MS));
                }
            }
        }
        if landed {
            save_disk(&self.art);
        }

        let mut dead: Vec<String> = Vec::new();
        let (mut t_pull, mut t_copy, mut t_upload) = (0.0f32, 0.0f32, 0.0f32);
        for (url, dec) in self.decoders.iter_mut() {
            // Bus: loop the short at EOS; a stream error drops the decoder
            // to the static fallback (the next demand builds a fresh one).
            if let Some(bus) = dec.wrap.bus() {
                while let Some(msg) = bus.pop() {
                    match msg.view() {
                        gstreamer::message::MessageView::Eos(_) => {
                            let _ = dec.play.seek_simple(
                                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                                gst::ClockTime::ZERO,
                            );
                        }
                        gstreamer::message::MessageView::Error(e) => {
                            eprintln!(
                                "motion: stream error: {} | debug: {}",
                                e.error().message(),
                                e.debug().unwrap_or_default()
                            );
                            dead.push(url.clone());
                        }
                        _ => {}
                    }
                }
            }
            if dead.iter().any(|d| d == url) {
                continue;
            }

            // Latest sample only. Earlier ones are dropped without a copy;
            // the paint shows a single frame.
            let pull_at = std::time::Instant::now();
            let mut last = None;
            while let Some(sample) = dec.sink.try_pull_sample(gst::ClockTime::ZERO) {
                last = Some(sample);
            }
            if last.is_none() {
                last = dec.sink.try_pull_preroll(gst::ClockTime::ZERO);
            }
            t_pull += pull_at.elapsed().as_secs_f32() * 1000.0;
            if let Some(sample) = last {
                let copy_at = std::time::Instant::now();
                if let Some(img) = extract_square_frame(&sample) {
                    let size = img.size;
                    t_copy += copy_at.elapsed().as_secs_f32() * 1000.0;
                    let upload_at = std::time::Instant::now();
                    let img = Arc::new(img);
                    dec.size = size;
                    if let Some(tex) = dec.tex.as_mut() {
                        tex.set(img, TextureOptions::default());
                    } else {
                        dec.tex = Some(ctx.load_texture("motion", img, TextureOptions::default()));
                    }
                    t_upload += upload_at.elapsed().as_secs_f32() * 1000.0;
                }
            }

            // Follow playback like the old videos did. Detail free-runs,
            // so a shared URL plays when any attached slot wants motion.
            let desired = self
                .slots
                .values()
                .any(|view| view.url == *url && (view.free_run || playing));
            if dec.playing != desired {
                dec.playing = desired;
                let state = if desired {
                    gst::State::Playing
                } else {
                    gst::State::Paused
                };
                let _ = dec.wrap.set_state(state);
            }
        }
        for url in dead {
            if let Some(dec) = self.decoders.remove(&url) {
                dec.stop();
            }
            self.slots.retain(|_, view| view.url != url);
        }

        let ema = |old: f32, new: f32| old + (new - old) * 0.1;
        self.perf_pull = ema(self.perf_pull, t_pull);
        self.perf_copy = ema(self.perf_copy, t_copy);
        self.perf_upload = ema(self.perf_upload, t_upload);

        // While anything runs, keep a 10fps-ish repaint cadence (paused
        // slots show their preroll frame and need no repaints).
        if self.decoders.values().any(|dec| dec.playing) {
            ctx.request_repaint_after(Duration::from_millis(FRAME_MS));
        }
    }
}

impl Default for MotionUi {
    fn default() -> Self {
        Self::new()
    }
}

/// Square-first url per slot (old `motionUrlFor` minus the dead `np`).
fn pick_url(m: &MotionArtwork, slot: Slot) -> Option<String> {
    match slot {
        Slot::Detail => m.square_hls.clone(),
        _ => m.square_hls.clone().or_else(|| m.tall_hls.clone()),
    }
}

/// Build one `playbin3` pipeline: decoded video → square RGBA at
/// [`FRAME_HEIGHT`] / [`FRAME_RATE`] into a paced appsink, audio discarded.
/// Starts paused; `tick` promotes it.
fn start(url: &str) -> Result<Decoder, String> {
    let make = |n: &str| {
        gst::ElementFactory::make(n)
            .build()
            .map_err(|e| format!("{n}: {e}"))
    };
    // Stills are Apple's `{w}x{h}bb` center square. Tall motion (3:4) must
    // be cropped the same way before scale, or videoscale letterboxes it
    // and the cover looks narrower than the still.
    let crop = gst::ElementFactory::make("aspectratiocrop")
        .property("aspect-ratio", gst::Fraction::new(1, 1))
        .build()
        .map_err(|e| format!("aspectratiocrop: {e}"))?;
    let caps_sq = gst::Caps::builder("video/x-raw")
        .field("width", FRAME_HEIGHT)
        .field("height", FRAME_HEIGHT)
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let caps_r = gst::Caps::builder("video/x-raw")
        .field("framerate", gst::Fraction::new(FRAME_RATE.0, FRAME_RATE.1))
        .build();
    let caps_c = gst::Caps::builder("video/x-raw")
        .field("format", "RGBA")
        .build();
    let scale = make("videoscale")?;
    scale.set_property("add-borders", false);
    let f_sq = make("capsfilter")?;
    f_sq.set_property("caps", caps_sq);
    let rate = make("videorate")?;
    let f_r = make("capsfilter")?;
    f_r.set_property("caps", caps_r);
    let conv = make("videoconvert")?;
    let f_c = make("capsfilter")?;
    f_c.set_property("caps", caps_c);
    let sink = gst_app::AppSink::builder()
        .name("motion-sink")
        .max_buffers(1)
        .drop(true)
        .enable_last_sample(false)
        .sync(true)
        .build();

    let video = gst::Bin::new();
    for el in [&crop, &scale, &f_sq, &rate, &f_r, &conv, &f_c] {
        video.add(el).map_err(|e| format!("bin add: {e}"))?;
    }
    video.add(&sink).map_err(|e| format!("bin add: {e}"))?;
    crop.link(&scale)
        .and_then(|_| scale.link(&f_sq))
        .and_then(|_| f_sq.link(&rate))
        .and_then(|_| rate.link(&f_r))
        .and_then(|_| f_r.link(&conv))
        .and_then(|_| conv.link(&f_c))
        .and_then(|_| f_c.link(&sink))
        .map_err(|e| format!("link: {e}"))?;
    let target = crop
        .static_pad("sink")
        .ok_or_else(|| "aspectratiocrop has no sink pad".to_string())?;
    let ghost = gst::GhostPad::with_target(&target).map_err(|e| format!("ghost pad: {e}"))?;
    video.add_pad(&ghost).map_err(|e| format!("add pad: {e}"))?;

    let audio = make("fakesink")?;
    audio.set_property("sync", false);
    audio.set_property("async", false);
    let play = gst::ElementFactory::make("playbin3")
        .property("uri", url)
        .property("video-sink", &video)
        .property("audio-sink", &audio)
        .build()
        .map_err(|e| format!("playbin3: {e}"))?;
    // Video only: the cover is muted, and an audio decoder plus its queue
    // is pure overhead. Missing properties are skipped so an older
    // playbin3 still starts.
    set_str(&play, "flags", "video");
    set_str(&play, "buffer-duration", "1000000000");
    set_str(&play, "buffer-size", "1048576");
    // element-setup runs on the streaming thread, so the handler has to be
    // the thread-safe connect, not connect_local.
    play.connect("element-setup", false, |values| {
        let element = values.get(1)?.get::<gst::Element>().ok()?;
        limit_pipeline_memory(&element);
        None
    });
    let wrap = gst::Pipeline::new();
    // `deep-element-added` reaches inside `uridecodebin3`/`decodebin3` where
    // `playbin3::element-setup` misses `avdec_h264` and `multiqueue`.
    wrap.connect_deep_element_added(|_, _, element| {
        limit_pipeline_memory(element);
    });
    wrap.add(&play).map_err(|e| format!("pipeline add: {e}"))?;
    wrap.set_state(gst::State::Paused)
        .map_err(|e| format!("state: {e}"))?;

    Ok(Decoder {
        wrap,
        play,
        sink,
        playing: false,
        tex: None,
        size: [0, 0],
    })
}

/// On Linux, GPU video decoders (`nvh264dec`, `vulkanh264dec`, VAAPI) pull
/// CUDA/Vulkan/VA contexts (+100–160 MB RSS) only to download every 768p@24fps
/// cover frame back to CPU RAM for `appsink`. When `avdec_h264` is installed,
/// demote those heavy GPU decoders to `Rank::NONE` so `playbin3` uses single-
/// threaded CPU libav (~10 MB RSS, <1% CPU) without ever dlopening libcuda.
#[cfg(target_os = "linux")]
fn prefer_lightweight_video_decoders() {
    let reg = gst::Registry::get();
    if reg
        .find_feature("avdec_h264", gst::ElementFactory::static_type())
        .is_none()
    {
        return;
    }
    for name in [
        "nvh264dec",
        "nvh265dec",
        "nvh264sldec",
        "nvh265sldec",
        "vah264dec",
        "vah265dec",
        "vaapih264dec",
        "vaapih265dec",
        "vaapidecodebin",
        "vulkanh264dec",
        "vulkanh265dec",
    ] {
        if let Some(feat) = reg.find_feature(name, gst::ElementFactory::static_type()) {
            feat.set_rank(gst::Rank::NONE);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn prefer_lightweight_video_decoders() {}

/// Set a GObject property from a string when the element actually has it.
fn set_str(element: &gst::Element, name: &str, value: &str) {
    if element.find_property(name).is_some() {
        element.set_property_from_str(name, value);
    }
}

/// Shrink the queues and decoder thread pools playbin inserts. Adaptive
/// demuxers keep 30s of segments and FFmpeg `avdec_*` defaults to `nproc`
/// frame-decode threads (~60-100 MB DPB on 16-core hosts); a 768p@24fps
/// cover loop only needs 1 thread and a short lookahead.
fn limit_pipeline_memory(element: &gst::Element) {
    if let Some(factory) = element.factory() {
        let name = factory.name();
        if name == "queue" || name == "queue2" {
            set_str(element, "max-size-buffers", "4");
            set_str(element, "max-size-bytes", "2097152");
            set_str(element, "max-size-time", "1000000000");
        } else if name == "multiqueue" {
            set_str(element, "max-size-bytes", "2097152");
            set_str(element, "max-size-time", "1000000000");
        } else if name.starts_with("avdec_") {
            set_str(element, "max-threads", "1");
        }
    }
    set_str(element, "max-buffering-time", "1000000000");
}

/// Copy and center-crop one RGBA frame directly into a square `ColorImage`
/// in a single allocation (no persistent `scratch` + per-frame clone).
fn extract_square_frame(sample: &gst::Sample) -> Option<ColorImage> {
    let caps = sample.caps()?;
    let structure = caps.structure(0)?;
    let w = structure.get::<i32>("width").ok()? as usize;
    let h = structure.get::<i32>("height").ok()? as usize;
    let buf = sample.buffer()?;
    let map = buf.map_readable().ok()?;
    let row = w.checked_mul(4)?;
    if w == 0 || h == 0 || map.len() < h * row {
        return None;
    }
    let stride = buf
        .meta::<gst_video::VideoMeta>()
        .and_then(|m| m.stride().first().copied())
        .map(|s| s.unsigned_abs() as usize)
        .filter(|s| *s >= row && h * *s <= map.len())
        .unwrap_or(row);
    crop_rgba_rows(&map, w, h, stride)
}

fn crop_rgba_rows(raw: &[u8], w: usize, h: usize, stride: usize) -> Option<ColorImage> {
    let row = w.checked_mul(4)?;
    if w == 0 || h == 0 || stride < row || raw.len() < h.checked_mul(stride)? {
        return None;
    }
    let s = w.min(h);
    let ox = (w - s) / 2;
    let oy = (h - s) / 2;
    let mut pixels = Vec::with_capacity(s * s);
    for y in 0..s {
        let start = (oy + y) * stride + ox * 4;
        let end = start + s * 4;
        if end > raw.len() {
            return None;
        }
        // SAFETY: caps are RGBA and bounds were checked; Color32 is repr(C) 4×u8.
        let px =
            unsafe { std::slice::from_raw_parts(raw[start..end].as_ptr() as *const Color32, s) };
        pixels.extend_from_slice(px);
    }
    Some(ColorImage {
        size: [s, s],
        source_size: egui::vec2(s as f32, s as f32),
        pixels,
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `~/.config/sonora/motion-urls.json` (old `sonora-motion-urls-v1`).
fn disk_path() -> Option<PathBuf> {
    shell::paths::app_config_dir().map(|d| d.join("motion-urls.json"))
}

fn manifest<'a>(art: &'a HashMap<String, CacheEntry>, key: &str) -> Option<&'a MotionArtwork> {
    let entry = art.get(key)?;
    if let Some(link) = entry.link.as_deref() {
        return art.get(link).and_then(|target| target.m.as_ref());
    }
    entry.m.as_ref()
}

fn motion_sig(m: &MotionArtwork) -> (String, String, String) {
    (
        m.square_hls.clone().unwrap_or_default(),
        m.tall_hls.clone().unwrap_or_default(),
        m.square_small_hls.clone().unwrap_or_default(),
    )
}

/// Identical manifests collapse onto one body. An `a:` key wins so every
/// song of that album aliases the album entry.
fn compact(mut map: HashMap<String, CacheEntry>) -> HashMap<String, CacheEntry> {
    let mut groups: HashMap<(String, String, String), Vec<String>> = HashMap::new();
    for key in map.keys().cloned().collect::<Vec<_>>() {
        let Some(m) = manifest(&map, &key) else {
            continue;
        };
        groups.entry(motion_sig(m)).or_default().push(key);
    }
    for mut keys in groups.into_values() {
        if keys.len() < 2 {
            continue;
        }
        keys.sort();
        let canon = keys
            .iter()
            .find(|k| k.starts_with("a:"))
            .cloned()
            .unwrap_or_else(|| keys[0].clone());
        let at = map.get(&canon).map(|e| e.at).unwrap_or(0);
        let body = manifest(&map, &canon).cloned();
        map.insert(
            canon.clone(),
            CacheEntry {
                m: body,
                at,
                link: None,
            },
        );
        for key in keys {
            if key == canon {
                continue;
            }
            let at = map.get(&key).map(|e| e.at).unwrap_or(0);
            map.insert(
                key,
                CacheEntry {
                    m: None,
                    at,
                    link: Some(canon.clone()),
                },
            );
        }
    }
    map
}

fn load_disk() -> HashMap<String, CacheEntry> {
    let Some(p) = disk_path() else {
        return HashMap::new();
    };
    let Ok(raw) = std::fs::read_to_string(p) else {
        return HashMap::new();
    };
    let Ok(map) = serde_json::from_str::<HashMap<String, CacheEntry>>(&raw) else {
        return HashMap::new();
    };
    let map = compact(map);
    let now = now_ms();
    // A persisted `None` is not trusted across launches: it may be an
    // offline failure cached by an older build, and re-checking costs one
    // catalog request. Within a session it still suppresses repeats.
    // Links stay only while their album (or canonical) body is still fresh.
    let bodies: HashSet<String> = map
        .iter()
        .filter(|(_, e)| e.link.is_none() && e.m.is_some() && fresh(e.at, now))
        .map(|(k, _)| k.clone())
        .collect();
    map.into_iter()
        .filter(|(k, e)| {
            if e.link.is_none() {
                bodies.contains(k)
            } else {
                fresh(e.at, now) && e.link.as_ref().is_some_and(|link| bodies.contains(link))
            }
        })
        .collect()
}

/// A disk entry survives until the old 30-day TTL passes.
fn fresh(at: u64, now: u64) -> bool {
    now.saturating_sub(at) <= TTL_MS
}

fn save_disk(art: &HashMap<String, CacheEntry>) {
    let Some(p) = disk_path() else {
        return;
    };
    let art = compact(art.clone());
    let Ok(raw) = serde_json::to_string_pretty(&art) else {
        return;
    };
    let _ = std::fs::write(p, raw);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn art(square: Option<&str>, tall: Option<&str>, small: Option<&str>) -> MotionArtwork {
        MotionArtwork {
            square_hls: square.map(str::to_owned),
            tall_hls: tall.map(str::to_owned),
            square_small_hls: small.map(str::to_owned),
        }
    }

    #[test]
    fn url_prefers_square_and_falls_back_to_tall() {
        let both = art(Some("sq"), Some("tall"), Some("sm"));
        assert_eq!(pick_url(&both, Slot::Fs).as_deref(), Some("sq"));
        assert_eq!(pick_url(&both, Slot::Im).as_deref(), Some("sq"));
        assert_eq!(pick_url(&both, Slot::ImBg).as_deref(), Some("sq"));
        let tall_only = art(None, Some("tall"), None);
        assert_eq!(pick_url(&tall_only, Slot::Fs).as_deref(), Some("tall"));
        // The detail head never took the tall rendition (old detail video
        // used `m.square` only).
        assert_eq!(pick_url(&tall_only, Slot::Detail), None);
        assert_eq!(pick_url(&both, Slot::Detail).as_deref(), Some("sq"));
    }

    fn gray(v: u8) -> Color32 {
        Color32::from_rgba_unmultiplied(v, v, v, 255)
    }

    fn rgba_bytes(vals: &[u8]) -> Vec<u8> {
        vals.iter().flat_map(|&v| [v, v, v, 255]).collect()
    }

    #[test]
    fn crop_rgba_rows_centers_wide_and_tall() {
        // 4×2 wide frame: crop x∈{1,2} of both rows.
        let wide = rgba_bytes(&[0, 10, 20, 255, 0, 30, 40, 255]);
        let out = crop_rgba_rows(&wide, 4, 2, 4 * 4).unwrap();
        assert_eq!(out.size, [2, 2]);
        assert_eq!(out.pixels, vec![gray(10), gray(20), gray(30), gray(40)]);

        // Tall: 2×4, crop the center rows.
        let tall = rgba_bytes(&[0, 0, 1, 2, 3, 4, 0, 0]);
        let out = crop_rgba_rows(&tall, 2, 4, 2 * 4).unwrap();
        assert_eq!(out.size, [2, 2]);
        assert_eq!(out.pixels, vec![gray(1), gray(2), gray(3), gray(4)]);
    }

    #[test]
    fn crop_rgba_rows_handles_square_and_stride_padding() {
        // 2×2 square with 4 bytes of padding per row (stride = 12).
        let mut raw = Vec::new();
        raw.extend_from_slice(&rgba_bytes(&[7, 8]));
        raw.extend_from_slice(&[99; 4]);
        raw.extend_from_slice(&rgba_bytes(&[9, 10]));
        raw.extend_from_slice(&[99; 4]);
        let out = crop_rgba_rows(&raw, 2, 2, 12).unwrap();
        assert_eq!(out.size, [2, 2]);
        assert_eq!(out.pixels, vec![gray(7), gray(8), gray(9), gray(10)]);
    }

    #[test]
    fn disk_entries_expire_after_30_days() {
        assert!(fresh(1_000, 1_000 + TTL_MS - 1));
        assert!(!fresh(1_000, 1_000 + TTL_MS + 1));
        // Zero timestamps and forward clock skew never panic; a future
        // `at` just reads as not-yet-expired (old `now - at <= TTL`).
        assert!(fresh(0, 0));
        assert!(fresh(TTL_MS + 5, 0));
    }

    #[test]
    fn cache_entry_roundtrips_json() {
        let mut map = HashMap::new();
        map.insert(
            "s:abc".to_owned(),
            CacheEntry {
                m: Some(art(Some("sq"), None, Some("sm"))),
                at: 42,
                link: None,
            },
        );
        map.insert(
            "a:xyz".to_owned(),
            CacheEntry {
                m: None,
                at: 43,
                link: None,
            },
        );
        let raw = serde_json::to_string(&map).unwrap();
        let back: HashMap<String, CacheEntry> = serde_json::from_str(&raw).unwrap();
        assert_eq!(back["s:abc"].at, 42);
        assert!(back["s:abc"].m.as_ref().unwrap().square_hls.is_some());
        assert!(back["a:xyz"].m.is_none());
    }

    #[test]
    fn identical_motion_manifests_collapse_to_one_body() {
        let shared = art(Some("sq"), Some("tall"), None);
        let mut map = HashMap::new();
        for id in ["s:1", "s:2", "a:9"] {
            map.insert(
                id.to_owned(),
                CacheEntry {
                    m: Some(shared.clone()),
                    at: 7,
                    link: None,
                },
            );
        }
        map.insert(
            "s:other".to_owned(),
            CacheEntry {
                m: Some(art(Some("nope"), None, None)),
                at: 7,
                link: None,
            },
        );
        let map = compact(map);
        assert!(map["a:9"].m.is_some());
        assert_eq!(map["s:1"].link.as_deref(), Some("a:9"));
        assert_eq!(map["s:2"].link.as_deref(), Some("a:9"));
        assert!(map["s:1"].m.is_none());
        assert!(map["s:other"].m.is_some());
        assert!(map["s:other"].link.is_none());
        assert_eq!(
            manifest(&map, "s:1").and_then(|m| m.square_hls.as_deref()),
            Some("sq")
        );
        assert_eq!(cache_key("1", Some("9")), "a:9");
        assert_eq!(cache_key("1", None), "s:1");
    }
}
