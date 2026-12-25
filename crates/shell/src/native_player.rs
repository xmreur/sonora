//! Native Apple Music playback (no browser engine).
//!
//! In-process pipeline: `webPlayback` resolve → Widevine license → CENC
//! decrypt → local audio. This player also owns the shared status hub
//! that the UI poll, MPRIS/SMTC bridges, and notifications read.
//!
//! Queue/Next/Previous live here; per-track resolve + metadata stays in
//! the command layer (it owns the API client).

use apple_music_core::playback::QueueItem;
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::{Duration, Instant};

use am_playback::audio::{Decoded, FileDecoder, PrefixDecoder, SeekOutcome};
use am_playback::pcm_cache::PartWriter;
use am_playback::stream::ProgressiveCtx;

/// Samples per progressive chunklet (~9s of AAC audio each).
const CHUNK_SAMPLES: usize = 400;

/// Samples for the FIRST chunklet (~2s of AAC audio). First audio only needs
/// one decodable prefix: decrypting 400 CDM samples under the global CDM
/// lock before emitting anything wastes the slowest part of the pipeline.
/// `aligned_end` still rounds up to whole fragments, so steady state is
/// unaffected — only time-to-first-audio shrinks.
const FIRST_CHUNK_SAMPLES: usize = 100;

/// Mixer backlog cap: the decrypt pipeline waits instead of appending past
/// this many queued sources. Decrypt+decode run far faster than realtime, so
/// without backpressure a whole track's PCM piles into rodio's queue
/// (tens of MB) on top of the chunklets the engine already retains — and the
/// per-chunklet full-prefix re-decodes burst instead of spreading over
/// playback. 4 chunklets ≈ 36s of audio buffered: plenty for gapless play.
const MAX_QUEUED_SOURCES: usize = 4;

/// Samples decrypted in one seek jump (~9s of audio, matching a chunklet).
/// A seek outside the decoded timeline decrypts only this window instead of
/// every sample between the decode frontier and the target — the CDM call
/// is the expensive part, so a far seek costs one window, not one song.
const SEEK_JUMP_SAMPLES: usize = CHUNK_SAMPLES;

/// Start a seek jump this many samples before the target: sample↔time
/// rounding can otherwise land the first sample just after the target.
/// The engine then offsets into the chunk to resume exactly on the target.
const SEEK_PRIME_SAMPLES: usize = 8;

/// Rejection reason when a play request loses click-order ownership to a
/// newer one. Surfaced as an `Err` so awaiting chains unwind; every layer
/// (backend callers, UI catch) treats it as silent, never as a failure.
pub(crate) const SUPERSEDED_MSG: &str = "superseded by newer play";

/// Now-playing metadata attached to native reports.
#[derive(Debug, Clone, Default)]
pub struct TrackMeta {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub art_url: Option<String>,
    pub duration_ms: u64,
}

/// Pull now-playing fields out of a catalog `songs` response
/// (`data[0].attributes`). Pure, unit-tested.
pub fn meta_from_song(v: &serde_json::Value) -> TrackMeta {
    let attrs = v
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .and_then(|i| i.get("attributes"));
    let str_field = |k: &str| {
        attrs
            .and_then(|a| a.get(k))
            .and_then(|s| s.as_str())
            .map(str::to_string)
    };
    let art = attrs
        .and_then(|a| a.get("artwork"))
        .and_then(|a| a.get("url"))
        .and_then(|u| u.as_str())
        .map(|t| {
            t.replace("{w}", "512")
                .replace("{h}", "512")
                .replace("{c}", "bb")
                .replace("{f}", "jpg")
                .replace("{q}", "60")
        });
    TrackMeta {
        title: str_field("name"),
        artist: str_field("artistName"),
        album: str_field("albumName"),
        art_url: art,
        duration_ms: attrs
            .and_then(|a| a.get("durationInMillis"))
            .and_then(|d| d.as_u64())
            .unwrap_or(0),
    }
}

/// Player status snapshot: the single source of truth the UI poll and
/// the OS media bridges (MPRIS/SMTC/Now Playing) read.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlayerReport {
    #[serde(default)]
    pub playing: bool,
    #[serde(default)]
    pub track_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub art_url: Option<String>,
    #[serde(default)]
    pub os_next: u64,
    #[serde(default)]
    pub os_prev: u64,
    /// UI replay request: the engine holds no source, so Play must jump
    /// the current queue row instead of unpausing silence.
    #[serde(default)]
    pub os_replay: u64,
    /// The audio engine currently holds a source and the output callback
    /// is alive. False while loading, after a clearing stop, and after a
    /// dead stream. The UI resumes only when this is set.
    #[serde(default)]
    pub engine_has_source: bool,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    /// Live loudness 0..1 for the dynamic background (see NativeStatus).
    #[serde(default)]
    pub energy: f32,
    /// Active DJ mix progress in `0.0..=1.0` during a smooth track transition.
    #[serde(default)]
    pub mix_progress: Option<f32>,
    #[serde(default)]
    pub mix_from_title: Option<String>,
    #[serde(default)]
    pub mix_from_artist: Option<String>,
    #[serde(default)]
    pub mix_from_album: Option<String>,
    #[serde(default)]
    pub mix_from_art: Option<String>,
    #[serde(default)]
    pub mix_to_id: Option<String>,
    #[serde(default)]
    pub mix_to_title: Option<String>,
    #[serde(default)]
    pub mix_to_artist: Option<String>,
    #[serde(default)]
    pub mix_to_album: Option<String>,
    #[serde(default)]
    pub mix_to_art: Option<String>,
    #[serde(default)]
    pub detail: String,
}

#[derive(Clone, Default)]
struct MixMetaPair {
    from_meta: TrackMeta,
    to_id: String,
    to_meta: TrackMeta,
}

struct Inner {
    engine: Mutex<Option<am_playback::audio::NativeEngine>>,
    engine_error: Mutex<Option<String>>,
    queue: Mutex<Vec<QueueItem>>,
    index: Mutex<usize>,
    meta: Mutex<TrackMeta>,
    /// Outgoing + incoming metadata while a transition is staged or actively mixing.
    mix_pair: Mutex<Option<MixMetaPair>>,
    /// Last logged `(track_id, playing)` so the 500ms publish loop stays quiet.
    last_log: Mutex<(Option<String>, bool)>,
    /// Whether the idle skip was already logged for the current idle stretch.
    idle_logged: Mutex<bool>,
    /// Prefetch flights in progress (dedup: one fetch per id at a time).
    inflight: Mutex<std::collections::HashSet<String>>,
    /// Generation counter for prefetch requests: a newer queue/track change
    /// cancels any stale prefetch batch before it downloads another track.
    prefetch_gen: AtomicU64,
    /// Single-slot semaphore so background prefetches never download/decode
    /// multiple tracks concurrently in RAM.
    prefetch_gate: Arc<tokio::sync::Semaphore>,
    /// Progressive-pipeline generation: bumped on every new play/stop so a
    /// superseded background decrypt task exits at its next chunklet.
    pipe_gen: AtomicU64,
    /// Click-order generation for overlapping play requests. Bumped at
    /// `player_play`/`player_next`/`player_previous` ENTRY (before any
    /// await); each await in the resolve chain re-checks it, so the LAST
    /// clicked track wins even when an earlier request's network calls
    /// resolve later. Without this, rapid skips played whichever download
    /// finished first.
    play_gen: AtomicU64,
    /// Serializes claim + silence so an older play cannot stop a newer one
    /// between the generation check and the device stop.
    play_gate: Mutex<()>,
    /// Last pipeline failure, surfaced in the hub report detail.
    pipe_error: Mutex<Option<String>>,
    /// Shared status hub (UI poll + media bridges read this).
    report: Mutex<PlayerReport>,
    /// Last requested output level (mirrored for the MPRIS bridge).
    volume: Mutex<f32>,
    /// Output-stage 8D effect, persisted across engine rebuilds.
    eight_d: Mutex<bool>,
    /// Track-change desktop notifications, opt-in via Settings.
    notify_enabled: Mutex<bool>,
    /// OS-media-key skip requests, consumed by the UI as queue jumps.
    os_next: Mutex<u64>,
    os_prev: Mutex<u64>,
    os_replay: Mutex<u64>,
    /// Local-file pipeline is the thing currently decoding. Seek past the
    /// decoded window asks that pipeline to jump instead of waiting for it
    /// to decode the whole file.
    file_active: AtomicBool,
    file_seek_gen: AtomicU64,
    file_seek_ms: AtomicU64,
    /// Wakes a local-file producer parked at EOF when either `file_seek_gen`
    /// or `pipe_gen` advances.
    file_wake: (Mutex<()>, Condvar),
    /// Progressive stream: the decrypt pipeline is racing the decoder to
    /// `seek_target` and holding pre-target chunklets out of the mixer.
    seek_pending: AtomicBool,
    seek_target: AtomicU64,
    /// Last seek owns the wait. Older calls must not clear a newer target.
    seek_gen: AtomicU64,
}

impl Inner {
    fn wake_file(&self) {
        if let Ok(_g) = self.file_wake.0.lock() {
            self.file_wake.1.notify_all();
        }
    }
}

#[derive(Clone, Default)]
pub struct NativePlayer {
    inner: Option<Arc<Inner>>,
}

impl NativePlayer {
    pub fn new() -> Self {
        Self {
            inner: Some(Arc::new(Inner {
                engine: Mutex::new(None),
                engine_error: Mutex::new(None),
                queue: Mutex::new(Vec::new()),
                index: Mutex::new(0),
                meta: Mutex::new(TrackMeta::default()),
                mix_pair: Mutex::new(None),
                last_log: Mutex::new((None, false)),
                idle_logged: Mutex::new(false),
                inflight: Mutex::new(std::collections::HashSet::new()),
                prefetch_gen: AtomicU64::new(0),
                prefetch_gate: Arc::new(tokio::sync::Semaphore::new(1)),
                pipe_gen: AtomicU64::new(0),
                play_gen: AtomicU64::new(0),
                play_gate: Mutex::new(()),
                pipe_error: Mutex::new(None),
                report: Mutex::new(PlayerReport::default()),
                volume: Mutex::new(1.0),
                eight_d: Mutex::new(false),
                notify_enabled: Mutex::new(false),
                os_next: Mutex::new(0),
                os_prev: Mutex::new(0),
                os_replay: Mutex::new(0),
                file_active: AtomicBool::new(false),
                file_seek_gen: AtomicU64::new(0),
                file_seek_ms: AtomicU64::new(0),
                file_wake: (Mutex::new(()), Condvar::new()),
                seek_pending: AtomicBool::new(false),
                seek_target: AtomicU64::new(0),
                seek_gen: AtomicU64::new(0),
            })),
        }
    }

    /// Shared status hub read by the UI poll and the media bridges.
    /// Never fails: a poisoned lock reads as silence.
    pub fn status(&self) -> PlayerReport {
        let Some(inner) = self.inner.as_ref() else {
            return PlayerReport::default();
        };
        let mut rep = inner.report.lock().map(|g| g.clone()).unwrap_or_default();
        // OS skip counters live outside published reports so a report
        // overwrite can never clobber them — serve live.
        rep.os_next = inner.os_next.lock().map(|g| *g).unwrap_or(0);
        rep.os_prev = inner.os_prev.lock().map(|g| *g).unwrap_or(0);
        rep.os_replay = inner.os_replay.lock().map(|g| *g).unwrap_or(0);
        rep
    }

    /// Publish a report into the shared hub.
    pub fn publish_report(&self, rep: PlayerReport) {
        if let Some(inner) = self.inner.as_ref() {
            if let Ok(mut g) = inner.report.lock() {
                *g = rep;
            }
        }
    }

    /// Remember the last requested output level for the MPRIS bridge.
    pub fn set_volume_level(&self, level: f32) {
        if let Some(inner) = self.inner.as_ref() {
            if let Ok(mut g) = inner.volume.lock() {
                *g = level.clamp(0.0, 1.0);
            }
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn volume(&self) -> f32 {
        self.inner
            .as_ref()
            .and_then(|i| i.volume.lock().ok().map(|g| *g))
            .unwrap_or(1.0)
    }

    /// Toggle the output-stage 8D spatial effect. Stored even before an
    /// engine exists so the first play starts with the saved setting.
    pub fn set_8d_enabled(&self, enabled: bool) -> Result<(), String> {
        let inner = self.inner()?;
        *inner.eight_d.lock().map_err(|e| e.to_string())? = enabled;
        if let Ok(g) = inner.engine.lock() {
            if let Some(e) = g.as_ref() {
                e.set_8d_enabled(enabled);
            }
        }
        Ok(())
    }

    pub fn set_notifications(&self, enabled: bool) -> Result<bool, String> {
        let inner = self.inner()?;
        *inner.notify_enabled.lock().map_err(|e| e.to_string())? = enabled;
        Ok(enabled)
    }

    pub fn notifications_enabled(&self) -> bool {
        self.inner
            .as_ref()
            .and_then(|i| i.notify_enabled.lock().ok().map(|g| *g))
            .unwrap_or(false)
    }

    pub fn request_os_next(&self) -> Result<(), String> {
        let inner = self.inner()?;
        let mut g = inner.os_next.lock().map_err(|e| e.to_string())?;
        *g = g.wrapping_add(1);
        Ok(())
    }

    pub fn request_os_prev(&self) -> Result<(), String> {
        let inner = self.inner()?;
        let mut g = inner.os_prev.lock().map_err(|e| e.to_string())?;
        *g = g.wrapping_add(1);
        Ok(())
    }

    /// Ask the UI to replay the current queue row. Used when Play arrives
    /// and the engine has nothing to resume (skip cleared the source, or
    /// the output stream died).
    pub fn request_os_replay(&self) -> Result<(), String> {
        let inner = self.inner()?;
        let mut g = inner.os_replay.lock().map_err(|e| e.to_string())?;
        *g = g.wrapping_add(1);
        Ok(())
    }

    /// Single synchronous seek attempt (no wait for decode): used by OS
    /// media handlers (MPRIS/zbus, souvlaki callbacks) that run without a
    /// Tokio reactor. Targets past the decoded span are dropped.
    pub fn try_seek_sync(&self, position_ms: u64) -> Result<(), String> {
        let inner = self.inner()?;
        if !Self::engine_open(&inner) {
            return Ok(());
        }
        {
            let g = inner.engine.lock().map_err(|e| e.to_string())?;
            let engine = g.as_ref().ok_or_else(|| "audio engine gone".to_string())?;
            match engine.seek(position_ms).map_err(|e| e.to_string())? {
                SeekOutcome::Applied => {}
                SeekOutcome::BeyondSpan => return Ok(()),
            }
        }
        self.publish_now();
        Ok(())
    }

    fn inner(&self) -> Result<Arc<Inner>, String> {
        self.inner
            .clone()
            .ok_or_else(|| "native player not initialised".into())
    }

    fn engine_open(inner: &Inner) -> bool {
        inner.engine.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    fn ensure_engine(inner: &Arc<Inner>) -> Result<(), String> {
        let mut g = inner.engine.lock().map_err(|e| e.to_string())?;
        // A dead callback never produces samples again. Drop it so the
        // next play opens a new device instead of appending into silence.
        if g.as_ref().is_some_and(|e| e.stream_dead()) {
            *g = None;
        }
        if g.is_none() {
            match am_playback::audio::NativeEngine::new() {
                Ok(e) => {
                    // The engine is created on the first play, after the UI
                    // has already restored the saved slider. A new device
                    // starts at unity gain, so apply the stored level now.
                    let level = inner.volume.lock().map(|v| *v).unwrap_or(1.0);
                    let _ = e.set_volume(level);
                    let eight_d = inner.eight_d.lock().map(|v| *v).unwrap_or(false);
                    e.set_8d_enabled(eight_d);
                    *g = Some(e);
                    *inner.engine_error.lock().map_err(|e| e.to_string())? = None;
                }
                Err(e) => {
                    let msg = format!("no audio output ({e}); check ALSA/PipeWire output");
                    *inner.engine_error.lock().map_err(|e| e.to_string())? = Some(msg.clone());
                    return Err(msg);
                }
            }
        }
        Ok(())
    }

    pub fn engine_error(&self) -> Option<String> {
        self.inner
            .as_ref()
            .and_then(|i| i.engine_error.lock().ok().and_then(|g| g.clone()))
    }

    pub fn set_queue(&self, items: Vec<QueueItem>, start_index: usize) -> Result<(), String> {
        let inner = self.inner()?;
        *inner.queue.lock().map_err(|e| e.to_string())? = items;
        *inner.index.lock().map_err(|e| e.to_string())? = start_index;
        Ok(())
    }

    pub fn queue_next(&self, items: Vec<QueueItem>) -> Result<(), String> {
        let inner = self.inner()?;
        let mut q = inner.queue.lock().map_err(|e| e.to_string())?;
        let idx = *inner.index.lock().map_err(|e| e.to_string())?;
        let at = (idx + 1).min(q.len());
        q.splice(at..at, items);
        Ok(())
    }

    pub fn queue_append(&self, items: Vec<QueueItem>) -> Result<(), String> {
        let inner = self.inner()?;
        inner.queue.lock().map_err(|e| e.to_string())?.extend(items);
        Ok(())
    }

    pub fn queue_clear(&self) -> Result<(), String> {
        let inner = self.inner()?;
        inner.queue.lock().map_err(|e| e.to_string())?.clear();
        *inner.index.lock().map_err(|e| e.to_string())? = 0;
        Ok(())
    }

    /// The next `n` queued items after the cursor (prefetch candidates).
    pub fn upcoming(&self, n: usize) -> Vec<QueueItem> {
        let Some(inner) = self.inner.as_ref() else {
            return Vec::new();
        };
        let (q, idx) = match (inner.queue.lock(), inner.index.lock()) {
            (Ok(q), Ok(idx)) => (q, *idx),
            _ => return Vec::new(),
        };
        q.iter().skip(idx + 1).take(n).cloned().collect()
    }

    /// Point the queue cursor's entry at the id that actually started
    /// playing (a metadata retry may substitute a fresh catalog id for a
    /// dead library one), so later steps/prefetches resolve cleanly.
    pub fn retarget_current(&self, played_id: &str) -> Result<(), String> {
        let inner = self.inner()?;
        let mut q = inner.queue.lock().map_err(|e| e.to_string())?;
        let idx = *inner.index.lock().map_err(|e| e.to_string())?;
        if let Some(entry) = q.get_mut(idx) {
            entry.id = played_id.to_string();
        }
        Ok(())
    }

    /// Snapshot the queue + cursor for a step-driven play. The queue is
    /// unchanged; the snapshot just lets the commit path re-assert this
    /// play's ownership over it at handoff time.
    pub fn snapshot_queue(&self) -> Result<(Vec<QueueItem>, usize), String> {
        let inner = self.inner()?;
        let q = inner.queue.lock().map_err(|e| e.to_string())?.clone();
        let idx = *inner.index.lock().map_err(|e| e.to_string())?;
        Ok((q, idx))
    }

    /// Move the queue cursor; returns the newly targeted item, if any.
    pub fn step(&self, delta: isize) -> Result<Option<QueueItem>, String> {
        let inner = self.inner()?;
        let q = inner.queue.lock().map_err(|e| e.to_string())?;
        if q.is_empty() {
            return Ok(None);
        }
        let mut idx = inner.index.lock().map_err(|e| e.to_string())?;
        let next = (*idx as isize + delta).clamp(0, q.len() as isize - 1) as usize;
        *idx = next;
        Ok(q.get(next).cloned())
    }

    /// Claim click-order ownership for a new play request. Call at command
    /// ENTRY (before the first await); every later await re-checks
    /// [`Self::is_current_play`], so overlapping requests resolve in click
    /// order, never in network-completion order.
    pub fn claim_play(&self) -> Result<u64, String> {
        let inner = self.inner()?;
        let _gate = inner.play_gate.lock().map_err(|e| e.to_string())?;
        Ok(inner.play_gen.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Claim click-order ownership and silence the device in one critical
    /// section. An older task that already lost `play_gen` cannot stop the
    /// winner: its later `stop_if_current` sees a newer generation and
    /// leaves the engine alone.
    pub fn claim_and_silence(&self) -> Result<u64, String> {
        let inner = self.inner()?;
        let _gate = inner.play_gate.lock().map_err(|e| e.to_string())?;
        let gen = inner.play_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.silence_engine(&inner);
        Ok(gen)
    }

    /// True while `gen` is still the newest claimed play request.
    pub fn is_current_play(&self, gen: u64) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.play_gen.load(Ordering::Relaxed) == gen)
    }

    /// Synchronously silence the engine and clear the hub at play-request
    /// time (before any network). Called right after [`Self::claim_play`]:
    /// without this, the old song keeps playing for the whole `begin`
    /// (~5s cold) while the UI already shows the new one — and a
    /// superseded-then-slow request can start its audio after the winner.
    /// Aborting the old pipeline here also stops wasted decrypt work.
    /// Never un-claims the play generation (only silences the engine).
    /// A caller that no longer owns `play_gen` does not touch the device.
    pub fn announce_stop(&self, play_gen: u64) -> Result<(), String> {
        let inner = self.inner()?;
        let _gate = inner.play_gate.lock().map_err(|e| e.to_string())?;
        if inner.play_gen.load(Ordering::Acquire) != play_gen {
            return Ok(());
        }
        self.silence_engine(&inner);
        Ok(())
    }

    /// Stop the device and clear the hub only while `play_gen` is still
    /// the newest play. A failed resolve of an older skip must not silence
    /// the skip that already won.
    pub fn stop_if_current(&self, play_gen: u64) -> Result<(), String> {
        let inner = self.inner()?;
        let _gate = inner.play_gate.lock().map_err(|e| e.to_string())?;
        if inner.play_gen.load(Ordering::Acquire) != play_gen {
            return Ok(());
        }
        self.silence_engine(&inner);
        if let Ok(mut meta) = inner.meta.lock() {
            *meta = TrackMeta::default();
        }
        Ok(())
    }

    /// Silence the mixer and publish an empty report. Caller holds `play_gate`.
    fn silence_engine(&self, inner: &Inner) {
        inner.pipe_gen.fetch_add(1, Ordering::AcqRel);
        inner.wake_file();
        // Retire any in-flight seek wait with the pipeline it belonged to.
        inner.seek_gen.fetch_add(1, Ordering::AcqRel);
        inner.seek_pending.store(false, Ordering::Release);
        if let Ok(mut mp) = inner.mix_pair.lock() {
            *mp = None;
        };
        if let Ok(g) = inner.engine.lock() {
            if let Some(e) = g.as_ref() {
                let _ = e.stop();
            }
        }
        self.publish_report(PlayerReport::default());
    }

    /// Entry gate for every new track: abort the old pipeline, silence old
    /// audio NOW (not seconds later when the first chunklet decodes), and
    /// publish a paused loading report carrying the NEW metadata — so the
    /// UI, MPRIS and ears agree that the old song is over and the new one
    /// is loading. Returns the fresh pipeline generation, or a superseded
    /// error when a newer play claimed ownership meanwhile.
    fn begin_loading(
        &self,
        inner: &Arc<Inner>,
        track_id: &str,
        meta: &TrackMeta,
        play_gen: u64,
    ) -> Result<u64, String> {
        if inner.play_gen.load(Ordering::Relaxed) != play_gen {
            return Err(SUPERSEDED_MSG.into());
        }
        Self::ensure_engine(inner)?;
        let gen = inner.pipe_gen.fetch_add(1, Ordering::Relaxed) + 1;
        inner.wake_file();
        // A seek aimed at the previous track must not stay armed.
        inner.seek_gen.fetch_add(1, Ordering::AcqRel);
        inner.seek_pending.store(false, Ordering::Release);
        *inner.pipe_error.lock().map_err(|e| e.to_string())? = None;
        *inner.meta.lock().map_err(|e| e.to_string())? = meta.clone();
        if let Ok(mut mp) = inner.mix_pair.lock() {
            *mp = None;
        };
        if let Ok(g) = inner.engine.lock() {
            if let Some(e) = g.as_ref() {
                e.drop_current();
            }
        }
        self.publish_report(PlayerReport {
            playing: false,
            track_id: Some(track_id.to_string()),
            title: meta.title.clone(),
            artist: meta.artist.clone(),
            album: meta.album.clone(),
            art_url: meta.art_url.clone(),
            position_ms: 0,
            duration_ms: meta.duration_ms,
            engine_has_source: false,
            ..Default::default()
        });
        Ok(gen)
    }

    /// Start playback of an already-begun [`ProgressiveCtx`] (the caller
    /// ran `begin` concurrently with the metadata fetch). Spawns the
    /// decrypt → decode → append pipeline and returns immediately; the UI
    /// confirms off the published reports as usual.
    pub fn start_ready(
        &self,
        track_id: String,
        meta: TrackMeta,
        prog: ProgressiveCtx,
        play_gen: u64,
    ) -> Result<(), String> {
        let inner = self.inner()?;
        let gen = self.begin_loading(&inner, &track_id, &meta, play_gen)?;
        let this = self.clone();
        let task_inner = inner.clone();
        let total_ms = meta.duration_ms;
        tokio::spawn(async move {
            pipeline_task(this, task_inner, prog, gen, track_id, total_ms).await;
        });
        Ok(())
    }

    /// Start playback of a PCM file already on disk. The engine reads a
    /// short window; the caller does not load the song.
    pub fn start_cached(
        &self,
        track_id: String,
        meta: TrackMeta,
        play_gen: u64,
    ) -> Result<(), String> {
        let inner = self.inner()?;
        // A superseded pipeline must die even though no new pipeline
        // spawns here — otherwise its late chunklets pile behind this
        // track (the engine rejects them by variant, but don't do the
        // wasted decrypt work at all).
        let _gen = self.begin_loading(&inner, &track_id, &meta, play_gen)?;
        {
            let g = inner.engine.lock().map_err(|e| e.to_string())?;
            let engine = g.as_ref().ok_or_else(|| "audio engine gone".to_string())?;
            engine
                .play_cached(track_id.clone())
                .map_err(|e| e.to_string())?;
        }
        eprintln!("sonora native: playing {track_id} from pcm file");
        log_retention(&inner, "file-hit");
        self.publish_now();
        Ok(())
    }

    /// Smoothly transition from the live track into a PCM-cached `track_id`
    /// using the dual-deck mixer (no silence/drop gap). Fails fast if `play_gen`
    /// was superseded or the engine is gone.
    pub fn transition_cached(
        &self,
        track_id: String,
        meta: TrackMeta,
        plan: am_playback::TransitionPlan,
        play_gen: u64,
    ) -> Result<(), String> {
        let inner = self.inner()?;
        if inner.play_gen.load(Ordering::Relaxed) != play_gen {
            return Err(SUPERSEDED_MSG.into());
        }
        Self::ensure_engine(&inner)?;
        inner.pipe_gen.fetch_add(1, Ordering::Relaxed);
        inner.wake_file();
        *inner.pipe_error.lock().map_err(|e| e.to_string())? = None;
        let prev_meta = inner.meta.lock().map(|g| g.clone()).unwrap_or_default();
        if let Ok(mut mp) = inner.mix_pair.lock() {
            *mp = Some(MixMetaPair {
                from_meta: prev_meta,
                to_id: track_id.clone(),
                to_meta: meta.clone(),
            });
        }
        *inner.meta.lock().map_err(|e| e.to_string())? = meta;
        {
            let g = inner.engine.lock().map_err(|e| e.to_string())?;
            let engine = g.as_ref().ok_or_else(|| "audio engine gone".to_string())?;
            engine
                .transition_to_cached(track_id.clone(), plan)
                .map_err(|e| e.to_string())?;
        }
        eprintln!(
            "sonora native: transitioned to {track_id} ({:?}, out={}ms, in={}ms)",
            plan.effective_mode, plan.out_ms, plan.in_ms
        );
        log_retention(&inner, "transition-hit");
        self.publish_now();
        Ok(())
    }

    /// Briefly fade out the active track on the outgoing deck (used when
    /// `fade_on_skip` is enabled before a manual track jump).
    pub fn fade_out_current(&self, duration_ms: u32) {
        let Ok(inner) = self.inner() else {
            return;
        };
        if let Ok(g) = inner.engine.lock() {
            if let Some(e) = g.as_ref() {
                e.fade_out_current(duration_ms);
            }
        };
    }

    /// Pre-open and stage `track_id` inside the live `MixSource` for a
    /// sample-exact (0.00 ms jitter) handoff at `plan.trigger_at_ms`.
    pub fn stage_transition_cached(
        &self,
        track_id: String,
        to_meta: TrackMeta,
        plan: am_playback::TransitionPlan,
    ) -> Result<bool, String> {
        let inner = self.inner()?;
        let from_meta = inner.meta.lock().map(|g| g.clone()).unwrap_or_default();
        let staged = {
            let g = inner.engine.lock().map_err(|e| e.to_string())?;
            let engine = g.as_ref().ok_or_else(|| "audio engine gone".to_string())?;
            engine
                .stage_transition_cached(track_id.clone(), plan)
                .map_err(|e| e.to_string())?
        };
        if staged {
            if let Ok(mut mp) = inner.mix_pair.lock() {
                *mp = Some(MixMetaPair {
                    from_meta,
                    to_id: track_id,
                    to_meta,
                });
            }
        }
        Ok(staged)
    }

    /// Cancel any staged (not-yet-triggered) inline transition.
    pub fn cancel_staged_transition(&self) {
        let Ok(inner) = self.inner() else {
            return;
        };
        if let Ok(g) = inner.engine.lock() {
            if let Some(e) = g.as_ref() {
                e.cancel_staged_transition();
            }
        };
        if let Ok(mut mp) = inner.mix_pair.lock() {
            *mp = None;
        };
    }

    /// True when the audio engine is actively blending two tracks (triggers
    /// 60 ms status publishing for silky UI animations).
    pub fn is_mixing(&self) -> bool {
        self.live_engine_status().mix_progress.is_some()
    }

    /// True while a staged inline transition is still waiting to cross `trigger_frame`.
    pub fn inline_staged_pending(&self) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            return false;
        };
        let Ok(g) = inner.engine.lock() else {
            return false;
        };
        g.as_ref()
            .map(|e| e.inline_staged_pending())
            .unwrap_or(false)
    }

    /// Update the active `TrackMeta` and publish status immediately after a
    /// sample-exact inline handoff commits inside `MixSource`.
    pub fn commit_inline_handoff(&self, meta: TrackMeta) -> Result<(), String> {
        let inner = self.inner()?;
        *inner.meta.lock().map_err(|e| e.to_string())? = meta;
        log_retention(&inner, "inline-transition-hit");
        self.publish_now();
        Ok(())
    }

    /// Current play generation counter (used by staged transitions to abort
    /// immediately if the user skips, stops, or starts another track).
    pub fn play_gen(&self) -> u64 {
        self.inner
            .as_ref()
            .map(|inner| inner.play_gen.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    /// Direct, unbuffered live status from the audio engine (no 250 ms hub lag).
    pub fn live_engine_status(&self) -> am_playback::audio::NativeStatus {
        let Some(inner) = self.inner.as_ref() else {
            return am_playback::audio::NativeStatus::default();
        };
        let Ok(g) = inner.engine.lock() else {
            return am_playback::audio::NativeStatus::default();
        };
        g.as_ref().map(|e| e.status()).unwrap_or_default()
    }

    /// On-disk PCM file info `(track_id, path, meta)` for the live track, if available.
    pub fn current_pcm_info(
        &self,
    ) -> Option<(String, std::path::PathBuf, am_playback::pcm_cache::PcmMeta)> {
        let inner = self.inner.as_ref()?;
        let g = inner.engine.lock().ok()?;
        g.as_ref()?.current_pcm_info()
    }

    /// PCM the mix scanner can read. May be a temp tail snapshot; drop it
    /// after the scan so the file does not linger in `/tmp`.
    pub fn analysis_pcm(&self) -> Option<am_playback::audio::AnalysisPcm> {
        let inner = self.inner.as_ref()?;
        let g = inner.engine.lock().ok()?;
        g.as_ref()?.analysis_pcm()
    }

    pub fn decoded_span_ms(&self) -> u64 {
        let Some(inner) = self.inner.as_ref() else {
            return 0;
        };
        let Ok(g) = inner.engine.lock() else {
            return 0;
        };
        g.as_ref().map(|e| e.decoded_span_ms()).unwrap_or(0)
    }

    /// Decoded audio has reached the end of the track. The catalog duration
    /// can still run past those samples.
    pub fn playback_complete(&self) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            return false;
        };
        let Ok(g) = inner.engine.lock() else {
            return false;
        };
        g.as_ref().map(|e| e.playback_complete()).unwrap_or(false)
    }

    /// Whether the live audio source has already been consumed.
    pub fn source_spent(&self) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            return true;
        };
        let Ok(g) = inner.engine.lock() else {
            return false;
        };
        g.as_ref().map(|e| e.source_spent()).unwrap_or(true)
    }

    /// Play a file from disk through the progressive mixer. No PCM cache
    /// write: those slots stay reserved for Apple tracks.
    pub fn start_file(
        &self,
        track_id: String,
        meta: TrackMeta,
        path: std::path::PathBuf,
        play_gen: u64,
    ) -> Result<(), String> {
        let inner = self.inner()?;
        let gen = self.begin_loading(&inner, &track_id, &meta, play_gen)?;
        inner.file_active.store(true, Ordering::Release);
        let this = self.clone();
        let task_inner = inner.clone();
        let total_ms = meta.duration_ms;
        tokio::spawn(async move {
            file_pipeline(this, task_inner, path, gen, track_id, total_ms).await;
        });
        Ok(())
    }

    /// Acquire the single-slot background decode/download permit shared with
    /// [`Self::prefetch`] so transition staging never downloads/decodes a track
    /// concurrently with prefetch in RAM.
    pub async fn acquire_prefetch_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let gate = self.inner.as_ref()?.prefetch_gate.clone();
        gate.acquire_owned().await.ok()
    }

    /// Background-prefetch the next 1–2 `ids` (resolve → decrypt →
    /// decode-to-file) so Next/transitions start with a warm PCM file.
    /// Serialized per-track behind `prefetch_gate`, generation-gated, and
    /// RSS-aware so rapid skips or high RAM never stack concurrent decodes.
    pub fn prefetch(&self, dev: String, mut_token: String, storefront: String, ids: Vec<String>) {
        let Some(inner) = self.inner.clone() else {
            return;
        };
        let gen = inner.prefetch_gen.fetch_add(1, Ordering::AcqRel) + 1;
        tokio::spawn(async move {
            let mut fetched = 0usize;
            for id in ids.into_iter() {
                if inner.prefetch_gen.load(Ordering::Acquire) != gen {
                    break;
                }
                let rss = am_playback::process_rss_mb();
                if rss.is_some_and(|mb| mb >= am_playback::RSS_GUARD_MB) {
                    break;
                }
                let max_tracks = if rss.is_some_and(|mb| mb >= 280) {
                    1
                } else {
                    2
                };
                if fetched >= max_tracks {
                    break;
                }
                let Ok(_permit) = inner.prefetch_gate.clone().acquire_owned().await else {
                    return;
                };
                if inner.prefetch_gen.load(Ordering::Acquire) != gen {
                    break;
                }
                if am_playback::pcm_cache::is_cached(&id) {
                    continue;
                }
                let fresh = inner
                    .inflight
                    .lock()
                    .map(|mut g| g.insert(id.clone()))
                    .unwrap_or(false);
                if !fresh {
                    continue;
                }
                let outcome = prefetch_one(&dev, &mut_token, &storefront, &id).await;
                inner.inflight.lock().map(|mut g| g.remove(&id)).ok();
                am_playback::audio::trim_allocator();
                match outcome {
                    Ok(ms) => {
                        fetched += 1;
                        eprintln!("sonora native: prefetched {id} ({ms}ms)")
                    }
                    Err(e) => eprintln!("sonora native: prefetch {id} skipped ({e})"),
                }
            }
        });
    }

    pub fn pause(&self) -> Result<(), String> {
        let inner = self.inner()?;
        if !Self::engine_open(&inner) {
            return Ok(());
        }
        inner
            .engine
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .ok_or_else(|| "audio engine gone".to_string())?
            .pause()
            .map_err(|e| e.to_string())?;
        self.publish_now();
        Ok(())
    }

    /// Resume without touching the queue (pause → play path).
    /// Runtime-free: safe from OS bridge threads (no spawns or sleeps).
    pub fn resume(&self) -> Result<(), String> {
        let inner = self.inner()?;
        {
            let g = inner.engine.lock().map_err(|e| e.to_string())?;
            let engine = g.as_ref().ok_or_else(|| "no audio source".to_string())?;
            if !engine.has_source() {
                return Err("no audio source".into());
            }
            engine.resume().map_err(|e| e.to_string())?;
        }
        self.publish_now();
        Ok(())
    }

    /// Resume a paused source. When the engine holds nothing, or the
    /// current track has played out, ask the UI to replay the current
    /// queue row instead of unpausing silence.
    pub fn resume_or_replay(&self) -> Result<(), String> {
        match self.resume() {
            Ok(()) => Ok(()),
            Err(_) => self.request_os_replay(),
        }
    }

    pub fn stop(&self) -> Result<(), String> {
        let inner = self.inner()?;
        let _gate = inner.play_gate.lock().map_err(|e| e.to_string())?;
        // Explicit stop also retires in-flight plays so a late resolve
        // cannot restart audio after the user silenced the app.
        inner.play_gen.fetch_add(1, Ordering::AcqRel);
        self.silence_engine(&inner);
        *inner.meta.lock().map_err(|e| e.to_string())? = TrackMeta::default();
        Ok(())
    }

    /// Shutdown-only best effort: retire in-flight plays + pipelines with
    /// atomics and silence the engine only if its lock is free. Never
    /// blocks on a mutex — a wedged lock at exit is exactly the "app won't
    /// close, must terminate" hang. The engine's drop stops the audio
    /// output afterwards regardless.
    pub fn try_silence(&self) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        inner.play_gen.fetch_add(1, Ordering::AcqRel);
        inner.pipe_gen.fetch_add(1, Ordering::AcqRel);
        inner.wake_file();
        if let Ok(mut mp) = inner.mix_pair.lock() {
            *mp = None;
        };
        if let Ok(g) = inner.engine.try_lock() {
            if let Some(e) = g.as_ref() {
                let _ = e.stop();
            }
        }
        self.publish_report(PlayerReport::default());
    }

    /// Seek, waiting for the pipeline to decode the target first when it
    /// lies past the decoded span. Stale seeks (track changed underneath)
    /// are ignored; a newer seek supersedes an older wait.
    pub async fn seek(&self, position_ms: u64) -> Result<(), String> {
        let inner = self.inner()?;
        // No output yet: a seek cannot land anywhere. Opening a device
        // here used to fault the Windows test host (WASAPI) as soon as
        // the jam guest tests dropped the player.
        if !Self::engine_open(&inner) {
            return Ok(());
        }
        let id0 = Self::engine_id(&inner);
        let gen0 = inner.pipe_gen.load(Ordering::Relaxed);
        // Every request takes ownership of the wait. An older call exits
        // without clearing the newer one's state.
        let seek_gen = inner.seek_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut seek_armed = false;
        loop {
            if inner.seek_gen.load(Ordering::Acquire) != seek_gen {
                return Ok(());
            }
            if Self::engine_id(&inner) != id0 || inner.pipe_gen.load(Ordering::Relaxed) != gen0 {
                // Stopped or superseded meanwhile: the new play owns the UI.
                Self::settle_seek(&inner, seek_gen);
                return Ok(());
            }
            let outcome = match Self::engine_seek(&inner, position_ms) {
                Ok(outcome) => outcome,
                Err(e) => {
                    Self::settle_seek(&inner, seek_gen);
                    return Err(e);
                }
            };
            match outcome {
                SeekOutcome::Applied => {
                    self.publish_now();
                    Self::settle_seek(&inner, seek_gen);
                    return Ok(());
                }
                SeekOutcome::BeyondSpan => {
                    if inner.file_active.load(Ordering::Acquire) {
                        if !seek_armed {
                            seek_armed = true;
                            if let Ok(mut err) = inner.pipe_error.lock() {
                                *err = None;
                            }
                            inner.file_seek_ms.store(position_ms, Ordering::Relaxed);
                            inner.file_seek_gen.fetch_add(1, Ordering::AcqRel);
                            inner.wake_file();
                        }
                    } else {
                        // Progressive stream: the pipeline either jumps
                        // (far target: one decrypt window) or races
                        // (short gap). Chunks on the way stay out of the
                        // mixer until this wait's seek rebuild lands.
                        inner.seek_target.store(position_ms, Ordering::Relaxed);
                        inner.seek_pending.store(true, Ordering::Release);
                    }
                    if let Some(err) = inner.pipe_error.lock().ok().and_then(|g| g.clone()) {
                        Self::settle_seek(&inner, seek_gen);
                        return Err(err);
                    }
                    if Instant::now() > deadline {
                        eprintln!(
                            "sonora native: seek to {position_ms}ms timed out (track {id0:?})"
                        );
                        Self::settle_seek(&inner, seek_gen);
                        return Err("seek timed out waiting for decode".into());
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    /// Drop the pending fast-forward flag, but only if this seek still owns
    /// it. A superseded call leaves the newer target armed.
    fn settle_seek(inner: &Arc<Inner>, seek_gen: u64) {
        if inner.seek_gen.load(Ordering::Acquire) == seek_gen {
            inner.seek_pending.store(false, Ordering::Release);
        }
    }

    fn engine_id(inner: &Arc<Inner>) -> Option<String> {
        inner.engine.lock().ok()?.as_ref()?.current_id()
    }

    fn engine_seek(inner: &Arc<Inner>, position_ms: u64) -> Result<SeekOutcome, String> {
        inner
            .engine
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .ok_or_else(|| "audio engine gone".to_string())?
            .seek(position_ms)
            .map_err(|e| e.to_string())
    }

    /// Set the output level (mirrored for the MPRIS bridge).
    pub fn set_volume(&self, level: f32) -> Result<(), String> {
        let inner = self.inner()?;
        let level = level.clamp(0.0, 1.0);
        if let Ok(g) = inner.engine.lock() {
            if let Some(e) = g.as_ref() {
                let _ = e.set_volume(level);
            }
        }
        self.set_volume_level(level);
        self.publish_now();
        Ok(())
    }

    /// Build the current report from engine state + stored metadata.
    fn engine_report(&self) -> Option<PlayerReport> {
        let inner = self.inner.as_ref()?;
        let (status, has_source, staged_pending) = {
            let g = inner.engine.lock().ok()?;
            let engine = g.as_ref()?;
            (
                engine.status(),
                engine.has_source(),
                engine.inline_staged_pending(),
            )
        };
        let meta = inner.meta.lock().ok()?.clone();
        let mix_pair = {
            let mut g = inner.mix_pair.lock().ok()?;
            if status.mix_progress.is_none() && !staged_pending {
                // Mix finished and nothing staged -> free pair strings immediately.
                *g = None;
            }
            if status.mix_progress.is_some() {
                g.clone()
            } else {
                None
            }
        };
        let detail = inner
            .pipe_error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.engine_error())
            .unwrap_or_default();

        // During an active mix, keep outgoing metadata until the title flips
        // (`p >= MIX_META_SWITCH`), then switch active metadata to incoming.
        let active_meta = match (&mix_pair, status.mix_progress) {
            (Some(pair), Some(p)) if p < am_playback::MIX_META_SWITCH => pair.from_meta.clone(),
            (Some(pair), Some(_)) => pair.to_meta.clone(),
            _ => meta,
        };
        let (
            mix_from_title,
            mix_from_artist,
            mix_from_album,
            mix_from_art,
            mix_to_id,
            mix_to_title,
            mix_to_artist,
            mix_to_album,
            mix_to_art,
        ) = match mix_pair {
            Some(pair) => (
                pair.from_meta.title,
                pair.from_meta.artist,
                pair.from_meta.album,
                pair.from_meta.art_url,
                Some(pair.to_id),
                pair.to_meta.title,
                pair.to_meta.artist,
                pair.to_meta.album,
                pair.to_meta.art_url,
            ),
            None => (None, None, None, None, None, None, None, None, None),
        };

        Some(PlayerReport {
            playing: status.playing,
            track_id: status.track_id,
            title: active_meta.title.clone(),
            artist: active_meta.artist.clone(),
            album: active_meta.album.clone(),
            art_url: active_meta.art_url.clone(),
            os_next: 0,
            os_prev: 0,
            position_ms: status.position_ms,
            // The engine duration is the audio that can actually play.
            // Metadata is only a stand-in before the first buffer exists;
            // a longer catalog length made the bar, seek, and loop wait
            // past the end of a saved file.
            duration_ms: if status.duration_ms > 0 {
                status.duration_ms
            } else {
                active_meta.duration_ms
            },
            energy: status.energy,
            mix_progress: status.mix_progress,
            mix_from_title,
            mix_from_artist,
            mix_from_album,
            mix_from_art,
            mix_to_id,
            mix_to_title,
            mix_to_artist,
            mix_to_album,
            mix_to_art,
            detail,
            engine_has_source: has_source,
            ..PlayerReport::default()
        })
    }

    /// Publish one fresh report into the shared hub (UI poll + bridges read it).
    pub fn publish_now(&self) {
        if let (Some(inner), Some(rep)) = (self.inner.as_ref(), self.engine_report()) {
            if let Ok(mut logged) = inner.idle_logged.lock() {
                *logged = false;
            }
            // The 500ms loop would spam stderr: log only on track/play flip.
            let key = (rep.track_id.clone(), rep.playing);
            let changed = inner
                .last_log
                .lock()
                .map(|mut g| {
                    let changed = *g != key;
                    *g = key;
                    changed
                })
                .unwrap_or(true);
            if changed {
                eprintln!(
                    "sonora native: publish playing={} track={:?} pos={} dur={}",
                    rep.playing, rep.track_id, rep.position_ms, rep.duration_ms
                );
            }
            self.publish_report(rep);
        } else if let Some(inner) = self.inner.as_ref() {
            // Idle (no engine/track yet): log once per idle stretch, like
            // the track/play flip dedup above — not every 500ms tick.
            let first = inner
                .idle_logged
                .lock()
                .map(|mut g| {
                    let first = !*g;
                    *g = true;
                    first
                })
                .unwrap_or(true);
            if first {
                eprintln!("sonora native: publish skipped (no engine/track yet)");
            }
        }
    }
}

/// Background decrypt → decode → append loop. Generation-gated at every
/// chunklet, and every engine mutation re-verifies the track id + generation,
/// so a superseded pipeline can never mix audio into a newer track.
/// One decoded piece of a local file. `gen` matches `file_seek_gen` so a
/// seek can drop chunks that were decoded at the old position.
struct FileAudio {
    gen: u64,
    restart: bool,
    origin_ms: u64,
    pcm: Arc<Decoded>,
}

enum FileStep {
    Audio(FileAudio),
    End,
    Err(String),
}

/// Decode a local file in chunklets and feed the same mixer path as a
/// stream. Seek jumps the demuxer instead of decoding everything in between,
/// which is the only way a 90-minute file can seek.
async fn file_pipeline(
    this: NativePlayer,
    inner: Arc<Inner>,
    path: std::path::PathBuf,
    gen: u64,
    track_id: String,
    total_ms: u64,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<FileStep>(2);
    let task_inner = inner.clone();
    let producer = tokio::task::spawn_blocking(move || {
        let mut dec = match FileDecoder::open(&path) {
            Ok(dec) => dec,
            Err(e) => {
                let _ = tx.blocking_send(FileStep::Err(e.to_string()));
                return;
            }
        };
        let mut seen = task_inner.file_seek_gen.load(Ordering::Acquire);
        let mut restart_origin: Option<u64> = None;
        loop {
            if task_inner.pipe_gen.load(Ordering::Relaxed) != gen {
                return;
            }
            let req = task_inner.file_seek_gen.load(Ordering::Acquire);
            if req != seen {
                let ms = task_inner.file_seek_ms.load(Ordering::Relaxed);
                match dec.seek_ms(ms) {
                    Ok(actual) => {
                        seen = req;
                        restart_origin = Some(actual);
                    }
                    Err(e) => {
                        seen = req;
                        if let Ok(mut slot) = task_inner.pipe_error.lock() {
                            *slot = Some(e.to_string());
                        }
                    }
                }
            }
            let frames = u64::from(dec.rate().max(1)) * 2;
            let fresh = match dec.next_chunk(frames) {
                Ok(Some(fresh)) => fresh,
                Ok(None) => {
                    if tx.blocking_send(FileStep::End).is_err() {
                        return;
                    }
                    // Park until either a backward seek arrives (played chunks
                    // were evicted to keep RAM flat) or a new track/stop bumps
                    // `pipe_gen`.
                    let Ok(mut guard) = task_inner.file_wake.0.lock() else {
                        return;
                    };
                    while task_inner.pipe_gen.load(Ordering::Relaxed) == gen
                        && task_inner.file_seek_gen.load(Ordering::Acquire) == seen
                    {
                        guard = match task_inner.file_wake.1.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    continue;
                }
                Err(e) => {
                    let _ = tx.blocking_send(FileStep::Err(e.to_string()));
                    return;
                }
            };
            let channels = dec.channels().max(1);
            let rate = dec.rate().max(1);
            let sample_frames = fresh.len() as u64 / u64::from(channels);
            let origin = restart_origin.take();
            let step = FileStep::Audio(FileAudio {
                gen: seen,
                restart: origin.is_some(),
                origin_ms: origin.unwrap_or(0),
                pcm: Arc::new(Decoded {
                    pcm: am_playback::audio::f32_to_s16(&fresh),
                    rate,
                    channels,
                    duration_ms: sample_frames * 1000 / u64::from(rate),
                }),
            });
            let mut pending = Some(step);
            loop {
                if task_inner.pipe_gen.load(Ordering::Relaxed) != gen {
                    return;
                }
                let req_now = task_inner.file_seek_gen.load(Ordering::Acquire);
                if req_now != seen {
                    break;
                }
                match tx.try_send(pending.take().expect("pending chunk")) {
                    Ok(()) => break,
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                    Err(tokio::sync::mpsc::error::TrySendError::Full(step)) => {
                        pending = Some(step);
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
    });
    let mut first = true;
    let mut origin_ms = 0u64;
    let mut held: Option<FileStep> = None;
    loop {
        if inner.pipe_gen.load(Ordering::Relaxed) != gen {
            break;
        }
        let step = if let Some(step) = held.take() {
            step
        } else {
            let Some(step) = rx.recv().await else {
                break;
            };
            step
        };
        let audio = match step {
            FileStep::Err(e) => {
                eprintln!("sonora native: file {track_id} failed ({e})");
                *inner
                    .pipe_error
                    .lock()
                    .unwrap_or_else(|err| err.into_inner()) = Some(e);
                this.publish_now();
                break;
            }
            FileStep::End => {
                if let Ok(g) = inner.engine.lock() {
                    if let Some(e) = g.as_ref() {
                        let _ = e.finish_chunks(&track_id, gen);
                    }
                }
                am_playback::audio::trim_allocator();
                // Stay alive until `producer` exits on `pipe_gen` change so a
                // backward seek to a dropped chunklet still restarts cleanly.
                continue;
            }
            FileStep::Audio(audio) => audio,
        };
        if audio.gen != inner.file_seek_gen.load(Ordering::Acquire) {
            continue;
        }
        if audio.restart {
            first = true;
            origin_ms = audio.origin_ms;
        }
        let queued = inner
            .engine
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|e| e.pending()))
            .unwrap_or(0);
        if !first && queued > MAX_QUEUED_SOURCES {
            held = Some(FileStep::Audio(audio));
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        if inner.pipe_gen.load(Ordering::Relaxed) != gen {
            break;
        }
        let engine_op = {
            let Ok(g) = inner.engine.lock() else {
                break;
            };
            let Some(e) = g.as_ref() else {
                break;
            };
            if first {
                e.play_first_at(track_id.clone(), audio.pcm, total_ms, gen, origin_ms)
                    .map_err(|e| e.to_string())
            } else {
                e.append_chunk(&track_id, gen, audio.pcm)
                    .map_err(|e| e.to_string())
            }
        };
        if let Err(e) = engine_op {
            eprintln!("sonora native: file {track_id} chunk dropped ({e})");
            break;
        }
        if first {
            first = false;
            eprintln!("sonora native: first audio for {track_id}");
            this.publish_now();
        }
    }
    if inner.pipe_gen.load(Ordering::Relaxed) == gen {
        inner.file_active.store(false, Ordering::Release);
    }
    drop(rx);
    let _ = producer.await;
}

/// Map a playback timestamp to an AAC sample index (each sample decodes to
/// 1024 PCM frames). Used to locate a seek window without decoding the gap.
fn sample_for_ms(ms: u64, rate: u32) -> usize {
    let rate = rate.max(1) as u128;
    ((ms as u128 * rate) / (1000 * 1024)) as usize
}

/// Inverse of [`sample_for_ms`] for the absolute timeline.
fn ms_for_sample(sample: usize, rate: u32) -> u64 {
    let rate = rate.max(1) as u128;
    ((sample as u128 * 1024 * 1000) / rate) as u64
}

/// Sample index where a far seek should start decrypting. `None` when the
/// target is inside the decoded timeline, or close enough ahead that the
/// next chunklet covers it — jumping then would discard audio already
/// decoded. A target more than 200ms before `base_ms` always jumps: that
/// audio was skipped and is not in the timeline.
fn seek_jump_start(
    target_ms: u64,
    decoded_ms: u64,
    base_ms: u64,
    rate: u32,
    total: usize,
) -> Option<usize> {
    if total <= 1 {
        return None;
    }
    let rate = rate.max(1);
    let target_sample = sample_for_ms(target_ms, rate).min(total - 1);
    let backward = target_ms.saturating_add(200) < base_ms;
    let frontier = sample_for_ms(decoded_ms, rate);
    let forward =
        target_ms > decoded_ms && target_sample.saturating_sub(frontier) > SEEK_JUMP_SAMPLES;
    if !backward && !forward {
        return None;
    }
    Some(target_sample.saturating_sub(SEEK_PRIME_SAMPLES))
}

fn jump_end(prog: &ProgressiveCtx, start: usize) -> usize {
    prog.aligned_end(start.saturating_add(SEEK_JUMP_SAMPLES))
        .max(start + 1)
        .min(prog.total_samples())
}

/// Decrypt `[start, end)` and decode it, leaving `prog`'s frontier at `end`.
fn decode_seek_jump(
    prog: &mut ProgressiveCtx,
    start: usize,
    end: usize,
) -> Result<(PrefixDecoder, PipeStep), String> {
    prog.ensure_decrypted(start, end)
        .map_err(|e| e.to_string())?;
    prog.set_done(end);
    let prefix = prog.plaintext_prefix(prog.prefix_end(end)).to_vec();
    let mut dec = PrefixDecoder::new_at(&prefix, start).map_err(|e| e.to_string())?;
    let (rate, channels) = (dec.rate(), dec.channels());
    let (fresh, _) = dec.decode_new(&prefix).map_err(|e| e.to_string())?;
    Ok((
        dec,
        PipeStep::Jump {
            fresh,
            rate,
            channels,
            start,
        },
    ))
}

/// One pipeline step: normally decrypt/decode the next chunklet; on a far
/// seek instead decrypt only a window around the target.
enum PipeStep {
    Normal {
        fresh: Vec<f32>,
        rate: u32,
        channels: u16,
    },
    Jump {
        fresh: Vec<f32>,
        rate: u32,
        channels: u16,
        /// First sample index covered by `fresh`.
        start: usize,
    },
}

/// Decoded chunklets stream into the PCM file as they arrive (write-through);
/// the part file is finalized on completion and deleted on any early exit.
async fn pipeline_task(
    this: NativePlayer,
    inner: Arc<Inner>,
    mut prog: ProgressiveCtx,
    gen: u64,
    track_id: String,
    total_ms: u64,
) {
    let total = prog.total_samples();
    let mut inced: Option<PrefixDecoder> = None;
    let mut part: Option<PartWriter> = None;
    let mut file_disabled = false;
    let mut first = true;
    // Decoded-timeline length, matching the engine's `cum_ms` sum. Used to
    // know whether a pending seek target is still ahead of us.
    let mut decoded_ms = 0u64;
    // Absolute ms of the first sample in the current timeline (0 until a
    // jump restarts it at a far seek target).
    let mut base_ms = 0u64;
    // A jump skipped audio, so the replay cache would hold encrypted bytes.
    let mut jumped = false;
    let fail = |msg: String| {
        eprintln!("sonora native: pipeline {track_id} failed ({msg})");
        *inner.pipe_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
        this.publish_now();
    };
    // Drop an unfinished part file (superseded pipeline, error exit).
    // Completed files were already renamed and are never touched.
    let abort_part = |part: &mut Option<PartWriter>| {
        if let Some(w) = part.take() {
            w.abort();
        }
    };
    // NOTE: `inner`/`this` are borrowed by the closure; the loop below
    // only uses them through shared references, so the task stays alive
    // exactly as long as its generation is current.
    loop {
        if inner.pipe_gen.load(Ordering::Relaxed) != gen {
            abort_part(&mut part);
            break;
        }
        if prog.done_samples() >= total {
            abort_part(&mut part);
            break;
        }
        // A streaming seek far outside the decoded timeline decrypts one
        // window at the target instead of the whole gap (the CDM call is
        // the expensive part). A short gap keeps racing so the timeline
        // and PCM file stay intact. Before the first decode there is no
        // sample rate yet, so that case races too.
        let pending = inner.seek_pending.load(Ordering::Acquire);
        let target = inner.seek_target.load(Ordering::Relaxed);
        let jump = if pending {
            inced.as_ref().and_then(|dec| {
                let start = seek_jump_start(target, decoded_ms, base_ms, dec.rate(), total)?;
                let end = jump_end(&prog, start);
                (end > start).then_some((start, end))
            })
        } else {
            None
        };
        let racing = pending && jump.is_none() && target > decoded_ms;
        if !pending {
            if let Ok(g) = inner.engine.lock() {
                if let Some(e) = g.as_ref() {
                    e.flush_held(&track_id, gen);
                }
            }
        }
        // Backpressure: decrypt outruns playback — wait for the mixer to
        // drain instead of queueing a whole track of PCM behind first audio.
        let queued = inner
            .engine
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|e| e.pending()))
            .unwrap_or(0);
        if queued > MAX_QUEUED_SOURCES && !racing && jump.is_none() {
            if inner.pipe_gen.load(Ordering::Relaxed) != gen {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        }
        // Blocking: decrypt the next chunklet, decode only the newly
        // completed packets with the persistent prefix decoder (each packet
        // is decoded exactly once), and append them to the PCM part file
        // (write-through: caching never holds more than one chunklet).
        // The first step is small on purpose: first audio only needs one
        // decodable prefix, and CDM decrypts are serialized under a global
        // lock — don't burn 400 of them before emitting anything.
        let tid = track_id.clone();
        let want = if first {
            FIRST_CHUNK_SAMPLES
        } else {
            CHUNK_SAMPLES
        };
        let step = tokio::task::spawn_blocking(move || {
            if let Some((start, end)) = jump {
                return match decode_seek_jump(&mut prog, start, end) {
                    Ok((dec, step)) => {
                        inced = Some(dec);
                        (prog, inced, part, file_disabled, Ok(step))
                    }
                    Err(e) => (prog, inced, part, file_disabled, Err(e)),
                };
            }
            if let Err(e) = prog.decrypt_next(want) {
                return (prog, inced, part, file_disabled, Err(e.to_string()));
            }
            let end = prog.prefix_end(prog.done_samples());
            let shared = prog.plaintext_arc();
            if inced.is_none() {
                match PrefixDecoder::new_shared(Arc::clone(&shared), end) {
                    Ok(d) => inced = Some(d),
                    Err(e) => return (prog, inced, part, file_disabled, Err(e.to_string())),
                }
            }
            let dec = inced.as_mut().expect("decoder created above");
            let (rate, channels) = (dec.rate(), dec.channels());
            let fresh = match dec.decode_new_shared(shared, end) {
                Ok((fresh, _)) => fresh,
                Err(e) => return (prog, inced, part, file_disabled, Err(e.to_string())),
            };
            if !fresh.is_empty() && !file_disabled {
                if part.is_none() {
                    match PartWriter::create(&tid, gen, rate, channels) {
                        Ok(w) => part = Some(w),
                        Err(e) => {
                            eprintln!("sonora native: pcm file disabled ({e})");
                            file_disabled = true;
                        }
                    }
                }
                if let Some(w) = part.as_mut() {
                    if w.append(&fresh).is_err() {
                        if let Some(w) = part.take() {
                            w.abort();
                        }
                        file_disabled = true;
                    }
                }
            }
            (
                prog,
                inced,
                part,
                file_disabled,
                Ok(PipeStep::Normal {
                    fresh,
                    rate,
                    channels,
                }),
            )
        })
        .await;
        let (prog_back, inced_back, part_back, file_disabled_back, step) = match step {
            Err(e) => {
                // The blocking task died with `part` inside it; its orphan
                // .part file is cleaned by the startup sweep.
                fail(format!("pipeline task: {e}"));
                break;
            }
            Ok(v) => v,
        };
        prog = prog_back;
        inced = inced_back;
        part = part_back;
        file_disabled = file_disabled_back;
        let (fresh, rate, channels) = match step {
            Err(e) => {
                abort_part(&mut part);
                fail(e);
                break;
            }
            Ok(PipeStep::Jump {
                fresh,
                rate,
                channels,
                start,
            }) => {
                // Restart the engine timeline at the target window. The PCM
                // part file is contiguous from zero, so it can no longer
                // describe the tail; drop it (and skip the replay cache).
                abort_part(&mut part);
                file_disabled = true;
                jumped = true;
                if fresh.is_empty() {
                    fail("seek jump decoded no audio".to_string());
                    break;
                }
                let frames = fresh.len() as u64 / channels.max(1) as u64;
                let chunk = Arc::new(Decoded {
                    pcm: am_playback::audio::f32_to_s16(&fresh),
                    rate,
                    channels,
                    duration_ms: frames * 1000 / rate.max(1) as u64,
                });
                let start_ms = ms_for_sample(start, rate);
                let skip_ms = target
                    .saturating_sub(start_ms)
                    .min(chunk.duration_ms.saturating_sub(1));
                let op = {
                    let g = match inner.engine.lock() {
                        Ok(g) => g,
                        Err(_) => {
                            fail("engine lock".to_string());
                            break;
                        }
                    };
                    let Some(e) = g.as_ref() else {
                        fail("audio engine gone".to_string());
                        break;
                    };
                    e.restart_progressive(&track_id, gen, chunk.clone(), start_ms, skip_ms)
                        .map_err(|e| e.to_string())
                };
                if let Err(e) = op {
                    eprintln!("sonora native: seek jump for {track_id} dropped ({e})");
                    break;
                }
                base_ms = start_ms;
                decoded_ms = start_ms.saturating_add(chunk.duration_ms);
                first = false;
                eprintln!("sonora native: seek jump for {track_id}: {start_ms}ms..{decoded_ms}ms");
                this.publish_now();
                continue;
            }
            Ok(PipeStep::Normal {
                fresh,
                rate,
                channels,
            }) => (fresh, rate, channels),
        };
        if fresh.is_empty() && prog.done_samples() < total {
            // Nothing new yet (degenerate truncation); keep going.
            continue;
        }
        if !fresh.is_empty() {
            if inner.pipe_gen.load(Ordering::Relaxed) != gen {
                abort_part(&mut part);
                break;
            }
            let frames = fresh.len() as u64 / channels.max(1) as u64;
            let chunk = Arc::new(Decoded {
                pcm: am_playback::audio::f32_to_s16(&fresh),
                rate,
                channels,
                duration_ms: frames * 1000 / rate.max(1) as u64,
            });
            let chunk_ms = chunk.duration_ms;
            // Re-check the seek target right before queueing: the landing
            // may have happened during decrypt. Chunks before the target
            // stay out of the mixer; the seek rebuild queues from the
            // target chunk onward.
            let hold = inner.seek_pending.load(Ordering::Acquire)
                && !first
                && inner.seek_target.load(Ordering::Relaxed) > decoded_ms;
            // Synchronous stretch (no awaits) plus the engine-side generation
            // check: a superseded same-track pipeline is rejected inside
            // play_first/append_chunk even if it slipped past the check above
            // between threads.
            let engine_op = {
                let g = match inner.engine.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        abort_part(&mut part);
                        fail("engine lock".to_string());
                        break;
                    }
                };
                let Some(e) = g.as_ref() else {
                    abort_part(&mut part);
                    fail("audio engine gone".to_string());
                    break;
                };
                let op = if first {
                    e.play_first(track_id.clone(), chunk, total_ms, gen)
                        .map_err(|e| e.to_string())
                } else if hold {
                    e.append_chunk_held(&track_id, gen, chunk)
                        .map_err(|e| e.to_string())
                } else {
                    e.append_chunk(&track_id, gen, chunk)
                        .map_err(|e| e.to_string())
                };
                if op.is_ok() {
                    if let Some(w) = part.as_ref() {
                        let _ = e.note_pcm_part(&track_id, gen, w.path(), w.rate(), w.channels());
                    }
                }
                op
            };
            if let Err(e) = engine_op {
                // Stale-track guard tripped (or engine error): stop quietly.
                eprintln!("sonora native: pipeline {track_id} chunk dropped ({e})");
                abort_part(&mut part);
                break;
            }
            decoded_ms = decoded_ms.saturating_add(chunk_ms);
            if first {
                first = false;
                eprintln!("sonora native: first audio for {track_id}");
                this.publish_now();
            }
        }
        if prog.done_samples() >= total {
            // All decrypted and appended: mark complete and persist. A
            // seek may still be waiting; queue held chunks first so the
            // engine's tail is never missing audio.
            if let Ok(g) = inner.engine.lock() {
                if let Some(e) = g.as_ref() {
                    e.flush_held(&track_id, gen);
                }
            }
            let done = {
                match inner.engine.lock() {
                    Ok(g) => g
                        .as_ref()
                        .map(|e| e.finish_chunks(&track_id, gen).map_err(|e| e.to_string()))
                        .unwrap_or(Ok(())),
                    Err(e) => Err(e.to_string()),
                }
            };
            if let Err(e) = done {
                eprintln!("sonora native: pipeline {track_id} finish dropped ({e})");
            }
            if !prog.from_cache() && !jumped {
                let id = prog.adam_id().to_string();
                let plain = prog.finish();
                let dest = am_playback::cache::cache_path(&id);
                if let Err(e) = tokio::fs::write(&dest, &plain).await {
                    eprintln!("sonora native: cache store failed ({e})");
                } else {
                    am_playback::pcm_cache::drop_pages(&dest);
                }
            } else {
                drop(prog);
            }
            drop(inced);
            // Publish the PCM file (header patch + atomic rename). Playback
            // never depended on it, so any failure just means no cache entry.
            if let Some(w) = part.take() {
                let rate = w.rate();
                let channels = w.channels();
                match w.finish() {
                    Ok(_) => {
                        if let Ok(g) = inner.engine.lock() {
                            if let Some(e) = g.as_ref() {
                                let _ = e.note_pcm_part(
                                    &track_id,
                                    gen,
                                    am_playback::pcm_cache::final_path(&track_id),
                                    rate,
                                    channels,
                                );
                            }
                        }
                        log_retention(&inner, "file-cached");
                    }
                    Err(e) => eprintln!("sonora native: pcm file dropped ({e})"),
                }
            }
            // Per-chunklet transients are all freed by now; return pages.
            am_playback::audio::trim_allocator();
            break;
        }
    }
}

/// One-line retention snapshot for RSS attribution: heap-pinned PCM vs
/// everything else. Compare against process RSS per track.
fn log_retention(inner: &Arc<Inner>, why: &str) {
    let (ret, current) = match inner.engine.lock() {
        Ok(g) => match g.as_ref() {
            Some(e) => (e.retention(), e.current_id()),
            None => return,
        },
        Err(_) => return,
    };
    eprintln!(
        "sonora native: retention [{why}] current={current:?} pcm_files={} ({} bytes) chunks={} ({} bytes) mixer_pending={}",
        ret.cache_entries,
        ret.cache_bytes,
        ret.current_chunks,
        ret.current_bytes,
        ret.pending,
    );
}

/// One prefetch unit: catalog-resolve → decrypt (disk-cached) → stream
/// decode into the PCM file cache. Returns the track duration.
async fn prefetch_one(
    dev: &str,
    mut_token: &str,
    storefront: &str,
    id: &str,
) -> Result<u64, String> {
    let provider = PrefetchProvider {
        dev: dev.to_string(),
        mut_token: mut_token.to_string(),
    };
    let client =
        apple_music_core::api::ApiClient::new(&provider, storefront).map_err(|e| e.to_string())?;
    let catalog = if apple_music_core::api::ApiClient::is_library_song_id(id) {
        match client.catalog_id_for_library_song(id).await {
            Ok(catalog) => catalog,
            // Uploaded/unmatched tracks have no catalog mapping — the
            // pipeline plays the library id directly instead.
            Err(e) => {
                eprintln!("sonora native: prefetch resolve failed for {id} ({e}) — trying library dispatch");
                id.to_string()
            }
        }
    } else {
        id.to_string()
    };
    let bytes = am_playback::stream::resolve_and_decrypt(&catalog, mut_token)
        .await
        .map_err(|e| e.to_string())?;
    // `prime_file` is a pure PCM-cache decode: no engine state, so no
    // engine lock. Holding `inner.engine` across this whole-song decode is
    // what used to freeze song changes (claim_and_silence / begin_loading
    // blocked on it while the UI showed the new track at 0:00 paused).
    tokio::task::spawn_blocking(move || {
        am_playback::audio::NativeEngine::prime_file(catalog, bytes).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("prime task: {e}"))?
}

#[derive(Clone)]
struct PrefetchProvider {
    dev: String,
    mut_token: String,
}

impl apple_music_core::token::TokenProvider for PrefetchProvider {
    fn developer_token(&self) -> apple_music_core::Result<String> {
        Ok(self.dev.clone())
    }
    fn music_user_token(&self) -> Option<String> {
        Some(self.mut_token.clone())
    }
    fn set_music_user_token(&self, _token: String) -> apple_music_core::Result<()> {
        Err(apple_music_core::CoreError::Unsupported(
            "prefetch is read-only".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_from_catalog_song() {
        let v = serde_json::json!({
            "data": [{
                "id": "1811922756",
                "attributes": {
                    "name": "Kool-Aid",
                    "artistName": "Bring Me The Horizon",
                    "albumName": "POST HUMAN: NeX GEn",
                    "durationInMillis": 208000,
                    "artwork": { "url": "https://x/{w}x{h}bb.jpg" }
                }
            }]
        });
        let m = meta_from_song(&v);
        assert_eq!(m.title.as_deref(), Some("Kool-Aid"));
        assert_eq!(m.artist.as_deref(), Some("Bring Me The Horizon"));
        assert_eq!(m.duration_ms, 208000);
        assert_eq!(m.art_url.as_deref(), Some("https://x/512x512bb.jpg"));
    }

    #[test]
    fn meta_empty_without_data() {
        let m = meta_from_song(&serde_json::json!({}));
        assert_eq!(m.duration_ms, 0);
        assert!(m.title.is_none());
    }

    #[test]
    fn upcoming_returns_items_after_cursor() {
        let n = NativePlayer::new();
        let qi = |id: &str| QueueItem {
            id: id.into(),
            kind: "song".into(),
            title: None,
            artist: None,
        };
        assert!(n.upcoming(2).is_empty());
        n.set_queue(vec![qi("a"), qi("b"), qi("c"), qi("d")], 1)
            .unwrap();
        let up = n.upcoming(2);
        assert_eq!(up.len(), 2);
        assert_eq!(up[0].id, "c");
        assert_eq!(up[1].id, "d");
        assert_eq!(n.upcoming(10).len(), 2);
    }

    #[test]
    fn queue_step_clamps() {
        let n = NativePlayer::new();
        let qi = |id: &str| QueueItem {
            id: id.into(),
            kind: "song".into(),
            title: None,
            artist: None,
        };
        n.set_queue(vec![qi("a"), qi("b")], 0).unwrap();
        assert_eq!(n.step(1).unwrap().unwrap().id, "b");
        assert_eq!(n.step(1).unwrap().unwrap().id, "b");
        assert_eq!(n.step(-5).unwrap().unwrap().id, "a");
        n.queue_append(vec![qi("c")]).unwrap();
        n.queue_next(vec![qi("x")]).unwrap();
        // Cursor still on "a": stepping back clamps to the head.
        assert_eq!(n.step(-1).unwrap().unwrap().id, "a");
    }

    #[test]
    fn retarget_current_swaps_cursor_entry() {
        let n = NativePlayer::new();
        let qi = |id: &str| QueueItem {
            id: id.into(),
            kind: "song".into(),
            title: None,
            artist: None,
        };
        n.set_queue(vec![qi("a"), qi("b")], 1).unwrap();
        n.retarget_current("z").unwrap();
        assert_eq!(n.step(0).unwrap().unwrap().id, "z");
        // Uninitialised player: clean error, no panic.
        let e = NativePlayer::default();
        assert!(e.retarget_current("z").is_err());
    }

    #[test]
    fn hub_status_serves_live_counters() {
        let n = NativePlayer::new();
        let s = n.status();
        assert_eq!((s.os_next, s.os_prev), (0, 0));
        n.request_os_next().unwrap();
        n.request_os_next().unwrap();
        n.request_os_prev().unwrap();
        let s = n.status();
        assert_eq!((s.os_next, s.os_prev), (2, 1));
        assert!(!n.notifications_enabled());
        n.set_notifications(true).unwrap();
        assert!(n.notifications_enabled());
        assert_eq!(n.volume(), 1.0);
        n.set_volume_level(0.42);
        assert!((n.volume() - 0.42).abs() < f32::EPSILON);
        // Published reports round-trip through the hub.
        let rep = PlayerReport {
            playing: true,
            track_id: Some("1".into()),
            ..Default::default()
        };
        n.publish_report(rep);
        let s = n.status();
        assert!(s.playing);
        assert_eq!(s.track_id.as_deref(), Some("1"));
    }

    #[test]
    fn play_gen_last_claim_wins() {
        let n = NativePlayer::new();
        let g1 = n.claim_play().unwrap();
        assert!(n.is_current_play(g1));
        let g2 = n.claim_play().unwrap();
        assert!(n.is_current_play(g2));
        assert!(!n.is_current_play(g1));
        // Uninitialised player: clean error / not-current, no panic.
        let e = NativePlayer::default();
        assert!(e.claim_play().is_err());
        assert!(!e.is_current_play(g2));
    }

    #[test]
    fn snapshot_queue_round_trips() {
        let n = NativePlayer::new();
        let qi = |id: &str| QueueItem {
            id: id.into(),
            kind: "song".into(),
            title: None,
            artist: None,
        };
        n.set_queue(vec![qi("a"), qi("b"), qi("c")], 2).unwrap();
        let (songs, start) = n.snapshot_queue().unwrap();
        assert_eq!(start, 2);
        assert_eq!(
            songs.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        let e = NativePlayer::default();
        assert!(e.snapshot_queue().is_err());
    }

    #[test]
    fn stop_clears_hub_report() {
        let n = NativePlayer::new();
        n.publish_report(PlayerReport {
            playing: true,
            track_id: Some("1".into()),
            ..Default::default()
        });
        // Headless: no audio engine, but stop must still clear the hub
        // instead of leaving the stale playing track behind.
        n.stop().unwrap();
        let s = n.status();
        assert!(!s.playing);
        assert_eq!(s.track_id, None);
    }

    #[test]
    fn older_stop_does_not_silence_newer_play() {
        let n = NativePlayer::new();
        let older = n.claim_and_silence().unwrap();
        let newer = n.claim_and_silence().unwrap();
        n.publish_report(PlayerReport {
            playing: false,
            track_id: Some("newer".into()),
            ..PlayerReport::default()
        });
        n.stop_if_current(older).unwrap();
        assert_eq!(
            n.status().track_id.as_deref(),
            Some("newer"),
            "a losing play must not clear the winner"
        );
        n.announce_stop(older).unwrap();
        assert_eq!(n.status().track_id.as_deref(), Some("newer"));
        n.stop_if_current(newer).unwrap();
        assert_eq!(n.status().track_id, None);
    }

    #[tokio::test]
    async fn idle_transport_does_not_open_a_device() {
        let n = NativePlayer::new();
        n.seek(1_000).await.unwrap();
        n.pause().unwrap();
        n.try_seek_sync(2_000).unwrap();
        let inner = n.inner().unwrap();
        assert!(
            inner.engine.lock().unwrap().is_none(),
            "seek/pause with nothing playing must not open an output"
        );
    }

    #[test]
    fn resume_without_source_errors() {
        let n = NativePlayer::new();
        assert!(n.resume().is_err(), "an empty engine cannot resume");
        assert_eq!(n.status().os_replay, 0);
        n.resume_or_replay().unwrap();
        assert_eq!(n.status().os_replay, 1);
    }

    #[tokio::test]
    async fn prefetch_permit_serializes_concurrent_callers() {
        let n = NativePlayer::new();
        let p1 = n.acquire_prefetch_permit().await.expect("first permit");
        let n2 = n.clone();
        let blocked =
            tokio::time::timeout(Duration::from_millis(25), n2.acquire_prefetch_permit()).await;
        assert!(
            blocked.is_err(),
            "second caller must wait while permit is held"
        );
        drop(p1);
        assert!(
            n.acquire_prefetch_permit().await.is_some(),
            "permit should be available immediately after drop"
        );
    }

    #[test]
    fn far_seek_jumps_and_a_short_gap_races() {
        let rate = 44_100;
        let total = 20_000;
        // One second past the frontier is still the next chunklet.
        assert!(seek_jump_start(21_000, 20_000, 0, rate, total).is_none());
        // Half a minute past it is a jump, primed just before the target.
        let target = sample_for_ms(180_000, rate);
        assert_eq!(
            seek_jump_start(180_000, 10_000, 0, rate, total),
            Some(target - SEEK_PRIME_SAMPLES)
        );
        // Inside the decoded timeline.
        assert!(seek_jump_start(15_000, 20_000, 0, rate, total).is_none());
        // Backward into audio a previous jump skipped.
        let back = sample_for_ms(5_000, rate);
        assert_eq!(
            seek_jump_start(5_000, 200_000, 180_000, rate, total),
            Some(back - SEEK_PRIME_SAMPLES)
        );
        // A single-sample (already-plain) file has nothing to jump inside.
        assert!(seek_jump_start(5_000, 0, 0, rate, 1).is_none());
    }
}
