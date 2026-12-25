//! Player status polling, transport actions, the UI-side queue mirror,
//! and the full play-chain ported from the old web UI: track-end advance,
//! loop-one replay, loop-queue wrap, dead-id skipping, infinite-queue radio fill with
//! origin affinity + retry backoff, OS media-key queue jumps, and session
//! persistence (queue + position, restored paused on next launch).
//!
//! The backend never auto-advances: every end-of-track jump is driven
//! from here, exactly like the old `maybeAutoAdvance`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use apple_music_core::models::Track;
use apple_music_core::playback::QueueItem;
use shell::native_player::PlayerReport;

use crate::app::SonoraApp;
use crate::backend::Pending;
use crate::store;

/// Status poll cadence (matches the backend's 250ms publish loop).
const POLL: Duration = Duration::from_millis(250);
/// Re-check a presence Discord already has. A matching clock is not
/// rewritten; this only retries a socket that died.
const DISCORD_REFRESH: Duration = Duration::from_secs(15);
/// How many upcoming entries follow a play/jump in the backend queue
/// (old `MIRROR_AHEAD`): OS media-key next steps inside this window.
const MIRROR_AHEAD: usize = 25;
/// Track-end signature: playing → stopped with the playhead within this
/// window of the end (old `pos >= dur - 1500`).
const END_GRACE_MS: u64 = 1500;
/// Dead-end collapse: the reported position dropped from clearly
/// in-track to ~0 while paused (old `lastPlayingPos - p > 2000`).
const COLLAPSE_DROP_MS: u64 = 2_000;
/// …and the collapsed position is still at the head of the track
/// (old `p < 3000`), so a mid-track pause never qualifies.
const COLLAPSE_HEAD_MS: u64 = 3_000;
/// A local seek younger than this suppresses the collapse detector
/// (old `now - seekStamp > 3000`): the engine is still catching up.
const COLLAPSE_SEEK_QUIET: Duration = Duration::from_secs(3);
/// How long a play/jump may wait for the player to confirm audio before
/// the report is trusted anyway (old 15s load-confirm timeout).
const LOAD_CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
/// Radio retry backoff: 15s → 30s → 60s cap (old scheduleRadioRetry).
const RETRY_BASE: Duration = Duration::from_secs(15);

/// One entry of the UI queue mirror: the backend item plus the UI-only
/// metadata the old web queue kept per entry (`{track, source}`).
#[derive(Clone, Debug)]
pub struct MirrorEntry {
    pub item: QueueItem,
    /// `source === 'autoplay'` — radio-filled, rendered "· radio".
    pub radio: bool,
    pub art: Option<String>,
    pub duration_ms: Option<u64>,
    /// Album name — `QueueItem` never carried it, but the track menu's
    /// "Album →" flow needs it from queue rows too.
    pub album: Option<String>,
    /// Kept for radio origin affinity (the old origin stored genres).
    pub genres: Vec<String>,
    /// Stable row id while this queue is shared in a jam. `0` until the
    /// host assigns one.
    pub jam_uid: u64,
    /// Display name of whoever added the row to the jam.
    pub added_by: String,
    /// Endpoint id behind `added_by`. Removal rights use this.
    pub added_by_id: String,
}

/// Outcome of a `player_play`: the status message plus the id the engine
/// actually started (library ids resolve to catalog ids server-side).
pub struct PlayOutcome {
    pub track_id: Option<String>,
    pub message: String,
}

/// Fresh radio candidates for one fill, computed by the fetch task.
pub struct RadioFill {
    pub tracks: Vec<Track>,
    pub error: String,
}

fn norm_genre_key(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn norm_artist_key(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fisher–Yates over `slice[from..]` with the thread-local RNG: every
/// ordering is equally likely, and each element keeps its own slot so
/// the queue's other invariants (current index, radio entries) stay
/// put.
fn shuffle_tail<T>(slice: &mut [T], from: usize) {
    for i in (from + 1..slice.len()).rev() {
        slice.swap(i, from + fastrand::usize(..(i - from + 1)));
    }
}

/// Display art for the current track. A catalog template is sizeable and
/// wins; a local path (offline queue, files library) is kept as-is, and
/// the saved cover covers a downloaded track whose template is gone.
fn prefer_display_art(raw: Option<String>, saved: Option<String>) -> Option<String> {
    match raw {
        Some(url) if !crate::artwork::is_local_art(&url) => Some(url),
        other => saved.or(other),
    }
}

/// Infinite-queue origin: when playback starts from a playlist/album (a
/// multi-track queue), remember the full list's artists + genres so radio
/// fills stay true to the whole collection, not just the last few tracks.
/// Artist groups are rotated per fill so every artist gets coverage.
#[derive(Clone, Default)]
pub struct QueueOrigin {
    artist_keys: Vec<String>,
    genre_set: HashSet<String>,
    /// (artist key, track ids) in first-seen order.
    artist_groups: Vec<(String, Vec<String>)>,
}

impl QueueOrigin {
    /// Build from mirror entries; `None` for single-track queues (a
    /// one-song queue has no "whole collection" to stay true to).
    pub fn from_entries(entries: &[MirrorEntry]) -> Option<Self> {
        if entries.len() < 2 {
            return None;
        }
        let mut origin = QueueOrigin::default();
        let mut seen_ids: HashSet<&str> = HashSet::new();
        let mut artist_seen: HashSet<String> = HashSet::new();
        for e in entries.iter().take(200) {
            if e.item.id.is_empty() || !seen_ids.insert(e.item.id.as_str()) {
                continue;
            }
            let artist = e.item.artist.as_deref().unwrap_or("");
            let ak = norm_artist_key(artist);
            if !ak.is_empty() && artist_seen.insert(ak.clone()) {
                origin.artist_keys.push(ak.clone());
            }
            let gk = if ak.is_empty() {
                "(unknown)".to_string()
            } else {
                ak
            };
            match origin.artist_groups.iter_mut().find(|(k, _)| *k == gk) {
                Some((_, ids)) => ids.push(e.item.id.clone()),
                None => origin.artist_groups.push((gk, vec![e.item.id.clone()])),
            }
            for g in &e.genres {
                let k = norm_genre_key(g);
                if !k.is_empty() {
                    origin.genre_set.insert(k);
                }
            }
        }
        if seen_ids.len() < 2 {
            return None;
        }
        Some(origin)
    }

    /// Extra seeds covering the origin's full artist range, rotated by
    /// fill count (old `originCoverageSeeds`): one track per distinct
    /// artist, so successive fills favor different artists instead of
    /// always the playlist head.
    fn coverage_seeds(&self, recent: &HashSet<String>, fill_count: u32, n: usize) -> Vec<String> {
        if self.artist_groups.is_empty() {
            return Vec::new();
        }
        let start = (fill_count as usize) % self.artist_groups.len();
        let mut out: Vec<String> = Vec::new();
        for k in 0..self.artist_groups.len() {
            if out.len() >= n {
                break;
            }
            let (_, ids) = &self.artist_groups[(start + k) % self.artist_groups.len()];
            let pick = ids
                .iter()
                .find(|id| !recent.contains(*id) && !out.iter().any(|o| o == *id))
                .or_else(|| ids.iter().find(|id| !out.iter().any(|o| o == *id)));
            if let Some(p) = pick {
                out.push(p.clone());
            }
        }
        out
    }

    /// Union affinity: +2 for naming any origin artist, +1 per shared
    /// genre (old `playlistAffinity`). Union scoring keeps mixed
    /// playlists mixed — any branch of the collection scores well.
    fn affinity(&self, artist: &str, genres: &[String]) -> u32 {
        let mut s = 0;
        let a = norm_artist_key(artist);
        if !a.is_empty() {
            for oa in &self.artist_keys {
                if !oa.is_empty() && (a.contains(oa.as_str()) || oa.contains(a.as_str())) {
                    s += 2;
                    break;
                }
            }
        }
        for g in genres {
            if self.genre_set.contains(&norm_genre_key(g)) {
                s += 1;
            }
        }
        s
    }
}

// ---------------------------------------------------------------------------
// Smooth position — interpolate locally between the 250ms status reports
// (port of the old web UI's `estPos`/`noteReport` block).
// ---------------------------------------------------------------------------

/// How far a report may lag the local estimate before it counts as
/// "backward" (and is either tolerated or followed).
const BACKWARD_TOLERANCE_MS: f64 = 800.0;
/// Identical reported positions for this long while playing → the
/// decoder stalled; freeze the anchor instead of running away.
const STALL_FREEZE_MS: Duration = Duration::from_millis(1500);
/// A seek counts as landed once a report reaches the target (or passes
/// it in the seek direction). Small slack covers poll jitter.
const SEEK_REACH_MS: f64 = 250.0;
/// After the backend confirms a seek, wait this long for a report at the
/// target before trusting the player's actual position. A successful seek
/// normally lands on the next poll; this covers a no-op seek (one issued
/// while a track is still loading).
const SEEK_SETTLE_GRACE: Duration = Duration::from_millis(1500);
/// Hard cap on a pending seek. The backend's own wait is 30s; a reply that
/// never arrives must not freeze the bar forever.
const SEEK_PENDING_MAX: Duration = Duration::from_secs(35);
/// Local-file reports track the demuxer closely; letting the wall clock run
/// this far ahead of them makes the readout drift past the audio.
const TIGHT_SYNC_LAG_MS: f64 = 300.0;

/// Anchor-interpolated playback position: monotonic while playing (never
/// snaps backward on laggy or duplicate polls — that made karaoke fill
/// stutter at ~4fps), follows real seeks immediately, tolerates small
/// backward jitter, and follows large external seek-backs so the
/// readout cannot freeze.
///
/// The clock is fed from every status report (`note`) and from local
/// seeks (`mark_seek`); `est` reads smooth the 250ms poll cadence up to
/// frame rate for the bar, lyrics fill and the fullscreen panes.
#[derive(Debug)]
pub struct PosClock {
    /// Last trusted position (ms) + the wall time it was taken.
    anchor_pos: f64,
    anchor_at: Instant,
    /// Player audibly playing (latest trusted report).
    playing: bool,
    /// Track duration — caps the forward estimate.
    duration: u64,
    /// Adopted a forward report since play start: until then early
    /// lagging reports are tolerated (old `hadForwardReport`).
    had_forward: bool,
    /// Play-start stamp (old `playStamp`): ramps guard the first
    /// seconds after play/jump confirm.
    play_stamp: Instant,
    /// Last local seek (old `seekStamp`/`seekTarget`): reports far from
    /// the target are the player still catching up.
    seek_stamp: Instant,
    seek_target: f64,
    /// Last reported position when the seek went out: tells a stale
    /// report on the far side of the target from the landing report.
    seek_from: f64,
    /// A local seek is still in flight. Reports that still show the old
    /// region are ignored, but the readout keeps advancing smoothly from
    /// the target — a far seek must not freeze the clock/lyrics while the
    /// backend decrypts toward it.
    seek_pending: bool,
    /// When the backend answered the seek; after a short grace the bar
    /// follows the player again even if no report matched the target.
    seek_confirm_at: Option<Instant>,
    /// The backend rejected the seek: adopt the next report verbatim.
    seek_abort: bool,
    /// Previous reported position, for stall detection (old
    /// `prevPollPos`/`lastSamePollAt`).
    prev_poll_pos: Option<f64>,
    last_same_poll_at: Option<Instant>,
    /// Local files report position from the demuxer without the catalog
    /// metadata/expand path. Follow their reports more tightly so the
    /// wall-clock interpolation cannot drift ahead of the audio.
    pub tight_sync: bool,
}

impl Default for PosClock {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            anchor_pos: 0.0,
            anchor_at: now,
            playing: false,
            duration: 0,
            had_forward: false,
            play_stamp: now,
            // Epoch far enough back that boot-time reports never look
            // like a catch-up case.
            seek_stamp: now - Duration::from_secs(60),
            seek_target: 0.0,
            seek_from: 0.0,
            seek_pending: false,
            seek_confirm_at: None,
            seek_abort: false,
            prev_poll_pos: None,
            last_same_poll_at: None,
            tight_sync: false,
        }
    }
}

impl PosClock {
    /// Smooth position in ms: the anchor advanced by real elapsed time
    /// while playing, capped at the track end; the anchor itself when
    /// paused (old `estPos`).
    pub fn est(&self) -> u64 {
        self.est_at(Instant::now()).max(0.0) as u64
    }

    fn est_at(&self, now: Instant) -> f64 {
        if !self.playing {
            return self.anchor_pos;
        }
        let p = self.anchor_pos + (now - self.anchor_at).as_millis() as f64;
        if self.duration > 0 {
            p.min(self.duration as f64)
        } else {
            p
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn duration(&self) -> u64 {
        self.duration
    }

    /// A local seek went out: jump the readout to the target (old
    /// `markSeek`) and keep interpolating from there — the clock never
    /// freezes while the backend decrypts toward a far target — until the
    /// player reports it has caught up.
    pub fn mark_seek(&mut self, position_ms: u64) {
        let now = Instant::now();
        self.seek_stamp = now;
        self.seek_target = position_ms as f64;
        // The raw report the user is seeking away from (not the pin of a
        // superseded seek) tells which side a stale report is on.
        self.seek_from = self.prev_poll_pos.unwrap_or(self.anchor_pos);
        self.seek_pending = true;
        self.seek_confirm_at = None;
        self.seek_abort = false;
        self.anchor_pos = position_ms as f64;
        self.anchor_at = now;
        self.last_same_poll_at = None;
    }

    /// The backend finished the seek. Reports still show the old region
    /// for a moment; keep ignoring them until one lands on the target, but
    /// fall back to the real position after a short grace (a no-op seek,
    /// e.g. one issued while the track is still loading).
    pub fn confirm_seek(&mut self) {
        if self.seek_pending {
            self.seek_confirm_at = Some(Instant::now());
        }
    }

    /// The backend rejected the seek: stop pinning and adopt the next
    /// report verbatim.
    pub fn abort_seek(&mut self) {
        if self.seek_pending {
            self.seek_pending = false;
            self.seek_confirm_at = None;
            self.seek_abort = true;
        }
    }

    /// Seed from a restored session position (no report yet): paused
    /// anchor + duration so `est` is sane before the first poll lands.
    pub fn seed(&mut self, position_ms: u64, duration: u64) {
        let now = Instant::now();
        self.anchor_pos = position_ms as f64;
        self.anchor_at = now;
        self.playing = false;
        self.duration = duration;
        self.prev_poll_pos = Some(position_ms as f64);
        self.seek_pending = false;
        self.seek_confirm_at = None;
        self.seek_abort = false;
    }

    /// A play/jump request just went out (old `applyQueueJumpUI` +
    /// `finishJumpCommit`): freeze the readout at 0:00 and show paused
    /// until the player confirms audio. Without this the old track's
    /// clock kept running through the load and the bar counted fake
    /// progress (`0:00 → 0:02`, then snapped back).
    pub fn on_load_request(&mut self) {
        let now = Instant::now();
        self.anchor_pos = 0.0;
        self.anchor_at = now;
        self.playing = false;
        self.had_forward = false;
        self.play_stamp = now;
        self.prev_poll_pos = Some(0.0);
        self.last_same_poll_at = None;
        self.seek_pending = false;
        self.seek_confirm_at = None;
        self.seek_abort = false;
    }

    /// Since the last local seek — the collapse detector wants no seek
    /// in flight before it trusts a position collapse as a track end.
    pub fn since_seek(&self) -> Duration {
        self.seek_stamp.elapsed()
    }

    /// The track changed (or the player cleared): adopt the reported
    /// position as the new anchor and restart the play ramp (old
    /// `resetProgress` + the adopt path's anchor/playStamp seeding).
    pub fn on_track_change(&mut self, position_ms: u64, duration: u64, playing: bool) {
        let now = Instant::now();
        self.anchor_pos = position_ms as f64;
        self.anchor_at = now;
        self.had_forward = true;
        self.play_stamp = now;
        self.last_same_poll_at = None;
        self.prev_poll_pos = Some(position_ms as f64);
        self.playing = playing;
        self.duration = duration;
        self.seek_pending = false;
        self.seek_confirm_at = None;
        self.seek_abort = false;
    }

    /// One status report (old `noteReport` + its poll-loop pre-checks):
    /// seek catch-up guard, stall freeze, then the anchor maintenance
    /// rules.
    ///
    /// `dragging` is the seek slider held by the user — the report is
    /// adopted verbatim while the drag owns the readout.
    pub fn note(&mut self, position_ms: u64, playing: bool, dragging: bool, duration: u64) {
        let now = Instant::now();
        self.duration = duration;
        let pos = position_ms as f64;

        if dragging {
            // The drag owns the readout; a seek from before it is moot
            // (releasing the slider issues a fresh one).
            self.seek_pending = false;
            self.seek_confirm_at = None;
            self.seek_abort = false;
            self.anchor_pos = pos;
            self.anchor_at = now;
            self.prev_poll_pos = Some(pos);
            return;
        }

        // A local seek is in flight or just answered: reports still show
        // the old region while the backend moves toward the target. Ignore
        // them (the clock keeps advancing from the target) until one lands
        // near it; once the backend answered, a short grace covers no-op
        // seeks, and the hard cap keeps a never-answering call from
        // ignoring reports forever.
        if self.seek_abort {
            self.seek_abort = false;
            self.seek_pending = false;
            self.seek_confirm_at = None;
            self.adopt_report(pos, playing, now);
            return;
        }
        if self.seek_pending {
            // Stale reports sit on the near side of the target (where the
            // player still is); a landing report reached or passed it.
            // Merely being near the target is not enough: a 1s forward
            // seek's stale report is within tolerance and used to snap
            // the readout backwards.
            let landed = if self.seek_target >= self.seek_from {
                pos >= self.seek_target - SEEK_REACH_MS
            } else {
                pos <= self.seek_target + SEEK_REACH_MS
            };
            let settled = self
                .seek_confirm_at
                .is_some_and(|at| now >= at + SEEK_SETTLE_GRACE)
                || now >= self.seek_stamp + SEEK_PENDING_MAX;
            if landed {
                self.seek_pending = false;
                self.seek_confirm_at = None;
                self.adopt_report(pos, playing, now);
                return;
            }
            if !settled {
                self.prev_poll_pos = Some(pos);
                return;
            }
            // The backend answered but the player never reported the
            // target (a no-op seek while loading): trust the real spot.
            self.seek_pending = false;
            self.seek_confirm_at = None;
            self.adopt_report(pos, playing, now);
            return;
        }

        // Stall: the reported position repeats while playing — keep
        // interpolating through the hiccup, then pin to the reported
        // position once it is clearly stuck (old STALL_FREEZE_MS).
        if playing && self.prev_poll_pos == Some(pos) {
            if let Some(at) = self.last_same_poll_at {
                if now >= at + STALL_FREEZE_MS {
                    self.anchor_pos = pos;
                    self.anchor_at = now;
                }
            } else {
                self.last_same_poll_at = Some(now);
            }
            self.prev_poll_pos = Some(pos);
            return;
        }
        self.last_same_poll_at = None;

        // Play start (old resetProgress's ramp re-seed): early reports
        // may briefly lag the anchor; don't snap backward for them.
        if playing && !self.playing {
            self.play_stamp = now;
            self.had_forward = false;
        }

        self.note_core(pos, playing, now);
        self.playing = playing;
        self.prev_poll_pos = Some(pos);
    }

    /// Take a report as the new anchor without the monotonic guards:
    /// used when a seek has just landed (or failed) and the reported
    /// position is the truth.
    fn adopt_report(&mut self, pos: f64, playing: bool, now: Instant) {
        self.anchor_pos = pos;
        self.anchor_at = now;
        self.playing = playing;
        self.prev_poll_pos = Some(pos);
        self.last_same_poll_at = None;
        self.play_stamp = now;
        self.had_forward = true;
    }

    /// The anchor maintenance rules (old `noteReport` body).
    fn note_core(&mut self, pos: f64, playing: bool, now: Instant) {
        // Local files report from the demuxer without the catalog expand
        // path. Follow their reports directly instead of letting the
        // monotonic interpolation run ahead of the audio.
        if playing && self.tight_sync {
            let est = self.est_at(now);
            if pos < est - TIGHT_SYNC_LAG_MS {
                self.anchor_pos = pos;
                self.anchor_at = now;
            } else {
                self.anchor_pos = pos.max(est);
                self.anchor_at = now;
            }
            return;
        }
        if !self.had_forward {
            if now < self.play_stamp + Duration::from_secs(3) && pos < self.anchor_pos {
                return;
            }
            if pos >= self.anchor_pos {
                self.had_forward = true;
            }
        } else if now < self.play_stamp + Duration::from_millis(1500)
            && pos < self.est_at(now) - 400.0
        {
            return;
        }
        if playing {
            let est = self.est_at(now);
            if pos < est - BACKWARD_TOLERANCE_MS {
                // Steady-state large backward jump with no local seek in
                // flight: external restart (OS previous past ~3s) or an
                // OS seek-back. Follow it — without this every later
                // report also looks "backward" and the display freezes.
                if self.had_forward
                    && now > self.seek_stamp + SEEK_SETTLE_GRACE
                    && pos < est - 2500.0
                {
                    self.anchor_pos = pos;
                    self.anchor_at = now;
                }
                return;
            }
            // Never snap the clock backward — reports lag the local
            // interpolation; adopting them verbatim made karaoke fill
            // stutter at the poll cadence.
            if pos >= est - 50.0 {
                self.anchor_pos = pos.max(est);
                self.anchor_at = now;
            }
            return;
        }
        // Paused: the report position is the truth.
        self.anchor_pos = pos;
        self.anchor_at = now;
    }
}

/// Live visual crossfade state driven by the audio engine's `mix_progress` (`0.0..=1.0`).
/// Keeps player bar, Kawarp background, immersive cover, metadata, and lyrics
/// smoothly synchronized to the real DJ blend without snapping early.
#[derive(Clone, Debug)]
pub struct MixVisualState {
    pub active: bool,
    /// Smoothed 60 FPS progress in `0.0..=1.0`.
    pub progress: f32,
    pub target: f32,
    pub from_title: String,
    pub from_artist: String,
    pub from_album: String,
    pub from_art: Option<String>,
    pub to_id: Option<String>,
    pub to_title: String,
    pub to_artist: String,
    pub to_album: String,
    pub to_art: Option<String>,
    last_step: Instant,
}

impl Default for MixVisualState {
    fn default() -> Self {
        Self {
            active: false,
            progress: 0.0,
            target: 0.0,
            from_title: String::new(),
            from_artist: String::new(),
            from_album: String::new(),
            from_art: None,
            to_id: None,
            to_title: String::new(),
            to_artist: String::new(),
            to_album: String::new(),
            to_art: None,
            last_step: Instant::now(),
        }
    }
}

impl MixVisualState {
    pub fn update_from_report(&mut self, report: &PlayerReport) {
        if let Some(p) = report.mix_progress {
            if !self.active {
                self.progress = p;
                self.last_step = Instant::now();
            }
            self.active = true;
            self.target = p.clamp(0.0, 1.0);
            if let Some(t) = &report.mix_from_title {
                self.from_title = t.clone();
            }
            if let Some(a) = &report.mix_from_artist {
                self.from_artist = a.clone();
            }
            if let Some(al) = &report.mix_from_album {
                self.from_album = al.clone();
            }
            if report.mix_from_art.is_some() {
                self.from_art = report.mix_from_art.clone();
            }
            if report.mix_to_id.is_some() {
                self.to_id = report.mix_to_id.clone();
            }
            if let Some(t) = &report.mix_to_title {
                self.to_title = t.clone();
            }
            if let Some(a) = &report.mix_to_artist {
                self.to_artist = a.clone();
            }
            if let Some(al) = &report.mix_to_album {
                self.to_album = al.clone();
            }
            if report.mix_to_art.is_some() {
                self.to_art = report.mix_to_art.clone();
            }
        } else if self.active {
            // Smoothly finish the final tail to 1.0 before clearing so there is zero snap.
            self.target = 1.0;
        }
    }

    /// Advance smoothed progress toward `target` at frame rate. Returns `true`
    /// while the visual mix is still active.
    pub fn step(&mut self) -> bool {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_step)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        self.last_step = now;
        if !self.active {
            return false;
        }
        let alpha = (dt * 14.0).clamp(0.08, 1.0);
        self.progress += (self.target - self.progress) * alpha;
        if self.target >= 0.999 && self.progress >= 0.992 {
            self.reset();
            return false;
        }
        true
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.progress = 0.0;
        self.target = 0.0;
        self.from_art = None;
        self.to_id = None;
        self.to_art = None;
    }
}

pub struct PlayerUi {
    /// Latest status report from the engine.
    pub report: Option<PlayerReport>,
    /// Smooth interpolated position shared by the bar, lyrics fill and
    /// the fullscreen panes (port of the old local `estPos` clock).
    pub clock: PosClock,
    /// UI mirror of the backend queue: play/append/play-next/clear keep
    /// both sides identical, so `player_next`/`player_previous` step the
    /// same list this view renders.
    pub queue: Vec<MirrorEntry>,
    /// Mirror index into `queue`.
    pub index: Option<usize>,
    /// Session gray set for store-dead ids (seeded from the backend's
    /// persisted set at boot, extended on unresolvable play failures).
    /// Dead entries render grayed and are never advanced into.
    pub dead: HashSet<String>,
    /// Artwork templates for tracks seen this session: the queue mirror
    /// keeps ids only, so the player bar resolves its cover through this
    /// map (populated from every list the UI plays from).
    pub art_by_track: HashMap<String, String>,
    /// Catalog album id per track id, so motion covers key once per album.
    pub album_by_track: HashMap<String, String>,
    /// In-flight `player_play` outcome (message → status, id adoption).
    pub play: Pending<PlayOutcome>,
    /// In-flight smooth transition handoff `(target_queue_index, outcome)`.
    transition: Pending<(usize, PlayOutcome)>,
    /// Once-per-track guard so smooth transitions fire at most once per track.
    pub(crate) transition_armed_for: Option<String>,
    /// Live visual mix choreography synced to `PlayerReport::mix_progress`.
    pub mix_vis: MixVisualState,
    /// Last time the <400 MB RSS pressure guard checked `/proc/self/statm`.
    last_rss_check: Instant,
    /// In-flight local seek. The clock stays pinned at the target until
    /// this answers and a report lands (or the settle grace expires).
    seek: Pending<()>,
    /// In-flight radio fill (fetch → append as autoplay entries).
    radio: Pending<RadioFill>,
    status: Pending<PlayerReport>,
    last_poll: Instant,
    was_playing: Option<bool>,
    last_track_id: Option<String>,
    last_detail: String,
    last_os_next: u64,
    last_os_prev: u64,
    last_os_replay: u64,
    /// Last raw engine report still had a source. The displayed `report`
    /// keeps a track id across a clearing stop, so Play must not treat
    /// that kept id as something `resume` can unpause.
    pub(crate) engine_has_source: bool,
    /// Once-per-track end dedupe (old `trackEndHandled`).
    pub(crate) ended_handled: Option<String>,
    /// User pressed pause (old `userPaused`): no auto-advance on stop.
    pub(crate) user_paused: bool,
    /// A play/jump is out and the player hasn't confirmed audio yet
    /// (old `awaitingPlayer`): requested id + when it was armed. While
    /// this is set every report except the matching *playing* one is
    /// load-window noise — the clock, adoption and the advance rules all
    /// wait (old poll's `if (awaitingPlayer) return`).
    pub(crate) awaiting: Option<(String, Instant)>,
    /// High-water position while the current track audibly plays (old
    /// `lastPlayingPos`): the dead-end collapse detector keys on this
    /// instead of a single-tick transition, because the stop and the
    /// position reset usually land on separate polls.
    last_playing_pos: u64,
    /// When `report` was stored. Jam sync ages a playing report from this
    /// instead of the smoothed UI clock, which hides decoder lag.
    pub(crate) report_at: Instant,
    /// Restored (position, duration) shown until the first report lands.
    pub restored: Option<(u64, u64)>,
    /// Pre-shuffle id order of the queue, snapshotted when shuffle turns
    /// on (and when a shuffled queue is played) — turning shuffle off
    /// sorts the remaining entries back into this order. Entries not in
    /// the snapshot (radio fills, play-next inserts) sink to the tail in
    /// arrival order.
    unshuffled: Option<Vec<String>>,
    /// Playlist/album origin for radio affinity (old `queueOrigin`).
    pub origin: Option<QueueOrigin>,
    /// Origin fills so far (rotates the artist coverage seeds).
    radio_fill_count: u32,
    radio_fetching: bool,
    /// Fill once on the next tick. Set when infinite mode turns on, and
    /// when the app boots with it already on — that path never passes
    /// through the mode button, which is what used to start the fill.
    radio_arm: bool,
    /// Consecutive dry fills per seed track: paginate deeper (max 8).
    radio_depth: HashMap<String, u32>,
    radio_retry_at: Option<Instant>,
    radio_retry_id: Option<String>,
    /// Track already reported as stalled (message once per track).
    radio_stall_for: Option<String>,
    /// Consecutive dry episodes; grows the retry backoff.
    radio_dry_streak: u32,
    last_radio_error: String,
    /// Last queue snapshot written to the session store.
    last_persist: Instant,
    discord_at: Option<Instant>,
    /// Position baked into the Discord timestamp. Compared with elapsed
    /// time so a seek resends and a healthy clock does not.
    discord_pos: Option<u64>,
    /// `(track id, title, playing, cover present)`.
    discord_key: Option<(String, String, bool, bool)>,
    pub volume_applied: f32,
    /// Last pushed 8D-effect toggle.
    eight_d_applied: bool,
    /// Volume to restore after a mute (`M`).
    pub(crate) mute_restore: Option<f32>,
    notifications_applied: bool,
    discord_applied: bool,
    discord_app_id_applied: String,
    settings_bootstrapped: bool,
    pub seeking: bool,
}

impl Default for PlayerUi {
    fn default() -> Self {
        Self {
            report: None,
            clock: PosClock::default(),
            queue: Vec::new(),
            index: None,
            dead: HashSet::new(),
            art_by_track: HashMap::new(),
            album_by_track: HashMap::new(),
            play: Pending::default(),
            transition: Pending::default(),
            transition_armed_for: None,
            mix_vis: MixVisualState::default(),
            last_rss_check: Instant::now(),
            seek: Pending::default(),
            radio: Pending::default(),
            status: Pending::default(),
            last_poll: Instant::now(),
            was_playing: None,
            last_track_id: None,
            last_detail: String::new(),
            last_os_next: 0,
            last_os_prev: 0,
            last_os_replay: 0,
            engine_has_source: false,
            ended_handled: None,
            user_paused: false,
            awaiting: None,
            last_playing_pos: 0,
            report_at: Instant::now(),
            restored: None,
            unshuffled: None,
            origin: None,
            radio_fill_count: 0,
            radio_fetching: false,
            radio_arm: false,
            radio_depth: HashMap::new(),
            radio_retry_at: None,
            radio_retry_id: None,
            radio_stall_for: None,
            radio_dry_streak: 0,
            last_radio_error: String::new(),
            last_persist: Instant::now(),
            discord_at: None,
            discord_pos: None,
            discord_key: None,
            volume_applied: f32::NAN,
            eight_d_applied: false,
            mute_restore: None,
            notifications_applied: false,
            discord_applied: false,
            discord_app_id_applied: String::new(),
            settings_bootstrapped: false,
            seeking: false,
        }
    }
}

impl PlayerUi {
    /// Remember artwork templates for these tracks, capped so long browsing
    /// sessions don't retain unbounded metadata maps.
    pub fn note_art(&mut self, tracks: &[Track]) {
        const MAP_CAP: usize = 500;
        for t in tracks {
            if let Some(a) = &t.artwork {
                if !a.url.is_empty() {
                    self.art_by_track
                        .entry(t.id.clone())
                        .or_insert_with(|| a.url.clone());
                }
            }
            if let Some(album) = t.album_id.as_deref().filter(|s| !s.is_empty()) {
                self.album_by_track
                    .entry(t.id.clone())
                    .or_insert_with(|| album.to_string());
            }
        }
        if self.art_by_track.len() > MAP_CAP || self.album_by_track.len() > MAP_CAP {
            let keep: HashSet<&str> = self.queue.iter().map(|e| e.item.id.as_str()).collect();
            if self.art_by_track.len() > MAP_CAP {
                let drop_keys: Vec<String> = self
                    .art_by_track
                    .keys()
                    .filter(|k| !keep.contains(k.as_str()))
                    .take(self.art_by_track.len() - MAP_CAP + 64)
                    .cloned()
                    .collect();
                for k in drop_keys {
                    self.art_by_track.remove(&k);
                }
            }
            if self.album_by_track.len() > MAP_CAP {
                let drop_keys: Vec<String> = self
                    .album_by_track
                    .keys()
                    .filter(|k| !keep.contains(k.as_str()))
                    .take(self.album_by_track.len() - MAP_CAP + 64)
                    .cloned()
                    .collect();
                for k in drop_keys {
                    self.album_by_track.remove(&k);
                }
            }
        }
    }

    /// Learn a store-dead id for the session: gray it everywhere it
    /// shows and never advance into it (old `markDead`). The backend
    /// persists its own set on unresolvable play errors; this is the
    /// in-memory view of it.
    fn mark_dead(&mut self, id: &str, why: &str) {
        if id.trim().is_empty() || !self.dead.insert(id.to_string()) {
            return;
        }
        eprintln!("sonora: unplayable, graying: {id} ({why})");
    }

    /// Per-track fill depth: consecutive dry fills for the SAME track
    /// paginate backend windows deeper (old depthFor, max 8).
    fn depth_for(&self, id: &str) -> u32 {
        self.radio_depth.get(id).copied().unwrap_or(0).min(8)
    }

    fn bump_depth(&mut self, id: &str) -> u32 {
        let d = (self.radio_depth.get(id).copied().unwrap_or(0) + 1).min(8);
        self.radio_depth.insert(id.to_string(), d);
        if self.radio_depth.len() > 50 {
            if let Some(k) = self.radio_depth.keys().next().cloned() {
                self.radio_depth.remove(&k);
            }
        }
        d
    }

    /// Top the infinite queue up on the next tick. Turning the mode on
    /// does this immediately; booting with it already selected does too,
    /// because that never goes through the mode button.
    pub fn arm_radio(&mut self) {
        self.radio_arm = true;
    }

    /// Drop the pending radio retry (old cancelRadioRetry): any
    /// navigation, fresh play, clear, or toggle-off cancels it.
    pub fn cancel_radio_retry(&mut self) {
        self.radio_retry_at = None;
        self.radio_retry_id = None;
        self.radio_stall_for = None;
        self.radio_dry_streak = 0;
    }

    /// One pending retry while the queue sits exhausted with Infinite on
    /// (old scheduleRadioRetry): backs off 15s → 30s → 60s so a hopeless
    /// stall doesn't hammer the API.
    fn schedule_radio_retry(&mut self, current_id: Option<String>, infinite: bool) {
        if !infinite || self.radio_retry_at.is_some() {
            return;
        }
        let Some(id) = current_id else {
            return;
        };
        let delay =
            Duration::from_millis((RETRY_BASE.as_millis() as u64) << self.radio_dry_streak.min(2))
                .min(Duration::from_secs(60));
        self.radio_dry_streak += 1;
        self.radio_retry_at = Some(Instant::now() + delay);
        self.radio_retry_id = Some(id);
    }
}

impl SonoraApp {
    pub fn tick_player(&mut self, ctx: &egui::Context) {
        // Consume finished calls.
        self.player.status.poll();
        self.player.play.poll();
        self.player.transition.poll();
        self.player.radio.poll();
        if let Some((next_idx, out)) = self.player.transition.value.take() {
            self.on_transition_committed(next_idx, out, ctx);
        }
        if let Some(err) = self.player.transition.error.take() {
            if err == "sought back" {
                self.player.transition_armed_for = None;
            }
            // Cache miss or superseded — fall back silently to normal `on_track_end`.
            self.log_dbg(format!("transition fallback: {err}"));
        }
        // A seek answers when the backend has actually landed (or given
        // up): release the clock's pin then, not on a fixed timer.
        let seek_was_busy = self.player.seek.busy();
        self.player.seek.poll();
        if seek_was_busy && !self.player.seek.busy() {
            if let Some(err) = self.player.seek.error.take() {
                self.player.clock.abort_seek();
                self.set_status(crate::backend::friendly_error(&err));
                self.log(format!("seek: {err}"));
            } else {
                self.player.seek.value.take();
                self.player.clock.confirm_seek();
            }
        }
        if let Some(out) = self.player.play.value.take() {
            self.adopt_played_id(out);
        }
        if let Some(err) = self.player.play.error.take() {
            // 401 gets the plain-words version in the status line; the
            // raw error stays in the log and drives dead-id learning.
            self.set_status(crate::backend::friendly_error(&err));
            self.log(err.clone());
            // Store-dead despite metadata: learn it (gray + skip) for
            // the session (old markDead on UNRESOLVABLE errors).
            if shell::commands::is_unresolvable_play_error(&err) {
                if let Some(cur) = self.current_id() {
                    self.player.mark_dead(&cur, "play failed");
                }
            }
        }
        if let Some(fill) = self.player.radio.value.take() {
            self.on_radio_fill(fill, ctx);
        }
        if let Some(err) = self.player.radio.error.take() {
            self.player.radio_fetching = false;
            self.log(format!("radio: {err}"));
        }

        // Surface fire-and-forget outcomes (settings toggles, playlist
        // mutations, auth actions …). Batch append errors name dead ids
        // inline: gray and drop them from the mirror.
        let notices = self.backend.take_notices();
        for msg in notices {
            self.drop_unresolved(&msg);
            // A dead session is announced in words, not as a raw 401 line.
            self.set_status(crate::backend::friendly_error(&msg));
            self.log(msg);
        }
        // React to a fresh report.
        if let Some(report) = self.player.status.value.take() {
            self.on_report(report, ctx);
        }

        // Infinite mode asked for a top-up (boot with the mode already
        // on, or the user just turned it on). A fill already in flight
        // keeps the request for the next tick.
        if self.player.radio_arm {
            if !self.settings.infinite {
                self.player.radio_arm = false;
            } else if !self.player.radio_fetching && !self.player.radio.busy() {
                self.player.radio_arm = false;
                self.maybe_fill_radio(ctx);
            }
        }

        // Radio retry due (queue exhausted with Infinite on).
        if let Some(at) = self.player.radio_retry_at {
            if Instant::now() >= at {
                self.player.radio_retry_at = None;
                let same_track = self
                    .player
                    .radio_retry_id
                    .take()
                    .is_some_and(|id| self.current_id().as_deref() == Some(id.as_str()));
                if same_track && self.settings.infinite {
                    if self.player.user_paused {
                        self.player
                            .schedule_radio_retry(self.current_id(), self.settings.infinite);
                    } else {
                        self.maybe_fill_radio(ctx);
                    }
                }
            }
        }

        // Keep the poll chain alive. Poll faster during jams or active DJ mixes
        // so Apple Music-style mix animations stay silky smooth.
        let cadence = if self.player.mix_vis.active {
            Duration::from_millis(60)
        } else if self.jam.pending_sync || self.jam.guest_seek.busy() {
            Duration::from_millis(80)
        } else {
            POLL
        };
        if !self.player.status.busy() && self.player.status.value.is_none() {
            let since = self.player.last_poll.elapsed();
            if since >= cadence {
                let state = self.backend.state.clone();
                let rx =
                    self.backend.call(
                        ctx,
                        async move { shell::commands::player_status(&state).await },
                    );
                self.player.status.start(rx);
                self.player.last_poll = Instant::now();
            }
        }

        // Advance smoothed 60 FPS mix animation progress & enforce < 400 MB RSS budget.
        let mix_animating = self.player.mix_vis.step();
        if self.player.last_rss_check.elapsed() >= Duration::from_secs(4) {
            self.player.last_rss_check = Instant::now();
            self.enforce_rss_budget();
        }

        // Persist the mirror periodically while playing (old pollTick%40).
        if self
            .player
            .report
            .as_ref()
            .map(|r| r.playing)
            .unwrap_or(false)
            && self.player.last_persist.elapsed() >= Duration::from_secs(10)
        {
            self.persist_now();
        }

        // Push settings-derived integrations on change (+ once at boot).
        self.apply_integrations(ctx);

        // Discord: track, play, cover, and seek. A matching clock is not
        // rewritten — resending the timestamp is what made it jump.
        self.maybe_push_discord(ctx);

        // The interpolated position (bar readout + karaoke fill)
        // advances every frame while playing — repaint continuously
        // instead of at the 250ms poll cadence.
        if self.player.clock.is_playing() || mix_animating {
            ctx.request_repaint();
        }
        ctx.request_repaint_after(cadence);
    }

    fn on_report(&mut self, report: PlayerReport, ctx: &egui::Context) {
        let tid = report.track_id.clone();
        self.player.engine_has_source = report.engine_has_source;

        // Player detail line (resolution failures surface as activity).
        if !report.detail.is_empty() && report.detail != self.player.last_detail {
            self.player.last_detail = report.detail.clone();
            if report.detail.contains("could not be resolved") {
                self.log_dbg(format!("player: {}", report.detail));
            } else {
                self.set_status(format!("Player: {}", report.detail));
            }
        }

        // OS media-key skips arrive as counter bumps (MPRIS), never as
        // blind backend commands — execute each as a UI queue jump, same
        // as the in-app buttons (old poll handler). They run before the
        // load-window check below so an OS key keeps working while a play
        // is still loading (and re-arms that window when it jumps).
        let os_next = report.os_next;
        if os_next != self.player.last_os_next {
            let diff = os_next.saturating_sub(self.player.last_os_next);
            let delta = if (1..=8).contains(&diff) { diff } else { 1 };
            for _ in 0..delta {
                self.on_next(ctx);
            }
        }
        let os_prev = report.os_prev;
        if os_prev != self.player.last_os_prev {
            let diff = os_prev.saturating_sub(self.player.last_os_prev);
            let delta = if (1..=8).contains(&diff) { diff } else { 1 };
            for _ in 0..delta {
                self.on_prev(ctx);
            }
        }
        self.player.last_os_next = os_next;
        self.player.last_os_prev = os_prev;
        let os_replay = report.os_replay;
        if os_replay != self.player.last_os_replay {
            if let Some(i) = self.player.index {
                self.jump_to(ctx, i);
            }
        }
        self.player.last_os_replay = os_replay;

        // Load window: a play/jump is out and the player has not confirmed
        // audio yet. Reports in here still describe the previous track or
        // the paused loading state — only the counters above move; the
        // clock, the adoption and both advance rules wait for the matching
        // playing report (old `awaitingPlayer` / `if (awaitingPlayer) return`).
        let mut load_confirmed = false;
        if let Some((want, since)) = &self.player.awaiting {
            let want = want.clone();
            let since = *since;
            let confirmed = report.playing && report.track_id.as_deref() == Some(want.as_str());
            if !confirmed && since.elapsed() < LOAD_CONFIRM_TIMEOUT {
                self.player.was_playing = Some(report.playing);
                return;
            }
            self.player.awaiting = None;
            load_confirmed = true;
        }

        // The engine went silent (cleared or stopped, no track reported).
        // Keep what the UI shows: a track already on screen keeps its
        // metadata and freezes paused (old syncFromPlayerReport's no-track
        // branch), and a restored session keeps its seeded position — an
        // all-empty report must not zero the spot the bar and the karaoke
        // fill resume from. Only a real report may move them.
        if tid.is_none() && !report.playing {
            if let Some(mut kept) = self.player.report.clone().filter(|p| p.track_id.is_some()) {
                let dur = if report.duration_ms > 0 {
                    report.duration_ms
                } else {
                    kept.duration_ms
                };
                let pos = report.position_ms.min(dur);
                self.player.clock.on_track_change(pos, dur, false);
                kept.playing = false;
                kept.position_ms = pos;
                kept.duration_ms = dur;
                kept.os_next = report.os_next;
                kept.os_prev = report.os_prev;
                kept.detail = report.detail.clone();
                self.player.was_playing = Some(false);
                self.player.report = Some(kept);
                return;
            }
            if self.player.restored.is_some() {
                self.player.was_playing = Some(false);
                return;
            }
        }

        // Local-file reports come straight from the demuxer, so they can be
        // trusted over wall-clock interpolation. Catalog tracks keep the
        // looser rules that avoid karaoke stutter on laggy polls.
        let tight_sync = self.current_entry().is_some_and(|e| e.item.kind == "file");
        self.player.clock.tight_sync = tight_sync;

        let track_changed = tid != self.player.last_track_id;
        if track_changed {
            self.player.ended_handled = None;
            self.player.transition_armed_for = None;
            crate::lyric_text::clear_cache();
            self.covers.trim_to_pinned();
            shell::trim_allocator();
            // A track switch re-anchors the smooth clock on this
            // report's own position (old resetProgress + adopt
            // seeding); same-track reports then maintain it in `note`.
            self.player.clock.on_track_change(
                report.position_ms,
                report.duration_ms,
                report.playing,
            );
            // The collapse high-water mark restarts from this report's
            // position (old confirmPlayerPlaying / adoptExternalTrack
            // seeding): the dead-end detector must never compare across
            // two different tracks.
            self.player.last_playing_pos = report.position_ms;
            if tid.is_some() {
                // Re-adopt the queue index for the now-playing track; a
                // storefront-resolved id swaps into the mirror entry so
                // later jumps and ends match on it (old adoptPlayedId).
                if let Some(i) = self.find_queue_index(&report) {
                    self.player.index = Some(i);
                    if let Some(tid) = &tid {
                        let old = self.player.queue[i].item.id.clone();
                        if &old != tid {
                            self.player.queue[i].item.id = tid.clone();
                            self.log_dbg(format!("adopted resolved id {old} → {tid}"));
                        }
                    }
                }
                if let Some(title) = report.title.clone() {
                    let artist = report.artist.clone().unwrap_or_default();
                    let line = if artist.is_empty() {
                        format!("▶ {title}")
                    } else {
                        format!("▶ {title} — {artist}")
                    };
                    self.log(line);
                }
                // Only audible tracks go into the tray's quick-switch
                // list: a restored session reports its paused track on
                // boot, and that is not a "recently played" event.
                if report.playing {
                    if let Some(entry) = self.current_entry().cloned() {
                        self.note_recent_song(&entry);
                    }
                }
                // Top the radio up when a new track lands (old
                // adoptExternalTrack called maybeFillRadio here).
                self.maybe_fill_radio(ctx);
            }
        }

        let playing_flipped = self.player.was_playing != Some(report.playing);

        // High-water mark while audibly playing the current track (feeds
        // the dead-end collapse detector below; reports for anything else
        // must not pollute it).
        if report.playing
            && self.current_id().is_some()
            && (tid.is_none() || self.current_id().as_deref() == tid.as_deref())
            && report.position_ms > self.player.last_playing_pos
        {
            self.player.last_playing_pos = report.position_ms;
        }

        // Dead-end collapse (old poll block): the engine reports some
        // natural ends — and an OS next at a player dead end — as stopped
        // at ~0 instead of ~= duration, with the stop and the position
        // reset landing on SEPARATE polls. Key off the high-water mark
        // rather than a single-tick transition: collapsed from clearly
        // in-track to ~0 while paused, with no local seek in flight (a
        // plain pause keeps its position and our own seek refreshes the
        // seek stamp, so neither trips this).
        let collapsed = !report.playing
            && !self.player.user_paused
            && match (&tid, self.current_id()) {
                (Some(t), Some(cur)) => t == &cur,
                (None, Some(_)) => true,
                (_, None) => false,
            }
            && self.player.clock.since_seek() > COLLAPSE_SEEK_QUIET
            && report.position_ms < COLLAPSE_HEAD_MS
            && self
                .player
                .last_playing_pos
                .saturating_sub(report.position_ms)
                > COLLAPSE_DROP_MS;
        if collapsed {
            if let Some(cur) = self.current_id() {
                if self.player.ended_handled.as_deref() != Some(cur.as_str())
                    && !self.player.transition.busy()
                {
                    self.player.ended_handled = Some(cur);
                    self.log_dbg("external skip at dead end → advancing");
                    self.on_track_end(ctx);
                }
            }
        } else {
            // Track end (old maybeAutoAdvance signature): was playing →
            // stopped on the same track with the playhead at the end. A
            // mid-track pause does not qualify, and a pending jump owns the
            // UI meanwhile.
            // A saved file often ends a little before the catalog duration,
            // and the mixer then reports "no source" with the playhead
            // short of that label. That is still the end of the song.
            let heard = self.player.last_playing_pos.max(report.position_ms);
            let played_out = !report.engine_has_source
                && report.duration_ms > 0
                && heard.saturating_mul(20) >= report.duration_ms.saturating_mul(19);
            let ended = self.player.was_playing == Some(true)
                && !report.playing
                && !track_changed
                && tid.is_some()
                && report.duration_ms > 0
                && (report.position_ms + END_GRACE_MS >= report.duration_ms || played_out)
                && !self.player.user_paused
                && !self.player.play.busy()
                && self.current_id().as_deref() == tid.as_deref();
            let already = self.player.ended_handled.as_deref() == tid.as_deref() && tid.is_some();
            // A running mix owns the handoff. Jumping here starts the next
            // song at sample 0 and the overlap never plays.
            if ended && !already && !self.player.transition.busy() {
                self.player.ended_handled = tid.clone();
                self.on_track_end(ctx);
            }
        }

        // One of the advance rules above jumped: the new load owns the
        // readout (frozen at 0:00 with the requested metadata), so this
        // report must neither restart the clock nor overwrite the bar.
        if self.player.awaiting.is_some() {
            self.player.was_playing = Some(report.playing);
            return;
        }

        // Feed the smooth position clock (old noteReport): the bar,
        // karaoke fill and the fullscreen panes read `clock.est()` so
        // the 250ms poll cadence never shows up as stutter.
        let dragging = self.player.seeking;
        self.player.clock.note(
            report.position_ms,
            report.playing,
            dragging,
            report.duration_ms,
        );

        self.player.was_playing = Some(report.playing);
        self.player.last_track_id = tid;
        self.player.report_at = Instant::now();
        self.player.mix_vis.update_from_report(&report);
        if let Some(ref next_art) = self.player.mix_vis.to_art {
            // Keep incoming thumbnail warm (128² = 64 KB); Kawarp consumes
            // `dyn_pixels` directly from `tick_dynamic_bg`.
            let _ = self.covers.get(ctx, &self.backend, next_art, 128);
        }
        self.player.report = Some(report);
        self.maybe_trigger_transition(ctx);
        if self.jam.is_host() {
            self.on_host_report(track_changed, playing_flipped, load_confirmed);
        } else if self.jam.is_guest() {
            self.on_guest_report(ctx, load_confirmed);
        }
    }

    /// Engine position, aged a little while it is playing. Jam sync uses
    /// this instead of the smoothed bar clock, which ignores decoder lag
    /// and a seek that is still waiting on audio.
    pub(crate) fn live_audio_pos_ms(&self) -> Option<u64> {
        let report = self.player.report.as_ref()?;
        if !report.playing {
            return Some(report.position_ms);
        }
        let extra = self.player.report_at.elapsed().as_millis() as u64;
        let pos = report.position_ms.saturating_add(extra.min(500));
        let dur = report.duration_ms;
        Some(if dur == 0 { pos } else { pos.min(dur) })
    }

    /// Ask for a status report on the next turn of the runtime. A jam seek
    /// that waited on decode uses this so the follow-up snap is not stuck
    /// behind the normal poll interval.
    pub(crate) fn poll_now(&mut self, ctx: &egui::Context) {
        if self.player.status.busy() {
            return;
        }
        let state = self.backend.state.clone();
        let rx = self.backend.call(
            ctx,
            async move { shell::commands::player_status(&state).await },
        );
        self.player.status.start(rx);
        self.player.last_poll = Instant::now();
    }

    /// The mirror's current entry, if any.
    pub(crate) fn current_entry(&self) -> Option<&MirrorEntry> {
        self.player.index.and_then(|i| self.player.queue.get(i))
    }

    /// Now-playing track id for the chrome (lyrics, art, motion slots):
    /// the engine's report when it names a track, else the mirror — a
    /// restored session has no report yet but must still key its art,
    /// palette and lyric fetches.
    pub(crate) fn now_playing_id(&self) -> Option<String> {
        self.player
            .report
            .as_ref()
            .and_then(|r| r.track_id.clone())
            .or_else(|| self.current_entry().map(|e| e.item.id.clone()))
    }

    /// Now-playing metadata for the chrome (bar, fullscreen): the engine's
    /// report when it carries a title, else the mirror's current entry — a
    /// restored session exists only on the mirror until something plays,
    /// and the report is engine-owned state that must not be faked from
    /// here (old `current`, which the web UI kept independently).
    pub(crate) fn now_meta(&self) -> (String, String, String) {
        if let Some(r) = self
            .player
            .report
            .as_ref()
            .filter(|r| r.title.is_some() && !r.title.as_deref().unwrap_or("").is_empty())
        {
            return (
                r.title.clone().unwrap_or_default(),
                r.artist.clone().unwrap_or_default(),
                r.album.clone().unwrap_or_default(),
            );
        }
        match self.current_entry() {
            Some(e) => (
                e.item.title.clone().unwrap_or_default(),
                e.item.artist.clone().unwrap_or_default(),
                e.album.clone().unwrap_or_default(),
            ),
            None => (String::new(), String::new(), String::new()),
        }
    }

    pub(crate) fn current_id(&self) -> Option<String> {
        self.current_entry().map(|e| e.item.id.clone())
    }

    /// Artwork template for the current track. The bar/overlay resolve
    /// through `art_by_track` (filled when playing from a list), but a
    /// restored session carries artwork only on the queue mirror entry —
    /// fall back to it so covers + the theming palette still appear.
    ///
    /// A catalog template wins over a saved cover: only it can be
    /// requested at the surface's size (the immersive cover asks for
    /// 800px). A downloaded track's file is the offline fallback.
    pub fn current_art(&self) -> Option<String> {
        let tid = self.now_playing_id();
        let raw = tid
            .as_ref()
            .and_then(|id| self.player.art_by_track.get(id).cloned())
            .or_else(|| self.current_entry().and_then(|e| e.art.clone()));
        prefer_display_art(raw, self.current_art_local())
    }

    pub(crate) fn motion_album(&self, song_id: &str) -> Option<String> {
        self.player
            .album_by_track
            .get(song_id)
            .cloned()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.backend
                    .state
                    .downloads
                    .entry(song_id)
                    .and_then(|e| e.album_id)
                    .filter(|s| !s.is_empty())
            })
    }

    /// Album key when that manifest is the one to fetch or show. A song
    /// key already on disk (older builds cached per track) keeps working
    /// offline; the bodies are still collapsed to one copy on load.
    pub(crate) fn motion_cache_key(&self, song_id: &str) -> String {
        let song_key = format!("s:{song_id}");
        let Some(album) = self.motion_album(song_id) else {
            return song_key;
        };
        let album_key = crate::motion::cache_key(song_id, Some(album.as_str()));
        if self.motion.cached(&album_key) || !self.motion.cached(&song_key) {
            album_key
        } else {
            song_key
        }
    }

    /// Saved cover for the current track, when it is downloaded. Callers
    /// paint it until the sized catalog template lands, or in its place
    /// when that fetch fails offline.
    pub fn current_art_local(&self) -> Option<String> {
        let id = self.now_playing_id()?;
        self.backend
            .state
            .downloads
            .cover_file(&id)
            .map(|p| p.display().to_string())
    }

    /// Locate the queue entry for a report: exact id first (neighbors
    /// resolve duplicates directionally), then title/artist fallback for
    /// storefront-re-resolved ids. Returns `None` when nothing matches.
    fn find_queue_index(&self, report: &PlayerReport) -> Option<usize> {
        let tid = report.track_id.as_deref()?;
        let q = &self.player.queue;
        if let Some(cur) = self.player.index {
            if q.get(cur + 1).map(|e| e.item.id.as_str()) == Some(tid) {
                return Some(cur + 1);
            }
            if cur > 0 && q.get(cur - 1).map(|e| e.item.id.as_str()) == Some(tid) {
                return Some(cur - 1);
            }
        }
        if let Some(at) = q.iter().position(|e| e.item.id == tid) {
            return Some(at);
        }
        let title = report.title.as_deref()?.trim().to_lowercase();
        if title.is_empty() {
            return None;
        }
        let artist = report.artist.as_deref().unwrap_or("").trim().to_lowercase();
        q.iter().position(|e| {
            e.item
                .title
                .as_deref()
                .map(|t| t.trim().to_lowercase() == title)
                .unwrap_or(false)
                && e.item
                    .artist
                    .as_deref()
                    .map(|a| a.trim().to_lowercase() == artist)
                    .unwrap_or(true)
        })
    }

    /// Apply a `player_play` result: surface the message and, when the
    /// engine resolved a different id (library → catalog), swap it into
    /// the current mirror entry (old adoptPlayedId).
    fn adopt_played_id(&mut self, out: PlayOutcome) {
        self.set_status(out.message);
        let Some(pid) = out.track_id.filter(|p| !p.is_empty()) else {
            return;
        };
        let Some(i) = self.player.index else {
            return;
        };
        let old = self.player.queue[i].item.id.clone();
        if old == pid {
            return;
        }
        self.player.queue[i].item.id = pid.clone();
        if let Some(art) = self.player.art_by_track.get(&old).cloned() {
            self.player.art_by_track.entry(pid.clone()).or_insert(art);
        }
        if let Some(album) = self.player.album_by_track.get(&old).cloned() {
            self.player
                .album_by_track
                .entry(pid.clone())
                .or_insert(album);
        }
        self.log_dbg(format!("play resolved {old} → {pid}"));
        if self.jam.is_host() {
            self.sync_jam_host();
        }
        // Follow the intent where it is tracked: the load window now waits
        // for the id that is actually audible, and the bar/lyrics show it
        // (old adoptPlayedId's awaitingTrackId/current swap).
        if let Some((want, _)) = &mut self.player.awaiting {
            if *want == old {
                *want = pid.clone();
            }
        }
        if let Some(r) = &mut self.player.report {
            if r.track_id.as_deref() == Some(old.as_str()) {
                r.track_id = Some(pid.clone());
            }
        }
    }

    fn is_dead(&self, e: &MirrorEntry) -> bool {
        self.player.dead.contains(&e.item.id)
    }

    /// Next playable queue position from the current index walking `dir`,
    /// skipping dead entries (old nextPlayableIndex). `None` when nothing
    /// in that direction is playable.
    fn next_playable(&self, dir: i64) -> Option<usize> {
        let base = self.player.index.map(|i| i as i64).unwrap_or(-1);
        let mut i = base + dir;
        while i >= 0 && (i as usize) < self.player.queue.len() {
            if !self.is_dead(&self.player.queue[i as usize]) {
                return Some(i as usize);
            }
            i += dir;
        }
        None
    }

    /// First playable row. Loop-queue wraps onto this.
    fn first_playable(&self) -> Option<usize> {
        self.player.queue.iter().position(|e| !self.is_dead(e))
    }

    /// Last playable row. Previous from the head wraps onto this.
    fn last_playable(&self) -> Option<usize> {
        self.player.queue.iter().rposition(|e| !self.is_dead(e))
    }

    /// Batch append/resolve errors name the dead ids inline (old
    /// handleResolveError): gray them and drop them from the mirror.
    fn drop_unresolved(&mut self, text: &str) {
        const PHRASE: &str = "could not be resolved:";
        let lower = text.to_lowercase();
        let Some(pos) = lower.find(PHRASE) else {
            return;
        };
        let ids: Vec<String> = text[pos + PHRASE.len()..]
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned())
            .collect();
        if ids.is_empty() {
            return;
        }
        for id in &ids {
            self.player.mark_dead(id, "unresolvable");
        }
        self.player.queue.retain(|e| !ids.contains(&e.item.id));
        if self.player.queue.is_empty() {
            self.player.index = None;
        } else if let Some(i) = self.player.index {
            self.player.index = Some(i.min(self.player.queue.len() - 1));
        }
        self.log_dbg(format!("dropped unresolvable: {}", ids.join(", ")));
    }

    /// Decide whether the current playing report has entered the smooth
    /// transition lead window for the upcoming track. Pure predicate so it
    /// can be unit-tested without an audio device.
    pub(crate) fn should_trigger_transition(&self, report: &PlayerReport) -> Option<(usize, bool)> {
        if self.settings.transition.mode == shell::TransitionMode::Off {
            return None;
        }
        if !report.playing
            || self.player.user_paused
            || self.jam.is_guest()
            || self.player.play.busy()
            || self.player.transition.busy()
            || self.player.awaiting.is_some()
            || self.player.seeking
        {
            return None;
        }
        let cur_id = report.track_id.as_deref()?;
        if self.current_id().as_deref() != Some(cur_id) {
            return None;
        }
        if self.player.transition_armed_for.as_deref() == Some(cur_id) {
            return None;
        }
        let next_idx = if self.settings.loop_one {
            self.player.index?
        } else if let Some(nx) = self.next_playable(1) {
            nx
        } else if self.settings.loop_queue {
            self.first_playable()?
        } else {
            return None;
        };
        let cur_album = self
            .current_entry()
            .and_then(|e| e.album.as_deref())
            .filter(|a| !a.is_empty());
        let next_album = self
            .player
            .queue
            .get(next_idx)
            .and_then(|e| e.album.as_deref())
            .filter(|a| !a.is_empty());
        let same_album = match (cur_album, next_album) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        };
        // The engine duration is sometimes only the decoded frontier. The
        // queue row is the catalog length; arming on the frontier cuts the
        // song about a minute in.
        let duration_ms = report.duration_ms.max(
            self.current_entry()
                .and_then(|e| e.duration_ms)
                .unwrap_or(0),
        );
        if duration_ms < 5_000 {
            return None;
        }
        let remaining_ms = duration_ms.saturating_sub(report.position_ms);
        let lead_ms = self
            .settings
            .transition
            .stage_lead_ms(same_album)
            .min(duration_ms / 2);
        if remaining_ms <= lead_ms {
            Some((next_idx, same_album))
        } else {
            None
        }
    }

    fn maybe_trigger_transition(&mut self, ctx: &egui::Context) {
        let Some(report) = self.player.report.clone() else {
            return;
        };
        let Some((next_idx, same_album)) = self.should_trigger_transition(&report) else {
            return;
        };
        let Some(next_entry) = self.player.queue.get(next_idx).cloned() else {
            return;
        };
        // Mark armed now so a cache miss falls back cleanly to `on_track_end`
        // instead of re-checking every 250 ms poll.
        self.player.transition_armed_for = report.track_id.clone();
        // Pre-warm incoming 128² thumbnail (64 KB, shared with Kawarp/palette).
        if let Some(ref art) = next_entry.art {
            let _ = self.covers.get(ctx, &self.backend, art, 128);
        }
        // Last lyric end only delays the incoming vocal. It does not move the exit.
        let last_lyric_end_ms = report
            .track_id
            .as_deref()
            .and_then(|id| self.lyrics.last_lyric_end_ms(id));
        let ahead: Vec<QueueItem> = self
            .player
            .queue
            .iter()
            .skip(next_idx + 1)
            .take(MIRROR_AHEAD)
            .map(|e| e.item.clone())
            .collect();
        let config = self.settings.transition;
        let state = self.backend.state.clone();
        let catalog_end_ms = report.duration_ms.max(
            self.current_entry()
                .and_then(|e| e.duration_ms)
                .unwrap_or(0),
        );
        let rx = self.backend.call(ctx, async move {
            shell::commands::player_transition_next(
                &state,
                next_entry.item,
                ahead,
                next_entry.album,
                next_entry.art,
                next_entry.duration_ms,
                config,
                same_album,
                last_lyric_end_ms,
                catalog_end_ms,
            )
            .await
            .map(|r| {
                (
                    next_idx,
                    PlayOutcome {
                        track_id: (!r.track_id.is_empty()).then_some(r.track_id),
                        message: r.message,
                    },
                )
            })
        });
        self.player.transition.start(rx);
    }

    /// Hard RAM ceiling safeguard: if process RSS ever reaches `RSS_GUARD_MB`,
    /// shed unpinned covers, inactive lyric/motion caches (never tearing down
    /// fullscreen's active animated cover or visible lyrics), and glibc arenas.
    pub(crate) fn enforce_rss_budget(&mut self) {
        if let Some(mb) = shell::process_rss_mb() {
            if mb >= shell::RSS_GUARD_MB {
                if !self.fullscreen {
                    self.motion.release_all();
                }
                self.covers.trim_to_pinned();
                if !self.fullscreen && self.view != crate::app::View::Lyrics {
                    crate::lyric_text::clear_cache();
                }
                shell::trim_allocator();
                self.log_dbg(format!("rss guard trimmed caches at {mb} MB"));
            }
        }
    }

    fn on_transition_committed(&mut self, next_idx: usize, out: PlayOutcome, ctx: &egui::Context) {
        let Some(entry) = self.player.queue.get(next_idx).cloned() else {
            return;
        };
        let prev_mix = self.player.report.as_ref().and_then(|r| r.mix_progress);
        let live_pos = self
            .player
            .report
            .as_ref()
            .filter(|r| r.track_id.as_deref() == Some(entry.item.id.as_str()))
            .map(|r| r.position_ms)
            .unwrap_or(0);
        self.player.index = Some(next_idx);
        self.player.ended_handled = None;
        self.player.transition_armed_for = None;
        self.player.last_playing_pos = live_pos;
        let dur = entry.duration_ms.unwrap_or(0);
        self.player.clock.on_track_change(live_pos, dur, true);
        self.player.report = Some(PlayerReport {
            playing: true,
            track_id: Some(entry.item.id.clone()),
            title: entry.item.title.clone(),
            artist: entry.item.artist.clone(),
            album: entry.album.clone(),
            art_url: entry.art.clone(),
            position_ms: live_pos,
            duration_ms: dur,
            mix_progress: prev_mix,
            engine_has_source: true,
            ..PlayerReport::default()
        });
        self.player.last_track_id = Some(entry.item.id);
        self.player.was_playing = Some(true);
        self.player.report_at = Instant::now();
        self.adopt_played_id(out);
        crate::lyric_text::clear_cache();
        self.covers.trim_to_pinned();
        shell::trim_allocator();
        self.enforce_rss_budget();
        self.persist_now();
        self.maybe_fill_radio(ctx);
        self.maybe_push_discord(ctx);
        self.sync_jam_host();
    }

    /// End of the current track (old maybeAutoAdvance tail): loop-one
    /// replays it, else advance to the next playable entry; loop-queue
    /// wraps to the first playable row; when the queue runs out, infinite
    /// mode fills from radio and retries.
    fn on_track_end(&mut self, ctx: &egui::Context) {
        // Guests follow the host's track changes. Advancing locally would
        // race the room and play the wrong song.
        if self.jam.is_guest() {
            return;
        }
        if self.settings.loop_one {
            if let Some(i) = self.player.index {
                if let Some(title) = self.player.report.as_ref().and_then(|r| r.title.clone()) {
                    self.set_status(format!("Looping “{title}”"));
                }
                self.jump_to(ctx, i);
                return;
            }
        }
        if let Some(nx) = self.next_playable(1) {
            self.jump_to(ctx, nx);
            return;
        }
        if self.settings.loop_queue {
            if let Some(i) = self.first_playable() {
                self.set_status("Looping the queue");
                self.jump_to(ctx, i);
                return;
            }
        }
        self.maybe_fill_radio(ctx);
        if let Some(nx) = self.next_playable(1) {
            self.jump_to(ctx, nx);
            return;
        }
        if self.settings.infinite {
            // Stall: message once per track, retry with backoff instead
            // of stopping (old scheduleRadioRetry).
            let cur = self.current_id();
            if cur.is_some() && self.player.radio_stall_for != cur {
                self.player.radio_stall_for = cur.clone();
                let why = if self.player.last_radio_error.is_empty() {
                    "no similar songs found".to_string()
                } else {
                    self.player.last_radio_error.clone()
                };
                self.set_status(format!("Infinite queue: {why} — retrying"));
            }
            let cur = self.current_id();
            self.player
                .schedule_radio_retry(cur, self.settings.infinite);
        } else {
            self.set_status("Queue finished");
        }
    }

    /// After a fill lands while a track-end is waiting: jump to the next
    /// playable entry, or keep retrying (old scheduleRadioRetry body).
    fn advance_after_fill(&mut self, ctx: &egui::Context) {
        if let Some(nx) = self.next_playable(1) {
            self.jump_to(ctx, nx);
        } else if self.settings.infinite {
            let cur = self.current_id();
            self.player
                .schedule_radio_retry(cur, self.settings.infinite);
        }
    }

    /// Grow the queue from radio when it runs thin (old maybeFillRadio):
    /// one fill at a time, seeded from the current track plus recent
    /// history, bridging through already-queued results into fresh
    /// neighborhoods. Appends land as autoplay entries.
    pub fn maybe_fill_radio(&mut self, ctx: &egui::Context) {
        if self.jam.is_guest() {
            return;
        }
        self.player.last_radio_error.clear();
        if !self.settings.infinite || self.player.radio_fetching || self.player.radio.busy() {
            return;
        }
        let Some(cur) = self.current_id() else {
            return;
        };
        let idx = self
            .player
            .index
            .unwrap_or(0)
            .min(self.player.queue.len().saturating_sub(1));
        let remaining = self.player.queue.len().saturating_sub(idx + 1);
        let user_remaining = self.player.queue[idx + 1..]
            .iter()
            .filter(|e| !e.radio)
            .count();
        if remaining > 2 && user_remaining > 1 {
            return;
        }
        let depth = self.player.depth_for(&cur);
        if depth > 0 {
            self.log_dbg(format!("radio: fill depth {depth} for {cur}"));
        }
        // Seeds: the current track plus recent history walking backwards
        // (up to 6), then origin coverage across the full artist range.
        let mut seeds: Vec<String> = Vec::new();
        let mut i = idx;
        loop {
            if let Some(id) = self.player.queue.get(i).map(|e| e.item.id.clone()) {
                if !id.is_empty() && !seeds.contains(&id) {
                    seeds.push(id);
                }
            }
            if seeds.len() >= 6 || i == 0 {
                break;
            }
            i -= 1;
        }
        if !seeds.contains(&cur) {
            seeds.insert(0, cur.clone());
        }
        if let Some(o) = &self.player.origin {
            let recent: HashSet<String> = seeds.iter().cloned().collect();
            for id in o.coverage_seeds(&recent, self.player.radio_fill_count, 8) {
                if !seeds.contains(&id) {
                    seeds.push(id);
                }
            }
        }
        let queued: HashSet<String> = self
            .player
            .queue
            .iter()
            .map(|e| e.item.id.clone())
            .collect();
        let dead = self.player.dead.clone();
        // Exclude what's already queued so the batch budget is spent on
        // genuinely fresh tracks.
        let len = self.player.queue.len();
        let exclude: Vec<String> = self
            .player
            .queue
            .iter()
            .skip(len.saturating_sub(200))
            .map(|e| e.item.id.clone())
            .collect();
        let origin = self.player.origin.clone();
        self.player.radio_fetching = true;
        let state = self.backend.state.clone();
        let rx = self.backend.call(ctx, async move {
            radio_fetch(state, seeds, queued, dead, depth, origin, exclude).await
        });
        self.player.radio.start(rx);
    }

    /// Append a successful radio fill as autoplay entries; dry fills
    /// deepen the next attempt's pagination and, when a track-end is
    /// waiting on the queue, advance or re-arm the retry.
    fn on_radio_fill(&mut self, fill: RadioFill, ctx: &egui::Context) {
        self.player.radio_fetching = false;
        if self.player.origin.is_some() {
            self.player.radio_fill_count += 1;
        }
        let cur = self.current_id();
        let mut added: Vec<MirrorEntry> = Vec::new();
        for t in fill.tracks {
            if t.id.is_empty() || t.unavailable || self.player.dead.contains(&t.id) {
                continue;
            }
            if self.player.queue.iter().any(|e| e.item.id == t.id) {
                continue;
            }
            added.push(MirrorEntry {
                item: QueueItem {
                    id: t.id.clone(),
                    kind: "song".into(),
                    title: (!t.title.is_empty()).then(|| t.title.clone()),
                    artist: (!t.artist.is_empty()).then(|| t.artist.clone()),
                },
                radio: true,
                art: t
                    .artwork
                    .as_ref()
                    .map(|a| a.url.clone())
                    .filter(|u| !u.is_empty()),
                duration_ms: t.duration_ms,
                album: (!t.album.is_empty()).then(|| t.album.clone()),
                genres: t.genres.clone(),
                jam_uid: 0,
                added_by: String::new(),
                added_by_id: String::new(),
            });
        }
        let waiting = cur.is_some() && self.player.ended_handled == cur;
        if !added.is_empty() {
            self.log_dbg(format!("radio: +{} tracks", added.len()));
            if let Some(id) = &cur {
                self.player.radio_depth.remove(id);
            }
            let items: Vec<QueueItem> = added.iter().map(|e| e.item.clone()).collect();
            self.player.queue.extend(added);
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "radio append", async move {
                shell::commands::player_append(&state, items).await
            });
            self.persist_now();
            self.sync_jam_host();
            if waiting {
                self.advance_after_fill(ctx);
            }
        } else {
            if let Some(id) = &cur {
                self.player.last_radio_error = if fill.error.is_empty() {
                    "similar: none found for this song".to_string()
                } else {
                    fill.error
                };
                self.player.bump_depth(id);
            }
            if waiting && self.settings.infinite {
                if self.player.radio_stall_for != cur {
                    self.player.radio_stall_for = cur.clone();
                    let why = if self.player.last_radio_error.is_empty() {
                        "no similar songs found".to_string()
                    } else {
                        self.player.last_radio_error.clone()
                    };
                    self.set_status(format!("Infinite queue: {why} — retrying"));
                }
                let cur = self.current_id();
                self.player
                    .schedule_radio_retry(cur, self.settings.infinite);
            }
        }
    }

    // -- actions -----------------------------------------------------------

    /// Build mirror entries from tracks, dropping dead and unavailable
    /// ones (old playTrack filtered before the queue was ever set) and
    /// recording artwork for the player bar.
    pub fn track_entries(&mut self, tracks: &[Track]) -> Vec<MirrorEntry> {
        self.player.note_art(tracks);
        tracks
            .iter()
            .filter(|t| !t.unavailable && !t.id.is_empty() && !self.player.dead.contains(&t.id))
            .map(|t| {
                let local_art = self
                    .backend
                    .state
                    .downloads
                    .cover_file(&t.id)
                    .map(|p| p.display().to_string());
                // Keep the remote template in the by-track map. A downloaded
                // file is only useful on this machine; overwriting the
                // template with that path left a jam guest with nothing to fetch.
                MirrorEntry {
                    item: QueueItem {
                        id: t.id.clone(),
                        kind: "song".into(),
                        title: (!t.title.is_empty()).then(|| t.title.clone()),
                        artist: (!t.artist.is_empty()).then(|| t.artist.clone()),
                    },
                    radio: false,
                    art: local_art.or_else(|| {
                        t.artwork
                            .as_ref()
                            .map(|a| a.url.clone())
                            .filter(|u| !u.is_empty())
                    }),
                    duration_ms: t.duration_ms,
                    album: (!t.album.is_empty()).then(|| t.album.clone()),
                    genres: t.genres.clone(),
                    jam_uid: 0,
                    added_by: String::new(),
                    added_by_id: String::new(),
                }
            })
            .collect()
    }

    /// A play/jump request is going out to the engine (old
    /// `applyQueueJumpUI` + `finishJumpCommit`): the bar switches to the
    /// requested track now and the readout freezes at 0:00 / paused until
    /// the player confirms audio — no fake progress while loading, and
    /// the lyrics/motion slots follow the intent instead of the old
    /// track. `last_reported` stays untouched on purpose: the first real
    /// report for the new track must be adopted, not mistaken for a
    /// duplicate (old "do NOT pre-seed lastReportedTrackId").
    fn begin_load(&mut self, ctx: &egui::Context, i: usize) {
        let Some(entry) = self.player.queue.get(i) else {
            return;
        };
        let item = entry.item.clone();
        let dur = entry.duration_ms.unwrap_or(0);
        self.player.clock.on_load_request();
        self.player.last_playing_pos = 0;
        self.player.engine_has_source = false;
        self.player.awaiting = Some((item.id.clone(), Instant::now()));
        self.player.report = Some(PlayerReport {
            playing: false,
            track_id: Some(item.id),
            title: item.title,
            artist: item.artist,
            duration_ms: dur,
            ..PlayerReport::default()
        });
        // The bar already shows this track. Push now so Discord drops the
        // previous song during the load instead of on the next poll.
        self.maybe_push_discord(ctx);
    }

    /// Play `entries` from `start`, replacing the queue on both sides.
    /// With shuffle on, the clicked track still plays first and
    /// everything after it runs in random order — each track exactly
    /// once per pass.
    pub fn play_queue(&mut self, ctx: &egui::Context, mut entries: Vec<MirrorEntry>, start: usize) {
        if entries.is_empty() {
            self.set_status("Nothing playable in that queue.");
            return;
        }
        if self.jam_strip_files(&mut entries) {
            return;
        }
        if self.jam_guest_play(ctx, &entries, start) {
            return;
        }
        self.player.cancel_radio_retry();
        let mut start = start.min(entries.len() - 1);
        if self.settings.shuffle {
            // Snapshot the playlist order before touching it — turning
            // shuffle off restores it (`set_shuffle`).
            let ids = entries.iter().map(|e| e.item.id.clone()).collect();
            self.player.unshuffled = Some(ids);
            entries.swap(0, start);
            shuffle_tail(&mut entries, 1);
            start = 0;
        } else {
            self.player.unshuffled = None;
        }
        self.player.queue = entries;
        self.player.index = Some(start);
        self.player.ended_handled = None;
        self.player.transition_armed_for = None;
        self.player.mix_vis.reset();
        self.player.user_paused = false;
        self.player.restored = None;
        self.player.origin = QueueOrigin::from_entries(&self.player.queue);
        self.player.radio_fill_count = 0;
        self.begin_load(ctx, start);
        let items: Vec<QueueItem> = self.player.queue.iter().map(|e| e.item.clone()).collect();
        let state = self.backend.state.clone();
        let rx = self.backend.call(ctx, async move {
            shell::commands::player_play(&state, items, Some(start as u32))
                .await
                .map(|r| PlayOutcome {
                    track_id: (!r.track_id.is_empty()).then_some(r.track_id),
                    message: r.message,
                })
        });
        self.player.play.start(rx);
        self.persist_now();
        self.maybe_fill_radio(ctx);
        self.sync_jam_host();
    }

    /// Shuffle mode on/off (player-bar mode cycle). ON snapshots the
    /// upcoming order, then randomizes everything after the current
    /// track — what is playing keeps playing. OFF restores the snapshot
    /// so the queue returns to playlist order; entries the snapshot
    /// doesn't know (radio fills, play-next inserts) keep their arrival
    /// order at the tail. The backend queue is re-synced like
    /// `queue_remove` does: playback of the current song is untouched,
    /// the next skip follows the new order.
    pub fn set_shuffle(&mut self, on: bool) {
        if self.jam.is_guest() && !self.jam.applying {
            self.set_status("Only the host can change shuffle.");
            return;
        }
        if self.settings.shuffle == on {
            return;
        }
        self.settings.shuffle = on;
        if self.player.queue.is_empty() {
            self.set_status(if on { "Shuffle on" } else { "Shuffle off" });
            return;
        }
        let cur = self
            .player
            .index
            .unwrap_or(0)
            .min(self.player.queue.len() - 1);
        if on {
            let ids: Vec<String> = self.player.queue[cur + 1..]
                .iter()
                .map(|e| e.item.id.clone())
                .collect();
            self.player.unshuffled = Some(ids);
            shuffle_tail(&mut self.player.queue, cur + 1);
            self.set_status("Shuffle on — the rest of the queue is randomized");
        } else if let Some(order) = self.player.unshuffled.take() {
            let pos: HashMap<&str, usize> = order
                .iter()
                .enumerate()
                .map(|(i, id)| (id.as_str(), i))
                .collect();
            let mut rest = self.player.queue.split_off(cur + 1);
            rest.sort_by_key(|e| pos.get(e.item.id.as_str()).copied().unwrap_or(usize::MAX));
            self.player.queue.extend(rest);
            self.set_status("Shuffle off — original order restored");
        } else {
            self.set_status("Shuffle off");
        }
        let items: Vec<QueueItem> = self.player.queue.iter().map(|e| e.item.clone()).collect();
        let state = self.backend.state.clone();
        self.backend.spawn(async move {
            let _ = state.native.set_queue(items, cur);
        });
        self.persist_now();
        self.sync_jam_host();
    }

    /// Jump the queue to `i` (old scheduleQueueJump/commitQueueJump): the
    /// backend plays just this entry, then the mirror-ahead window is
    /// re-appended so OS media-key next steps inside tracks the UI knows.
    pub fn jump_to(&mut self, ctx: &egui::Context, i: usize) {
        let uid = self.player.queue.get(i).map(|e| e.jam_uid).unwrap_or(0);
        if self.jam_guest_control(shell::jam::JamAction::JumpTo { uid }) {
            return;
        }
        let Some(entry) = self.player.queue.get(i).cloned() else {
            return;
        };
        self.player.cancel_radio_retry();
        self.player.index = Some(i);
        self.player.ended_handled = None;
        self.player.transition_armed_for = None;
        self.player.mix_vis.reset();
        self.player.user_paused = false;
        self.player.restored = None;
        if self.settings.transition.fade_on_skip {
            self.backend
                .state
                .native
                .fade_out_current(shell::SKIP_FADE_MS);
        }
        self.begin_load(ctx, i);
        let ahead: Vec<QueueItem> = self
            .player
            .queue
            .iter()
            .skip(i + 1)
            .take(MIRROR_AHEAD)
            .map(|e| e.item.clone())
            .collect();
        let state = self.backend.state.clone();
        let rx = self.backend.call(ctx, async move {
            shell::commands::player_play(&state, vec![entry.item], Some(0))
                .await
                .map(|r| PlayOutcome {
                    track_id: (!r.track_id.is_empty()).then_some(r.track_id),
                    message: r.message,
                })
        });
        self.player.play.start(rx);
        if !ahead.is_empty() {
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "queue append", async move {
                shell::commands::player_append(&state, ahead).await
            });
        }
        self.persist_now();
        self.maybe_fill_radio(ctx);
        self.sync_jam_host();
    }

    /// Append entries to the queue (both sides).
    pub fn queue_append(&mut self, ctx: &egui::Context, mut entries: Vec<MirrorEntry>) {
        if entries.is_empty() || self.jam_strip_files(&mut entries) {
            return;
        }
        if self.jam.is_guest() && !self.jam.applying {
            self.jam_guest_add(ctx, entries, false);
            return;
        }
        let pre: Vec<QueueItem> = entries.iter().map(|e| e.item.clone()).collect();
        self.player.queue.extend(entries);
        let state = self.backend.state.clone();
        self.backend.fire(ctx, "queue append", async move {
            shell::commands::player_append(&state, pre).await
        });
        self.persist_now();
        self.sync_jam_host();
    }

    /// Insert right after the current track (both sides).
    pub fn queue_play_next(&mut self, ctx: &egui::Context, mut entries: Vec<MirrorEntry>) {
        if entries.is_empty() || self.jam_strip_files(&mut entries) {
            return;
        }
        if self.jam.is_guest() && !self.jam.applying {
            self.jam_guest_add(ctx, entries, true);
            return;
        }
        let pre: Vec<QueueItem> = entries.iter().map(|e| e.item.clone()).collect();
        let at = self.player.index.map(|i| i + 1).unwrap_or(0);
        let at = at.min(self.player.queue.len());
        for (offset, entry) in entries.into_iter().enumerate() {
            self.player.queue.insert(at + offset, entry);
        }
        let state = self.backend.state.clone();
        self.backend.fire(ctx, "queue play-next", async move {
            shell::commands::player_play_next(&state, pre).await
        });
        self.persist_now();
        self.sync_jam_host();
    }

    /// Remove an entry from the mirror and the backend queue. Playback of
    /// the current song is left running; the next skip follows the mirror.
    pub fn queue_remove(&mut self, i: usize) {
        if i >= self.player.queue.len() {
            return;
        }
        if self.jam.is_guest() && !self.jam.applying {
            let uid = self.player.queue[i].jam_uid;
            self.backend
                .state
                .jam
                .send_action(shell::jam::JamAction::QueueRemove { uid });
            return;
        }
        self.player.queue.remove(i);
        match self.player.index {
            Some(cur) if i < cur => self.player.index = Some(cur - 1),
            Some(cur) if i == cur => {
                self.player.index = if self.player.queue.is_empty() {
                    None
                } else {
                    Some(cur.min(self.player.queue.len() - 1))
                };
            }
            _ => {}
        }
        let items: Vec<QueueItem> = self.player.queue.iter().map(|e| e.item.clone()).collect();
        let idx = self.player.index.unwrap_or(0);
        let state = self.backend.state.clone();
        self.backend.spawn(async move {
            let _ = state.native.set_queue(items, idx);
        });
        self.persist_now();
        self.sync_jam_host();
    }

    pub fn queue_clear(&mut self, ctx: &egui::Context) {
        if self.jam_guest_control(shell::jam::JamAction::QueueClear) {
            return;
        }
        self.player.queue.clear();
        self.player.index = None;
        self.player.ended_handled = None;
        self.player.origin = None;
        self.player.unshuffled = None;
        self.player.radio_fill_count = 0;
        self.player.user_paused = false;
        self.player.restored = None;
        self.player.cancel_radio_retry();
        // Nothing is playing any more (old clearQueue: `current = null`,
        // `isPlaying = false`) — the bar goes back to "Not playing." and
        // the readout stops with it instead of counting into an empty
        // queue.
        self.player.report = None;
        self.maybe_push_discord(ctx);
        self.player.last_track_id = None;
        self.player.awaiting = None;
        self.player.last_playing_pos = 0;
        self.player.clock.on_track_change(0, 0, false);
        self.persist_now();
        let state = self.backend.state.clone();
        self.backend.fire(ctx, "clear queue", async move {
            shell::commands::player_clear(&state).await
        });
        self.sync_jam_host();
    }

    /// Snapshot the mirror + position for the session store (old
    /// persistQueue): on mutations, every ~10s while playing, and at
    /// shutdown. Restores paused on the next launch, never auto-plays.
    pub fn persist_now(&mut self) {
        // A guest's queue is the room's, not theirs. Writing it would
        // replace the personal session we restore on leave.
        if self.jam.is_guest() {
            return;
        }
        // Interpolated position while the engine holds a track —
        // fresher than the last 250ms report; the restored spot
        // otherwise (the old persistQueue wrote `estPos`).
        let position = match &self.player.report {
            Some(r) if r.track_id.is_some() => self.player.clock.est(),
            _ => self.player.restored.map(|(p, _)| p).unwrap_or(0),
        };
        let session = store::Session {
            v: 1,
            queue_index: self.player.index.map(|i| i as i64).unwrap_or(-1),
            queue: self
                .player
                .queue
                .iter()
                .take(store::SESSION_MAX)
                .map(store::SessionEntry::from)
                .collect(),
            position_ms: position,
        };
        store::save_session(&session);
        self.player.last_persist = Instant::now();
    }

    pub fn on_prev(&mut self, ctx: &egui::Context) {
        if self.jam_guest_control(shell::jam::JamAction::Prev) {
            return;
        }
        // Old transport previous: jump back a playable entry; at the
        // head, replay the current one. Loop-queue wraps to the tail.
        if let Some(pv) = self.next_playable(-1) {
            self.jump_to(ctx, pv);
            return;
        }
        if self.settings.loop_queue {
            if let Some(i) = self.last_playable() {
                self.jump_to(ctx, i);
                return;
            }
        }
        if let Some(i) = self.player.index {
            self.jump_to(ctx, i);
        }
    }

    /// The current row played out and nothing playable follows. The
    /// engine still holds that spent source, so resume would unpause
    /// silence. A mid-track pause never sets `ended_handled`, and a row
    /// that still has a successor has already advanced.
    fn finished_row_needs_restart(&self) -> bool {
        if self.next_playable(1).is_some() {
            return false;
        }
        let Some(id) = self.current_id() else {
            return false;
        };
        self.player.ended_handled.as_deref() == Some(id.as_str())
    }

    pub fn on_play_pause(&mut self, ctx: &egui::Context) {
        if self.jam_guest_control(shell::jam::JamAction::PlayPause) {
            return;
        }
        let playing = self
            .player
            .report
            .as_ref()
            .map(|r| r.playing)
            .unwrap_or(false);
        if playing {
            self.player.user_paused = true;
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "pause", async move {
                shell::commands::player_pause(&state).await
            });
            self.sync_jam_playback(Some(false), None);
        } else if self.finished_row_needs_restart() || !self.player.engine_has_source {
            // Spent tail of the queue (a one-song queue included), or a
            // bar that still shows a track after a skip cleared the
            // engine. Resume only unpauses an empty mixer, so replay the
            // current row.
            if let Some(i) = self.player.index {
                self.jump_to(ctx, i);
            } else {
                self.set_status("Nothing queued.");
            }
        } else {
            self.player.user_paused = false;
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "resume", async move {
                shell::commands::player_resume(&state).await
            });
            self.sync_jam_playback(Some(true), None);
        }
    }

    pub fn on_next(&mut self, ctx: &egui::Context) {
        if self.jam_guest_control(shell::jam::JamAction::Next) {
            return;
        }
        // Single skip path: everything goes through UI queue jumps so
        // progress and queue state can't diverge from the audible track
        // (old transport next). Dead entries are skipped, never played.
        // At the tail, loop-queue wraps; infinite mode grows the radio
        // queue. With neither on, the dead end stays put.
        if self.player.queue.is_empty() {
            self.set_status("Nothing queued.");
            return;
        }
        if let Some(nx) = self.next_playable(1) {
            self.jump_to(ctx, nx);
            return;
        }
        // Loop the queue: the tail wraps to the first playable row.
        // A one-song queue restarts it. Off stays put (a replay here
        // would feel like a phantom skip).
        if self.settings.loop_queue {
            if let Some(i) = self.first_playable() {
                self.jump_to(ctx, i);
                return;
            }
        }
        self.maybe_fill_radio(ctx);
        if let Some(nx) = self.next_playable(1) {
            self.jump_to(ctx, nx);
        }
    }

    pub fn on_seek(&mut self, ctx: &egui::Context, position_ms: u64) {
        if self.jam_guest_control(shell::jam::JamAction::Seek { position_ms }) {
            return;
        }
        // Local seek: the clock jumps now (old markSeek), reports catch
        // up behind it. The call is tracked so the clock can hold the
        // target through a long decode instead of a fixed 3s window.
        self.player.clock.mark_seek(position_ms);
        self.player.transition_armed_for = None;
        self.player.mix_vis.reset();
        let state = self.backend.state.clone();
        let rx = self.backend.call(ctx, async move {
            shell::commands::player_seek(&state, position_ms)
                .await
                .map(|_| ())
        });
        self.player.seek.start(rx);
        self.sync_jam_playback(None, Some(position_ms));
    }

    /// Slider percent → linear amplitude. A straight `percent/100` puts
    /// almost all of the perceived loudness change in the first ~15%;
    /// this is 40 dB of exponential so the whole slider is useful
    /// (50% ≈ −20 dB, 100% = unity).
    pub fn volume_gain(percent: f32) -> f32 {
        let t = (percent / 100.0).clamp(0.0, 1.0);
        if t <= 0.0001 {
            0.0
        } else {
            10f32.powf((t - 1.0) * 2.0)
        }
    }

    /// Push settings-derived backend toggles when they change (volume,
    /// notifications, Discord). Runs every tick; costs nothing idle.
    fn apply_integrations(&mut self, ctx: &egui::Context) {
        if !self.player.settings_bootstrapped {
            // Do not seed volume_applied. The engine is still absent and
            // starts at unity gain; the saved slider must be pushed on
            // this first tick or the ears stay at 100% while the UI
            // shows the restored value. NaN never compares equal, so the
            // check below always fires once.
            self.player.notifications_applied = false;
            self.player.discord_applied = false;
            self.player.eight_d_applied = false;
            self.player.settings_bootstrapped = true;
        }
        let volume = self.settings.volume.clamp(0.0, 100.0);
        if volume != self.player.volume_applied {
            self.player.volume_applied = volume;
            let state = self.backend.state.clone();
            let gain = Self::volume_gain(volume);
            self.backend.fire(ctx, "volume", async move {
                shell::commands::player_volume(&state, gain).await
            });
        }
        if self.settings.eight_d != self.player.eight_d_applied {
            self.player.eight_d_applied = self.settings.eight_d;
            let enabled = self.settings.eight_d;
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "8d audio", async move {
                shell::commands::player_set_8d(&state, enabled).await
            });
        }
        if self.settings.notifications != self.player.notifications_applied {
            self.player.notifications_applied = self.settings.notifications;
            let enabled = self.settings.notifications;
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "notifications", async move {
                shell::commands::set_player_notifications(&state, enabled)
            });
        }
        if self.settings.discord != self.player.discord_applied {
            self.player.discord_applied = self.settings.discord;
            let enabled = self.settings.discord;
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "discord", async move {
                shell::commands::set_discord_enabled(&state, enabled)
            });
        }
        let app_id = self.settings.discord_app_id.trim().to_owned();
        if app_id != self.player.discord_app_id_applied {
            self.player.discord_app_id_applied = app_id.clone();
            let state = self.backend.state.clone();
            self.backend.fire(ctx, "discord app id", async move {
                shell::commands::set_discord_app_id(&state, app_id)
            });
        }
    }

    /// Push playback snapshots to Discord (backend no-ops unless enabled
    /// with an app id). Track, title, play/pause, and cover changes send
    /// immediately. While the same song plays, Discord counts on its own;
    /// we resend only when the playhead disagrees (seek, loop) or the 15s
    /// probe is due so a dead socket can reconnect.
    fn maybe_push_discord(&mut self, ctx: &egui::Context) {
        if !self.settings.discord {
            // Drop the key so turning the toggle back on resends. The
            // worker clears the status from the enabled=false command.
            self.player.discord_key = None;
            self.player.discord_pos = None;
            self.player.discord_at = None;
            return;
        }
        let Some(r) = &self.player.report else {
            if self.player.discord_key.take().is_some() {
                self.player.discord_pos = None;
                self.player.discord_at = None;
                let state = self.backend.state.clone();
                self.backend.fire(ctx, "discord clear", async move {
                    shell::commands::clear_discord_presence(&state)
                });
            }
            return;
        };
        let playing = r.playing;
        let track_id = r.track_id.clone().unwrap_or_default();
        let (title, artist, mut album) = self.now_meta();
        if album.is_empty() {
            album = self
                .current_entry()
                .and_then(|e| e.album.clone())
                .unwrap_or_default();
        }
        let report_art = r.art_url.clone();
        // The bar clock, not the last poll. A poll lags the audio, and
        // baking that lag into Discord's timestamp made the status run slow
        // until the next rewrite jumped it.
        let position_ms = if playing {
            self.player.clock.est()
        } else {
            r.position_ms
        };
        let duration_ms = r.duration_ms;
        // Catalog template (what the bar paints) first; the engine URL
        // covers a track whose template never landed in the UI map.
        // Local files stay on the Sonora asset — Discord cannot fetch them.
        let art_url = self
            .current_art()
            .filter(|u| !crate::artwork::is_local_art(u))
            .and_then(|t| crate::artwork::art_url(&t, 512))
            .or_else(|| report_art.and_then(|u| crate::artwork::art_url(&u, 512)))
            .unwrap_or_default();
        let key = (track_id, title.clone(), playing, !art_url.is_empty());
        if self.player.discord_key.as_ref() == Some(&key) {
            if !playing {
                return;
            }
            let due = match (self.player.discord_at, self.player.discord_pos) {
                (Some(at), Some(sent)) => {
                    let elapsed = at.elapsed().as_millis() as u64;
                    !shell::discord::clock_matches(sent, elapsed, position_ms)
                        || at.elapsed() >= DISCORD_REFRESH
                }
                _ => true,
            };
            if !due {
                return;
            }
        }
        self.player.discord_key = Some(key);
        self.player.discord_pos = Some(position_ms);
        self.player.discord_at = Some(Instant::now());
        let payload = shell::discord::PresencePayload {
            title,
            artist,
            album,
            playing,
            position_ms,
            duration_ms,
            art_url,
        };
        let state = self.backend.state.clone();
        self.backend.fire(ctx, "discord presence", async move {
            shell::commands::update_discord_presence(&state, payload)
        });
    }
}

/// One radio fill (old maybeFillRadio's fetch loop): walk seeds through
/// `similar_songs`, bridging through already-queued results into fresh
/// neighborhoods (transitive expansion), then rank by origin affinity.
/// Runs on the backend runtime; the UI appends the result as autoplay
/// entries. No mainstream fallback — a regional top chart shares nothing
/// with the vibe and poisons it.
async fn radio_fetch(
    state: std::sync::Arc<shell::AppState>,
    seeds: Vec<String>,
    queued: HashSet<String>,
    dead: HashSet<String>,
    depth: u32,
    origin: Option<QueueOrigin>,
    exclude: Vec<String>,
) -> Result<RadioFill, String> {
    let fresh_target = if origin.is_some() { 8 } else { 6 };
    let max_fetches = if origin.is_some() { 12 } else { 8 };
    // Origin fills draw from many artists at once: cap each seed's intake
    // so one broad seed (e.g. a 25-track station batch) can't flood the
    // pool before the other artists' seeds are queried. 0 = uncapped.
    let per_seed_cap = if origin.is_some() { 4 } else { 0 };
    let mut have = queued;
    let mut tried: HashSet<String> = HashSet::new();
    let mut pending: VecDeque<String> = seeds.into_iter().collect();
    let mut fresh: Vec<Track> = Vec::new();
    let mut error = String::new();
    let mut fetches = 0usize;
    while let Some(seed) = pending.pop_front() {
        if fresh.len() >= fresh_target || fetches >= max_fetches {
            break;
        }
        if seed.is_empty() || !tried.insert(seed.clone()) {
            continue;
        }
        fetches += 1;
        let similar = match shell::commands::similar_songs(
            &state,
            seed.clone(),
            Some(exclude.clone()),
            Some(depth),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                error = e;
                continue;
            }
        };
        let mut added = 0usize;
        for t in similar {
            // Known-dead (tombstone or session-learned): never suggested.
            if t.id.is_empty() || t.unavailable || dead.contains(&t.id) {
                continue;
            }
            if !have.contains(&t.id) {
                if per_seed_cap > 0 && added >= per_seed_cap {
                    // Pool budget for this seed spent: keep the leftover
                    // as a bridge so its neighborhood isn't lost, but
                    // don't append it.
                    if !tried.contains(&t.id) && !pending.contains(&t.id) {
                        pending.push_back(t.id);
                    }
                    continue;
                }
                have.insert(t.id.clone());
                fresh.push(t);
                added += 1;
            } else if !tried.contains(&t.id) && !pending.contains(&t.id) {
                pending.push_back(t.id); // bridge into a new neighborhood
            }
        }
    }
    // Playlist-origin fills: rank the merged pool by affinity to the FULL
    // origin (stable — per-seed backend order survives ties), then DROP
    // anything sharing neither an artist nor a genre with the playlist.
    let tracks = match &origin {
        Some(o) => {
            let mut ranked: Vec<(u32, Track)> = fresh
                .into_iter()
                .map(|t| (o.affinity(&t.artist, &t.genres), t))
                .collect();
            ranked.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
            ranked
                .into_iter()
                .filter(|(s, _)| *s >= 1)
                .take(fresh_target)
                .map(|(_, t)| t)
                .collect()
        }
        None => fresh,
    };
    Ok(RadioFill { tracks, error })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn downloaded_cover_is_the_fallback_not_the_display_art() {
        // A catalog template is sizeable; the saved file only stands in.
        assert_eq!(
            prefer_display_art(
                Some("https://x/{w}x{h}.jpg".into()),
                Some("/music/Sonora/tracks/1/cover.jpg".into())
            )
            .unwrap(),
            "https://x/{w}x{h}.jpg"
        );
        // Offline queue art is a local path: the saved cover wins.
        assert_eq!(
            prefer_display_art(
                Some("/music/Sonora/tracks/1/offline.jpg".into()),
                Some("/music/Sonora/tracks/1/cover.jpg".into())
            )
            .unwrap(),
            "/music/Sonora/tracks/1/cover.jpg"
        );
        // Files-library art with no download entry is kept as-is.
        assert_eq!(
            prefer_display_art(Some("/music/local.jpg".into()), None).unwrap(),
            "/music/local.jpg"
        );
        assert!(prefer_display_art(None, None).is_none());
    }

    #[test]
    fn volume_slider_is_logarithmic() {
        assert_eq!(SonoraApp::volume_gain(0.0), 0.0);
        assert!((SonoraApp::volume_gain(100.0) - 1.0).abs() < 1e-4);
        let low = SonoraApp::volume_gain(15.0);
        let mid = SonoraApp::volume_gain(50.0);
        let high = SonoraApp::volume_gain(80.0);
        assert!(low < 0.05, "15% must stay quiet, got {low}");
        assert!(mid < 0.2 && mid > low);
        assert!(high > mid && high < 0.7);
        // A linear map would already be loud at 15% (0.15). The curve keeps
        // that region near silence and spends the rest of the slider.
        assert!(low < 0.15);
    }

    #[test]
    fn paused_est_is_the_anchor() {
        let mut c = PosClock::default();
        c.note(4_000, false, false, 100_000);
        assert_eq!(c.est(), 4_000);
    }

    #[test]
    fn laggy_report_never_snaps_the_clock_backward() {
        let mut c = PosClock::default();
        c.on_track_change(1_000, 100_000, true);
        // A report lagging behind the local interpolation is ignored:
        // the readout keeps advancing (monotonic while playing).
        c.note(900, true, false, 100_000);
        assert!(c.est() >= 1_000, "est {} must not regress", c.est());
        c.note(950, true, false, 100_000);
        assert!(c.est() >= 1_000);
    }

    #[test]
    fn local_file_lagging_report_pulls_clock_back() {
        let mut c = PosClock {
            tight_sync: true,
            ..PosClock::default()
        };
        c.on_track_change(5_000, 100_000, true);
        // Simulate two seconds of wall time without a report: the estimate
        // runs to ~7s while the engine still reports ~5s.
        c.anchor_at = Instant::now() - Duration::from_millis(2_000);
        assert!(c.est() >= 6_900);
        c.note(5_050, true, false, 100_000);
        assert!(
            c.est() < 6_000,
            "est {} should follow the lagging local-file report",
            c.est()
        );
    }

    #[test]
    fn large_external_seek_back_is_followed() {
        let mut c = PosClock::default();
        c.on_track_change(5_000, 100_000, true);
        c.note(5_100, true, false, 100_000);
        // Steady state: the post-adopt ramp guard has long expired.
        c.play_stamp = Instant::now() - Duration::from_secs(2);
        // External restart well past the tolerance (OS previous past
        // ~3s): without following it the display would freeze forever.
        c.note(1_000, true, false, 100_000);
        assert!(
            c.est() < 2_000,
            "est {} should follow the seek-back",
            c.est()
        );
    }

    #[test]
    fn pending_seek_keeps_the_clock_advancing() {
        let mut c = PosClock::default();
        c.on_track_change(5_000, 240_000, true);
        c.mark_seek(180_000);
        // Pretend the backend has been decrypting toward the target for a
        // while: the readout must keep moving forward from it, not freeze.
        c.anchor_at = Instant::now() - Duration::from_millis(400);
        let moving = c.est();
        assert!(
            moving >= 180_300,
            "clock should advance from target, got {moving}"
        );
        // A stale pre-seek report is ignored — but the clock keeps moving.
        c.note(9_000, true, false, 240_000);
        assert!(
            c.est() >= moving,
            "stale report must not snap the clock back ({} < {moving})",
            c.est()
        );
        // Caught up: the landing report is adopted.
        c.note(180_500, true, false, 240_000);
        assert!(c.est() >= 180_400);
    }

    #[test]
    fn small_forward_seek_does_not_adopt_the_old_position() {
        let mut c = PosClock::default();
        c.on_track_change(5_000, 100_000, true);
        c.mark_seek(6_000);
        // The pre-seek report is on the wrong side of the target: the
        // readout must not snap back to it.
        c.note(5_400, true, false, 100_000);
        assert!(c.est() >= 6_000);
        c.note(6_050, true, false, 100_000);
        assert!(c.est() >= 6_000);
    }

    #[test]
    fn pending_seek_advances_past_the_old_catchup_window() {
        let mut c = PosClock::default();
        c.on_track_change(5_000, 240_000, true);
        c.mark_seek(180_000);
        // A far streaming seek can spend well over the old 3s window
        // decoding; the readout must keep moving instead of freezing while
        // the audio catches up.
        c.seek_stamp = Instant::now() - Duration::from_secs(10);
        c.anchor_at = Instant::now() - Duration::from_secs(2);
        c.note(9_000, true, false, 240_000);
        assert!(
            c.est() >= 181_500,
            "clock should keep advancing during a long seek, got {}",
            c.est()
        );
        // The target is still tracked, so the landing report settles there.
        c.note(180_100, true, false, 240_000);
        assert!(c.est() >= 180_050);
    }

    #[test]
    fn confirmed_seek_settles_without_a_matching_report() {
        let mut c = PosClock::default();
        c.on_track_change(5_000, 240_000, true);
        c.mark_seek(180_000);
        c.confirm_seek();
        // Still ignoring the old region while the reports catch up.
        c.note(5_100, true, false, 240_000);
        assert!(c.est() >= 180_000);
        // Grace elapsed (the seek was a no-op): trust the real position.
        c.seek_confirm_at = Some(Instant::now() - SEEK_SETTLE_GRACE - Duration::from_millis(10));
        c.note(5_200, true, false, 240_000);
        assert!((c.est() as i64 - 5_200).abs() < 200);
    }

    #[test]
    fn aborted_seek_adopts_the_next_report() {
        let mut c = PosClock::default();
        c.on_track_change(90_000, 240_000, true);
        c.mark_seek(10_000);
        c.abort_seek();
        c.note(90_050, true, false, 240_000);
        assert!((c.est() as i64 - 90_050).abs() < 200);
    }

    #[test]
    fn est_caps_at_the_track_end() {
        let mut c = PosClock::default();
        c.on_track_change(0, 10_000, true);
        let mid = c.anchor_at + Duration::from_secs(4);
        assert_eq!(c.est_at(mid), 4_000.0);
        let past = c.anchor_at + Duration::from_secs(30);
        assert_eq!(c.est_at(past), 10_000.0);
    }

    #[test]
    fn dragging_adopts_the_report_verbatim() {
        let mut c = PosClock::default();
        c.on_track_change(90_000, 100_000, true);
        c.note(12_000, true, true, 100_000);
        assert!((c.est() as i64 - 12_000).abs() < 50);
    }

    // -------------------------------------------------------------------
    // Sync + session-restore scenarios — the Rust port of the old
    // `synctest.js` suite, which drove the web UI through a vm harness.
    // Same nine scenarios, now asserted against the engine that
    // actually runs: `on_report` (the 250ms poll body) + `play_queue` /
    // `jump_to` (the UI-driven jumps; the backend never auto-advances).
    // -------------------------------------------------------------------

    use crate::backend::Backend;
    use std::ops::{Deref, DerefMut};

    /// One isolated config dir for the whole test process:
    /// `XDG_CONFIG_HOME` points `shell::paths` (settings, session, dead-id
    /// store, MUT cache) at a scratch dir, so nothing these tests persist
    /// can reach the real `~/.config/sonora`. Set once, before the first
    /// `Backend` boots.
    fn isolate_config() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let dir = std::env::temp_dir().join(format!("sonora-sync-test-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            std::env::set_var("XDG_CONFIG_HOME", dir);
        });
    }

    /// Serializes the sync tests: they share one config dir and every
    /// queue mutation writes `ui-session.json`, so one test's session can
    /// never leak into the next test's boot.
    fn persistence_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A ready-to-drive app: isolated config, no media-session bridge, no
    /// radio fill (it would hit the network), and the previous test's
    /// session dropped before boot. Holds the persistence lock for as
    /// long as it lives.
    pub(crate) struct TestApp {
        pub(crate) app: SonoraApp,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Deref for TestApp {
        type Target = SonoraApp;
        fn deref(&self) -> &SonoraApp {
            &self.app
        }
    }

    impl DerefMut for TestApp {
        fn deref_mut(&mut self) -> &mut SonoraApp {
            &mut self.app
        }
    }

    pub(crate) fn test_app() -> TestApp {
        isolate_config();
        let guard = persistence_lock();
        if let Some(path) = store::session_path() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = store::search_history_path() {
            let _ = std::fs::remove_file(path);
        }
        // Settings and recents persist too; without this a test that picks
        // a storefront or flips a view leaks it into the next boot (the
        // harness queries would then look for the wrong labels).
        if let Some(path) = store::settings_path() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = store::recent_path() {
            let _ = std::fs::remove_file(path);
        }
        let mut app = SonoraApp::new(Backend::new_headless());
        app.settings.infinite = false;
        app.settings.loop_one = false;
        app.settings.loop_queue = false;
        app.settings.shuffle = false;
        // Boot arms a fill when the loaded settings already want infinite.
        // These tests turn that off and must not hit the network.
        app.player.radio_arm = false;
        app.settings.discord = false;
        app.settings.notifications = false;
        app.settings.queue_open = false;
        app.settings.jam_open = false;
        TestApp { app, _guard: guard }
    }

    fn entry(id: &str, title: &str, artist: &str, dur: u64) -> MirrorEntry {
        MirrorEntry {
            item: QueueItem {
                id: id.to_owned(),
                kind: "song".to_owned(),
                title: Some(title.to_owned()),
                artist: Some(artist.to_owned()),
            },
            radio: false,
            art: None,
            duration_ms: Some(dur),
            album: Some("Album".to_owned()),
            genres: Vec::new(),
            jam_uid: 0,
            added_by: String::new(),
            added_by_id: String::new(),
        }
    }

    fn player_report(
        id: &str,
        title: &str,
        artist: &str,
        playing: bool,
        pos: u64,
        dur: u64,
    ) -> PlayerReport {
        PlayerReport {
            playing,
            track_id: Some(id.to_owned()),
            title: Some(title.to_owned()),
            artist: Some(artist.to_owned()),
            position_ms: pos,
            duration_ms: dur,
            engine_has_source: true,
            ..PlayerReport::default()
        }
    }

    fn session(queue_index: i64, position_ms: u64, queue: Vec<MirrorEntry>) -> store::Session {
        store::Session {
            v: 1,
            queue_index,
            queue: queue.iter().map(store::SessionEntry::from).collect(),
            position_ms,
        }
    }

    /// The `player_play` IPC acked: the command is enqueued, audio comes
    /// later. `Pending` only completes when polled, so tests settle it
    /// here instead of running the frame loop (old `finishJumpCommit`).
    fn ack_load(app: &mut SonoraApp) {
        app.player.play.clear();
    }

    /// What the chrome displays for the now-playing title — production
    /// code (`now_meta`), not a test-local reimplementation.
    fn titles(app: &SonoraApp) -> Option<String> {
        let t = app.now_meta().0;
        (!t.is_empty()).then_some(t)
    }

    /// Click a song: the IPC acks, but the player is still silent. Two
    /// seconds of wall time pass with no report — progress must not move
    /// and the UI must read paused (the old 0:00 → 0:02 → snap-back bug).
    ///
    /// Starts from a PLAYING previous track on purpose: only then does a
    /// missing `begin_load` leave a running clock, which the `est == 0`
    /// assert below would catch.
    #[test]
    fn no_fake_progress_while_the_player_loads() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-load", "One", "A", 180_000),
                entry("s2-load", "Two", "B", 200_000),
            ],
            0,
        );
        ack_load(&mut app);
        app.on_report(
            player_report("s1-load", "One", "A", true, 60_000, 180_000),
            &ctx,
        );
        assert!(app.player.clock.is_playing());
        assert!(
            app.player.clock.est() > 0,
            "the previous track's clock runs"
        );

        // Click song 2 while song 1 is audibly playing.
        app.jump_to(&ctx, 1);
        assert!(app.player.play.busy(), "play command sent to the player");
        assert!(app.player.awaiting.is_some(), "load window armed");

        // Wall time passes with no player confirmation: progress must NOT move.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(app.player.clock.est(), 0, "no fake progress while loading");

        // A stale report for the OLD track lands mid-load: the load window
        // swallows it — no clock, no adoption, no advance.
        app.on_report(
            player_report("s1-load", "One", "A", true, 61_000, 180_000),
            &ctx,
        );
        assert_eq!(
            app.player.clock.est(),
            0,
            "a stale report must not start the clock"
        );
        assert_eq!(
            titles(&app).as_deref(),
            Some("Two"),
            "a stale report must not adopt the old track"
        );
        assert!(
            app.player.awaiting.is_some(),
            "the load window is still waiting for the requested track"
        );

        assert!(
            !app.player.clock.is_playing(),
            "UI shows paused (not playing) while loading"
        );
        // The bar already shows the requested track, not the old one.
        assert_eq!(titles(&app).as_deref(), Some("Two"));
        assert_eq!(
            app.player.report.as_ref().map(|r| r.playing),
            Some(false),
            "transport reads paused while loading"
        );
    }

    /// Confirmation follows the REPORTED position: the clock adopts the
    /// player's anchor only once a matching playing report lands.
    #[test]
    fn report_confirms_playback_from_the_reported_position() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("s1-cfm", "One", "A", 180_000)], 0);
        ack_load(&mut app);
        assert!(
            !app.player.clock.is_playing(),
            "still paused before the report"
        );

        app.on_report(
            player_report("s1-cfm", "One", "A", true, 120, 180_000),
            &ctx,
        );
        assert!(
            app.player.clock.is_playing(),
            "UI shows playing after the player confirms"
        );
        assert!(
            app.player.awaiting.is_none(),
            "load window closes on confirm"
        );
        let est = app.player.clock.est() as i64;
        assert!(
            (120..620).contains(&est),
            "progress follows the player clock, est={est}"
        );
        assert_eq!(
            app.player.report.as_ref().and_then(|r| r.title.as_deref()),
            Some("One")
        );
    }

    /// The engine switches to a track the UI did not request (external
    /// skip): the mirror adopts it, so the bar and the queue agree with
    /// what is audible.
    #[test]
    fn external_track_change_is_adopted() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-adj", "One", "A", 180_000),
                entry("s2-adj", "Two", "B", 200_000),
            ],
            0,
        );
        ack_load(&mut app);
        app.on_report(
            player_report("s1-adj", "One", "A", true, 120, 180_000),
            &ctx,
        );

        app.on_report(
            player_report("s2-adj", "Two", "B", true, 500, 200_000),
            &ctx,
        );
        assert_eq!(
            app.player.index,
            Some(1),
            "external skip adopted into the queue mirror"
        );
        assert_eq!(titles(&app).as_deref(), Some("Two"));
        assert!(
            app.player.clock.is_playing(),
            "still playing after the external skip"
        );
    }

    /// OS media-key skips arrive as MPRIS counter bumps and execute as UI
    /// queue jumps — never as blind backend commands, which used to strand
    /// the queue at 0:00. The bumped counter must be carried into the next
    /// report or it re-fires.
    #[test]
    fn os_media_key_skips_execute_as_queue_jumps() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-os", "One", "A", 180_000),
                entry("s2-os", "Two", "B", 200_000),
            ],
            0,
        );
        ack_load(&mut app);
        app.on_report(player_report("s1-os", "One", "A", true, 120, 180_000), &ctx);

        let mut next = player_report("s1-os", "One", "A", true, 900, 180_000);
        next.os_next = 1;
        app.on_report(next, &ctx);
        assert_eq!(app.player.index, Some(1), "OS next becomes a UI queue jump");
        assert_eq!(
            app.player.clock.est(),
            0,
            "the jumped-to track loads from 0:00"
        );
        assert!(app.player.awaiting.is_some(), "the jump is now loading");
        ack_load(&mut app);

        let mut prev = player_report("s2-os", "Two", "B", true, 300, 200_000);
        prev.os_next = 1; // counter carried: no repeat fire
        prev.os_prev = 1;
        app.on_report(prev, &ctx);
        assert_eq!(app.player.index, Some(0), "OS previous jumps back");
        ack_load(&mut app);

        // Counters unchanged: nothing re-fires.
        let mut steady = player_report("s1-os", "One", "A", true, 300, 180_000);
        steady.os_next = 1;
        steady.os_prev = 1;
        app.on_report(steady, &ctx);
        assert_eq!(
            app.player.index,
            Some(0),
            "a steady report must not re-trigger the skip"
        );
        assert!(app.player.awaiting.is_none(), "no new jump was sent");
    }

    /// External stop: an empty, not-playing report freezes the UI paused
    /// with its metadata kept (old `syncFromPlayerReport` no-track
    /// branch) instead of blanking the bar to "Not playing.".
    #[test]
    fn external_stop_freezes_the_ui_with_its_metadata() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("s1-stp", "One", "A", 180_000)], 0);
        ack_load(&mut app);
        app.on_report(
            player_report("s1-stp", "One", "A", true, 60_000, 180_000),
            &ctx,
        );
        assert!(app.player.clock.is_playing());

        app.on_report(PlayerReport::default(), &ctx);
        assert!(
            !app.player.clock.is_playing(),
            "external stop pauses the UI"
        );
        assert_eq!(
            titles(&app).as_deref(),
            Some("One"),
            "metadata kept on an external stop"
        );
        // The kept metadata must come from the engine's own report, not
        // from the mirror falling back in — the report is what drives
        // Discord/MPRIS too.
        assert_eq!(
            app.player
                .report
                .as_ref()
                .and_then(|r| r.track_id.as_deref()),
            Some("s1-stp"),
            "the report keeps the track id across an external stop"
        );
        assert_eq!(
            app.player.report.as_ref().map(|r| r.playing),
            Some(false),
            "transport reads paused after an external stop"
        );
        assert_eq!(
            app.player.clock.est(),
            0,
            "the cleared engine reports no position"
        );
    }

    /// Track end: was playing → stopped at the end of the track advances
    /// exactly once; a mid-track stop (a pause, or the stop landing before
    /// the position reset) does not advance at all.
    #[test]
    fn track_end_advances_once_and_never_mid_track() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-end", "One", "A", 180_000),
                entry("s2-end", "Two", "B", 200_000),
            ],
            0,
        );
        ack_load(&mut app);
        app.on_report(
            player_report("s1-end", "One", "A", true, 120, 180_000),
            &ctx,
        );
        app.on_report(
            player_report("s1-end", "One", "A", true, 60_000, 180_000),
            &ctx,
        );

        // Stop mid-track: paused, still on One.
        app.on_report(
            player_report("s1-end", "One", "A", false, 60_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(0), "no premature advance on stop");
        assert_eq!(titles(&app).as_deref(), Some("One"));
        assert!(!app.player.clock.is_playing(), "stopped UI shows paused");

        // The engine restarts and plays on, then runs to the end.
        app.on_report(
            player_report("s1-end", "One", "A", true, 179_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(0));
        app.on_report(
            player_report("s1-end", "One", "A", false, 180_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(1), "end of track advances to Two");
        ack_load(&mut app);

        // A repeat of the same stop must not advance again.
        app.player.awaiting = None;
        app.on_report(
            player_report("s1-end", "One", "A", false, 180_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(1), "the end fires once per track");
    }

    /// Loop one replays the same row when the file runs out short of the
    /// catalog duration and the mixer drops the source.
    #[test]
    fn loop_one_replays_when_the_file_ends_early() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.settings.loop_one = true;
        app.play_queue(&ctx, vec![entry("s1-loop", "One", "A", 201_000)], 0);
        ack_load(&mut app);
        app.on_report(
            player_report("s1-loop", "One", "A", true, 190_000, 201_000),
            &ctx,
        );
        let mut end = player_report("s1-loop", "One", "A", false, 198_000, 201_000);
        end.engine_has_source = false;
        app.on_report(end, &ctx);
        assert_eq!(app.player.index, Some(0), "loop stays on the same track");
        assert!(app.player.awaiting.is_some(), "loop starts the track again");
    }

    /// Loop queue plays through, then the last track starts the first
    /// playable row. A dead head is skipped. The middle of the queue
    /// still advances.
    #[test]
    fn loop_queue_wraps_to_the_first_playable_track() {
        let ctx = egui::Context::default();
        // Each `test_app` holds the persistence lock for its whole life.
        // Drop one before the next or the second lock deadlocks this thread.
        {
            let mut app = test_app();
            app.settings.loop_queue = true;
            app.play_queue(
                &ctx,
                vec![
                    entry("s1-lq", "One", "A", 180_000),
                    entry("s2-lq", "Two", "B", 200_000),
                ],
                0,
            );
            ack_load(&mut app);
            app.on_report(
                player_report("s1-lq", "One", "A", true, 1_000, 180_000),
                &ctx,
            );
            app.on_report(
                player_report("s1-lq", "One", "A", false, 180_000, 180_000),
                &ctx,
            );
            assert_eq!(
                app.player.index,
                Some(1),
                "a track with a successor still advances"
            );
        }
        {
            let mut app = test_app();
            app.settings.loop_queue = true;
            app.play_queue(
                &ctx,
                vec![
                    entry("s1-lq2", "One", "A", 180_000),
                    entry("s2-lq2", "Two", "B", 200_000),
                    entry("s3-lq2", "Three", "C", 190_000),
                ],
                2,
            );
            ack_load(&mut app);
            app.player.mark_dead("s1-lq2", "unplayable");
            app.on_report(
                player_report("s3-lq2", "Three", "C", true, 1_000, 190_000),
                &ctx,
            );
            app.on_report(
                player_report("s3-lq2", "Three", "C", false, 190_000, 190_000),
                &ctx,
            );
            assert_eq!(app.player.index, Some(1), "wrap skips a dead head");
            assert!(app.player.awaiting.is_some(), "the next pass starts");
            assert_eq!(app.status, "Looping the queue");
        }
        {
            let mut app = test_app();
            app.settings.loop_queue = true;
            app.play_queue(&ctx, vec![entry("s1-soloq", "One", "A", 180_000)], 0);
            ack_load(&mut app);
            app.on_report(
                player_report("s1-soloq", "One", "A", true, 1_000, 180_000),
                &ctx,
            );
            app.on_report(
                player_report("s1-soloq", "One", "A", false, 180_000, 180_000),
                &ctx,
            );
            assert_eq!(app.player.index, Some(0), "a one-song queue stays put");
            assert!(app.player.awaiting.is_some(), "a one-song queue restarts");
        }
    }

    #[test]
    fn next_and_previous_wrap_when_loop_queue_is_on() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.settings.loop_queue = true;
        app.play_queue(
            &ctx,
            vec![
                entry("s1-lqn", "One", "A", 180_000),
                entry("s2-lqn", "Two", "B", 200_000),
            ],
            1,
        );
        ack_load(&mut app);
        app.on_next(&ctx);
        assert_eq!(app.player.index, Some(0), "next on the last track wraps");
        ack_load(&mut app);
        app.on_prev(&ctx);
        assert_eq!(
            app.player.index,
            Some(1),
            "previous on the first track wraps"
        );
    }

    /// A user pause owns the stop: no auto-advance, even with the playhead
    /// at the end (the backend never decides this on its own).
    #[test]
    fn user_pause_blocks_the_end_advance() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-upa", "One", "A", 180_000),
                entry("s2-upa", "Two", "B", 200_000),
            ],
            0,
        );
        ack_load(&mut app);
        app.on_report(
            player_report("s1-upa", "One", "A", true, 179_500, 180_000),
            &ctx,
        );

        app.on_play_pause(&ctx);
        assert!(
            app.player.user_paused,
            "pause marks the stop as a user action"
        );

        app.on_report(
            player_report("s1-upa", "One", "A", false, 180_000, 180_000),
            &ctx,
        );
        assert_eq!(
            app.player.index,
            Some(0),
            "a user pause at the end must not advance"
        );
    }

    /// Play after a clearing stop must replay the row. The bar still shows
    /// the track, but the engine has no source, so resume would unpause
    /// silence.
    #[test]
    fn play_replays_when_the_engine_has_no_source() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("s1-rep", "One", "A", 180_000)], 0);
        ack_load(&mut app);
        app.on_report(
            player_report("s1-rep", "One", "A", true, 1_000, 180_000),
            &ctx,
        );
        app.player.engine_has_source = false;
        if let Some(rep) = app.player.report.as_mut() {
            rep.playing = false;
        }
        app.on_play_pause(&ctx);
        assert!(
            app.player.awaiting.is_some(),
            "play restarts the current row"
        );
        assert!(!app.player.user_paused);
    }

    /// A one-song queue that plays out stays on that row, and the engine
    /// still holds the spent source. Play must start it again.
    #[test]
    fn play_restarts_a_finished_single_track() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("s1-solo", "One", "A", 180_000)], 0);
        ack_load(&mut app);
        app.on_report(
            player_report("s1-solo", "One", "A", true, 179_000, 180_000),
            &ctx,
        );
        app.on_report(
            player_report("s1-solo", "One", "A", false, 180_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(0), "nowhere to advance");
        assert!(app.player.awaiting.is_none());
        assert_eq!(app.status, "Queue finished");
        assert!(
            app.player.engine_has_source,
            "the spent source is still held"
        );
        app.on_play_pause(&ctx);
        assert_eq!(app.player.index, Some(0));
        assert!(
            app.player.awaiting.is_some(),
            "play restarts the finished song"
        );
        assert!(app.player.ended_handled.is_none());
    }

    /// Pausing the only song mid-way resumes in place. Play must not
    /// jump back to the start.
    #[test]
    fn play_resumes_a_paused_single_track() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("s1-pause", "One", "A", 180_000)], 0);
        ack_load(&mut app);
        app.on_report(
            player_report("s1-pause", "One", "A", true, 60_000, 180_000),
            &ctx,
        );
        app.on_play_pause(&ctx);
        app.on_report(
            player_report("s1-pause", "One", "A", false, 60_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(0));
        assert!(app.player.ended_handled.is_none());
        app.on_play_pause(&ctx);
        assert!(
            app.player.awaiting.is_none(),
            "a mid-track pause resumes in place"
        );
        assert!(!app.player.user_paused);
    }

    /// The last song of a longer queue is the same dead end: play starts
    /// that song again instead of resuming the spent source.
    #[test]
    fn play_restarts_the_last_song_after_the_queue_finishes() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-last", "One", "A", 180_000),
                entry("s2-last", "Two", "B", 200_000),
            ],
            1,
        );
        ack_load(&mut app);
        app.on_report(
            player_report("s2-last", "Two", "B", true, 199_000, 200_000),
            &ctx,
        );
        app.on_report(
            player_report("s2-last", "Two", "B", false, 200_000, 200_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(1));
        app.on_play_pause(&ctx);
        assert_eq!(app.player.index, Some(1));
        assert!(app.player.awaiting.is_some(), "play restarts the last song");
    }

    /// Dead-end collapse: some ends are reported as stopped at ~0 instead
    /// of ~= duration, with the stop and the position reset landing on
    /// separate polls — the high-water mark, not a single transition,
    /// identifies it.
    #[test]
    fn dead_end_collapse_advances_when_the_engine_resets_to_zero() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-col", "One", "A", 180_000),
                entry("s2-col", "Two", "B", 200_000),
            ],
            0,
        );
        ack_load(&mut app);
        app.on_report(
            player_report("s1-col", "One", "A", true, 120, 180_000),
            &ctx,
        );
        app.on_report(
            player_report("s1-col", "One", "A", true, 60_000, 180_000),
            &ctx,
        );

        // Poll 1: stopped, still at the old position → no advance.
        app.on_report(
            player_report("s1-col", "One", "A", false, 60_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(0), "the stop alone does not advance");

        // Poll 2: the position collapses to ~0 → that is the dead end.
        app.on_report(player_report("s1-col", "One", "A", false, 0, 180_000), &ctx);
        assert_eq!(app.player.index, Some(1), "dead-end skip advances to Two");
        assert_eq!(titles(&app).as_deref(), Some("Two"));
    }

    /// OS Next at a player dead end (nothing playable ahead): the queue
    /// stays put — no phantom jump, no stranding at 0:00.
    #[test]
    fn os_next_at_the_dead_end_stays_put() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("s2-dead", "Two", "B", 200_000)], 0);
        ack_load(&mut app);
        app.on_report(
            player_report("s2-dead", "Two", "B", true, 300, 200_000),
            &ctx,
        );

        let mut next = player_report("s2-dead", "Two", "B", true, 60_000, 200_000);
        next.os_next = 2;
        app.on_report(next, &ctx);
        assert_eq!(app.player.index, Some(0), "dead end stays put");
        assert!(app.player.awaiting.is_none(), "no phantom jump was sent");
        assert_eq!(titles(&app).as_deref(), Some("Two"));
        assert!(
            app.player.clock.is_playing(),
            "still playing after the dead-end skip"
        );
    }

    /// OS previous past ~3s restarts the track: the display follows back
    /// to ~0 instead of freezing at the old position.
    #[test]
    fn external_restart_is_followed() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("s1-rst", "One", "A", 180_000)], 0);
        ack_load(&mut app);
        app.on_report(
            player_report("s1-rst", "One", "A", true, 120, 180_000),
            &ctx,
        );
        app.on_report(
            player_report("s1-rst", "One", "A", true, 60_000, 180_000),
            &ctx,
        );
        assert!(app.player.clock.est() >= 60_000);

        // Leave the post-confirm ramp window (old 1.5s guard).
        app.player.clock.play_stamp = Instant::now() - Duration::from_secs(2);
        app.on_report(
            player_report("s1-rst", "One", "A", true, 1_000, 180_000),
            &ctx,
        );
        assert!(
            app.player.clock.est() < 3_000,
            "external restart must be followed, est={}",
            app.player.clock.est()
        );
    }

    /// Reload with live audio but no stored session: adopt the track.
    #[test]
    fn reload_adopts_live_audio_without_a_session() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        assert!(app.player.queue.is_empty(), "fresh boot, no restored queue");

        app.on_report(
            player_report("s1-live", "One", "A", true, 5_000, 180_000),
            &ctx,
        );
        assert_eq!(
            titles(&app).as_deref(),
            Some("One"),
            "reload adopts live audio"
        );
        assert!(
            app.player.clock.is_playing(),
            "reload shows the playing state"
        );
        assert!(
            app.player.index.is_none(),
            "nothing to adopt into — the report is authoritative"
        );
    }

    /// Reload with a stored session and a silent player: the song data and
    /// the listening position stay visible and paused, and the idle
    /// engine's all-empty report must not zero them.
    #[test]
    fn silent_reload_keeps_the_restored_song_and_position() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.restore_session(session(
            1,
            42_000,
            vec![
                entry("s1-rst", "One", "A", 180_000),
                entry("s2-rst", "Two", "B", 200_000),
                entry("s3-rst", "Three", "C", 210_000),
            ],
        ));

        assert_eq!(app.player.index, Some(1), "restored index");
        assert_eq!(
            titles(&app).as_deref(),
            Some("Two"),
            "silent reload keeps song data"
        );
        assert_eq!(
            app.player.clock.est(),
            42_000,
            "resumes near the persisted position"
        );
        assert!(!app.player.clock.is_playing(), "silent reload shows paused");

        // The engine has never played in this process: its idle report is
        // all zeros and must not wipe the restored spot.
        app.on_report(PlayerReport::default(), &ctx);
        assert_eq!(
            app.player.clock.est(),
            42_000,
            "an idle report must not zero the restored position"
        );
        assert_eq!(titles(&app).as_deref(), Some("Two"));
        assert!(
            !app.player.clock.is_playing(),
            "restored session never auto-plays"
        );
    }

    /// A restored queue behaves like any other: audio confirms it, and a
    /// later dead-end skip advances within it.
    #[test]
    fn restored_queue_advances_on_the_dead_end() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.restore_session(session(
            1,
            42_000,
            vec![
                entry("s1-rqa", "One", "A", 180_000),
                entry("s2-rqa", "Two", "B", 200_000),
                entry("s3-rqa", "Three", "C", 210_000),
            ],
        ));

        // The engine is playing the restored track again.
        app.on_report(
            player_report("s2-rqa", "Two", "B", true, 42_000, 200_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(1), "restored queue adopted");
        assert!(app.player.clock.is_playing(), "session cue playing");

        app.on_report(
            player_report("s2-rqa", "Two", "B", true, 200_000, 200_000),
            &ctx,
        );
        assert_eq!(
            app.player.index,
            Some(1),
            "playing at the end does not advance yet"
        );

        app.on_report(
            player_report("s2-rqa", "Two", "B", false, 200_000, 200_000),
            &ctx,
        );
        assert_eq!(
            app.player.index,
            Some(2),
            "restored queue advances on the dead end"
        );
        ack_load(&mut app);
        assert_eq!(titles(&app).as_deref(), Some("Three"));
    }

    // -- shuffle mode ------------------------------------------------------

    fn ids(app: &SonoraApp) -> Vec<String> {
        app.player.queue.iter().map(|e| e.item.id.clone()).collect()
    }

    fn id_range(from: usize, to: usize, prefix: &str) -> Vec<String> {
        let mut v: Vec<String> = (from..to).map(|i| format!("{prefix}{i}")).collect();
        v.sort();
        v
    }

    #[test]
    fn shuffle_plays_the_clicked_track_first_and_every_track_once() {
        fastrand::seed(11);
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.settings.shuffle = true;
        let entries: Vec<MirrorEntry> = (0..8)
            .map(|i| entry(&format!("sq{i}"), &format!("T{i}"), "A", 180_000))
            .collect();

        app.play_queue(&ctx, entries, 3);

        assert_eq!(app.player.index, Some(0), "shuffled queue starts at 0");
        assert_eq!(app.player.queue[0].item.id, "sq3", "clicked track first");
        let mut got = ids(&app);
        got.sort();
        assert_eq!(
            got,
            id_range(0, 8, "sq"),
            "permutation of the playlist: every track exactly once"
        );
    }

    #[test]
    fn shuffle_toggle_randomizes_the_queue_and_restores_the_order() {
        fastrand::seed(3);
        let mut app = test_app();
        let ctx = egui::Context::default();
        let entries: Vec<MirrorEntry> = (0..6)
            .map(|i| entry(&format!("tg{i}"), &format!("T{i}"), "A", 180_000))
            .collect();
        app.play_queue(&ctx, entries, 0);
        let original = ids(&app);

        app.set_shuffle(true);
        assert!(app.settings.shuffle);
        assert_eq!(
            app.player.queue[0].item.id, "tg0",
            "current track untouched"
        );
        let mut rest = ids(&app);
        rest.remove(0);
        rest.sort();
        assert_eq!(
            rest,
            id_range(1, 6, "tg"),
            "upcoming is a permutation of the rest"
        );

        app.set_shuffle(false);
        assert!(!app.settings.shuffle);
        assert_eq!(ids(&app), original, "original playlist order restored");
        assert_eq!(app.player.unshuffled, None, "snapshot consumed");
    }

    #[test]
    fn shuffle_toggle_off_restores_even_with_late_appends() {
        fastrand::seed(9);
        let mut app = test_app();
        let ctx = egui::Context::default();
        let entries: Vec<MirrorEntry> = (0..5)
            .map(|i| entry(&format!("la{i}"), &format!("T{i}"), "A", 180_000))
            .collect();
        app.play_queue(&ctx, entries, 0);
        app.set_shuffle(true);
        // A play-next insert lands after the snapshot was taken.
        app.queue_play_next(&ctx, vec![entry("la-extra", "Extra", "X", 100_000)]);

        app.set_shuffle(false);

        let got = ids(&app);
        assert_eq!(got[0], "la0", "current track stays at the head");
        let playlist: Vec<String> = got[1..]
            .iter()
            .filter(|id| *id != "la-extra")
            .cloned()
            .collect();
        assert_eq!(playlist, id_range(1, 5, "la"), "playlist order restored");
        assert_eq!(
            got.last().unwrap(),
            "la-extra",
            "unknown entry sinks to the tail"
        );
    }

    #[test]
    fn infinite_already_on_still_fills_the_queue() {
        let mut app = test_app();
        app.settings.infinite = true;
        app.restore_session(session(
            0,
            10_000,
            vec![entry("s1", "Song", "Artist", 180_000)],
        ));
        // Boot, and landing on the mode again, both only arm a fill.
        // The tick is what actually requests similar songs.
        app.player.arm_radio();
        let ctx = egui::Context::default();
        app.tick_player(&ctx);
        assert!(
            app.player.radio_fetching,
            "infinite selected at boot must request similar songs"
        );
        assert!(!app.player.radio_arm);

        app.player.radio_fetching = false;
        app.player.radio.clear();
        app.settings.infinite = false;
        app.settings.loop_queue = true;
        app.cycle_mode();
        assert!(app.settings.infinite);
        assert!(!app.settings.loop_queue);
        assert!(app.player.radio_arm, "cycling back to infinite arms a fill");
        app.tick_player(&ctx);
        assert!(app.player.radio_fetching);
    }

    #[test]
    fn mode_cycle_walks_off_loop_queue_infinite_shuffle() {
        let mut app = test_app();
        assert!(
            !app.settings.loop_one
                && !app.settings.loop_queue
                && !app.settings.infinite
                && !app.settings.shuffle
        );
        app.cycle_mode();
        assert!(app.settings.loop_one && !app.settings.loop_queue && !app.settings.infinite);
        app.cycle_mode();
        assert!(app.settings.loop_queue && !app.settings.loop_one && !app.settings.infinite);
        assert_eq!(app.status, "Looping the queue");
        app.cycle_mode();
        assert!(app.settings.infinite && !app.settings.loop_queue && !app.settings.shuffle);
        app.cycle_mode();
        assert!(app.settings.shuffle && !app.settings.infinite && !app.settings.loop_queue);
        app.cycle_mode();
        assert!(
            !app.settings.loop_one
                && !app.settings.loop_queue
                && !app.settings.infinite
                && !app.settings.shuffle
        );
    }

    #[test]
    fn shuffle_toggle_on_an_empty_queue_is_safe() {
        let mut app = test_app();
        app.set_shuffle(true);
        assert!(app.settings.shuffle);
        app.set_shuffle(false);
        assert!(!app.settings.shuffle);
    }

    #[test]
    fn mute_toggles_and_restores_volume() {
        let mut app = test_app();
        app.settings.volume = 65.0;
        app.toggle_mute();
        assert_eq!(app.settings.volume, 0.0);
        assert_eq!(app.player.mute_restore, Some(65.0));
        app.toggle_mute();
        assert_eq!(app.settings.volume, 65.0);
        assert_eq!(app.player.mute_restore, None);
    }

    #[test]
    fn relative_seek_stops_at_track_bounds() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.player.restored = Some((5_000, 10_000));
        app.player.clock.seed(5_000, 10_000);
        app.seek_relative(&ctx, -9_000);
        assert_eq!(app.player.clock.est(), 0);
        app.player.restored = Some((5_000, 10_000));
        app.player.clock.seed(5_000, 10_000);
        app.seek_relative(&ctx, 9_000);
        assert_eq!(app.player.clock.est(), 10_000);
    }

    #[test]
    fn keyboard_navigation_and_help_shortcuts() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        let key = |key, modifiers| egui::RawInput {
            focused: true,
            events: vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                },
            ],
            ..Default::default()
        };
        let mut out = ctx.run_ui(key(egui::Key::Num6, egui::Modifiers::COMMAND), |ui| {
            app.handle_keys(ui.ctx())
        });
        out.textures_delta.clear();
        assert_eq!(app.view, crate::app::View::Settings);

        // A remapped shortcut takes over; the old key stops working.
        app.view = crate::app::View::Browse;
        app.settings.keys.insert(
            crate::app::Action::ViewSettings,
            crate::app::Binding {
                keys: vec!["9".to_string()],
                command: true,
                shift: false,
                alt: false,
            },
        );
        let mut out = ctx.run_ui(key(egui::Key::Num6, egui::Modifiers::COMMAND), |ui| {
            app.handle_keys(ui.ctx())
        });
        out.textures_delta.clear();
        assert_eq!(app.view, crate::app::View::Browse);
        let mut out = ctx.run_ui(key(egui::Key::Num9, egui::Modifiers::COMMAND), |ui| {
            app.handle_keys(ui.ctx())
        });
        out.textures_delta.clear();
        assert_eq!(app.view, crate::app::View::Settings);

        let mut out = ctx.run_ui(key(egui::Key::Questionmark, egui::Modifiers::SHIFT), |ui| {
            app.handle_keys(ui.ctx())
        });
        out.textures_delta.clear();
        assert!(matches!(
            app.catalog.dialog,
            Some(crate::app::Dialog::Shortcuts)
        ));
    }

    #[test]
    fn key_capture_rebinds_and_reports_conflicts() {
        let mut app = test_app();
        app.view = crate::app::View::Settings;
        let ctx = egui::Context::default();
        let key = |key, modifiers| egui::RawInput {
            focused: true,
            events: vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                },
            ],
            ..Default::default()
        };

        app.key_capture = Some(crate::app::Action::PlayPause);
        let mut out = ctx.run_ui(key(egui::Key::P, egui::Modifiers::NONE), |ui| {
            app.handle_keys(ui.ctx())
        });
        out.textures_delta.clear();
        assert_eq!(
            app.settings.binding(crate::app::Action::PlayPause).keys,
            vec!["P".to_string()]
        );
        assert_eq!(app.key_capture, None);

        // M belongs to Mute: the capture stays open and says why.
        app.key_capture = Some(crate::app::Action::PlayPause);
        let mut out = ctx.run_ui(key(egui::Key::M, egui::Modifiers::NONE), |ui| {
            app.handle_keys(ui.ctx())
        });
        out.textures_delta.clear();
        assert_eq!(app.key_capture, Some(crate::app::Action::PlayPause));
        assert!(app.key_notice.as_deref().unwrap().contains("Mute"));
    }

    #[test]
    fn opening_playlists_marks_them_for_refresh() {
        let mut app = test_app();
        app.view = crate::app::View::Browse;
        app.note_playlist_visibility();
        assert!(!app.catalog.playlists_refresh);

        app.view = crate::app::View::Playlists;
        app.note_playlist_visibility();
        assert!(app.catalog.playlists_refresh);
        // Staying on the screen does not ask again; the view polls on a timer.
        app.catalog.playlists_refresh = false;
        app.note_playlist_visibility();
        assert!(!app.catalog.playlists_refresh);

        app.catalog.playlists_refresh = false;
        app.view = crate::app::View::Browse;
        app.note_playlist_visibility();
        app.view = crate::app::View::Playlists;
        app.note_playlist_visibility();
        assert!(
            app.catalog.playlists_refresh,
            "coming back to the list refetches, so another device is visible"
        );

        app.catalog.playlists_refresh = false;
        app.catalog.playlist_id = "p.shared".into();
        app.view = crate::app::View::Playlist("p.shared".into());
        app.note_playlist_visibility();
        assert!(
            app.catalog.playlist_refresh,
            "opening a library playlist refetches its tracks"
        );
        app.catalog.playlist_refresh = false;
        app.note_playlist_visibility();
        assert!(!app.catalog.playlist_refresh);

        app.catalog.playlist_id = "pl.catalog".into();
        app.view = crate::app::View::Playlist("pl.catalog".into());
        app.note_playlist_visibility();
        assert!(
            !app.catalog.playlist_refresh,
            "catalog playlists are not rewritten by other devices"
        );
    }

    #[test]
    fn playlist_edit_marks_caches_without_blanking_them() {
        use apple_music_core::models::{Playlist, PlaylistDetail};

        let mut app = test_app();
        app.view = crate::app::View::Playlists;
        app.catalog.playlists_open = true;
        app.catalog.playlist_open = true;
        app.catalog.playlist_id = "p.1".into();
        app.catalog.playlists.value = Some(vec![Playlist {
            name: "Kept".into(),
            ..Playlist::default()
        }]);
        app.catalog.playlist.value = Some(PlaylistDetail {
            playlist: Playlist {
                id: "p.1".into(),
                name: "Kept".into(),
                ..Playlist::default()
            },
            tracks: Vec::new(),
            offline: false,
        });
        app.note_playlist_visibility();
        assert!(!app.catalog.playlists_refresh);

        let ctx = egui::Context::default();
        app.backend
            .fire_playlist_edit(&ctx, "create playlist", async { Ok("created".into()) });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            app.note_playlist_visibility();
            if app.catalog.playlists_refresh {
                break;
            }
            if Instant::now() > deadline {
                panic!("playlist edit did not mark the cache stale");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.catalog.playlist_refresh);
        assert_eq!(
            app.catalog.playlists.value.as_ref().unwrap()[0].name,
            "Kept"
        );
        assert!(app.catalog.playlist.value.is_some());
    }

    #[test]
    fn guest_track_end_does_not_advance_or_fill_radio() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(
            &ctx,
            vec![
                entry("s1-jam", "One", "A", 180_000),
                entry("s2-jam", "Two", "B", 180_000),
            ],
            0,
        );
        ack_load(&mut app);
        app.on_report(
            player_report("s1-jam", "One", "A", true, 1_000, 180_000),
            &ctx,
        );
        app.jam.role = Some(shell::jam::JamRole::Guest);
        app.settings.infinite = true;
        app.on_report(
            player_report("s1-jam", "One", "A", false, 180_000, 180_000),
            &ctx,
        );
        assert_eq!(app.player.index, Some(0), "a guest does not skip ahead");
        assert!(!app.player.radio_fetching, "a guest does not fill radio");
        app.maybe_fill_radio(&ctx);
        assert!(!app.player.radio_fetching);
    }

    #[test]
    fn leaving_a_jam_restores_the_personal_queue() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        app.play_queue(&ctx, vec![entry("mine", "Mine", "Me", 120_000)], 0);
        ack_load(&mut app);
        app.jam.saved = Some(crate::jam::SavedQueue {
            queue: app.player.queue.clone(),
            index: app.player.index,
            position_ms: 4_000,
        });
        app.jam.took_over = true;
        app.jam.role = Some(shell::jam::JamRole::Guest);
        app.player.queue = vec![entry("room", "Room", "Them", 90_000)];
        app.player.index = Some(0);
        app.finish_jam(&ctx, "Left the jam.".into());
        assert!(app.jam.role.is_none());
        assert!(!app.jam.took_over);
        assert_eq!(app.player.queue.len(), 1);
        assert_eq!(app.player.queue[0].item.id, "mine");
        assert_eq!(app.player.index, Some(0));
    }

    #[test]
    fn search_history_records_played_search_results() {
        let mut app = test_app();
        app.search_input = "  blond  ".into();
        app.run_search();
        assert_eq!(app.search_term, "blond");
        assert!(
            app.search_history.is_empty(),
            "a search by itself is not history"
        );

        let track = Track {
            id: "s1".into(),
            title: "Nights".into(),
            artist: "Frank Ocean".into(),
            album: "Blonde".into(),
            duration_ms: Some(180_000),
            artwork: Some(apple_music_core::models::Artwork {
                url: "https://example.invalid/{w}x{h}bb.jpg".into(),
                width: None,
                height: None,
            }),
            genres: vec!["R&B".into()],
            ..Track::default()
        };
        app.view = crate::app::View::Browse;
        app.remember_search_play(&track);
        assert!(
            app.search_history.is_empty(),
            "a play outside search is not a search result"
        );
        app.view = crate::app::View::Search;
        app.remember_search_play(&track);
        assert_eq!(app.search_history.len(), 1);
        assert!(matches!(
            &app.search_history[0],
            crate::store::SearchHistoryItem::Played { id, .. } if id == "s1"
        ));

        let ctx = egui::Context::default();
        let item = app.search_history[0].clone();
        app.apply_search_history(&ctx, crate::app::SearchHistAct::Play(item));
        assert_eq!(app.player.queue.len(), 1);
        let row = &app.player.queue[0];
        assert_eq!(row.item.id, "s1");
        assert_eq!(row.item.title.as_deref(), Some("Nights"));
        assert_eq!(row.item.artist.as_deref(), Some("Frank Ocean"));
        assert_eq!(row.album.as_deref(), Some("Blonde"));
        assert_eq!(row.duration_ms, Some(180_000));
        assert_eq!(
            row.art.as_deref(),
            Some("https://example.invalid/{w}x{h}bb.jpg")
        );
        assert_eq!(row.genres, ["R&B"]);
        assert_eq!(app.player.index, Some(0));

        let key = crate::store::search_history_key(&app.search_history[0]);
        app.apply_search_history(&ctx, crate::app::SearchHistAct::Remove(key));
        assert!(app.search_history.is_empty());
        app.apply_search_history(&ctx, crate::app::SearchHistAct::Clear);
        assert!(app.search_history.is_empty());
        let empty = Track::default();
        app.view = crate::app::View::Search;
        app.remember_search_play(&empty);
        assert!(
            app.search_history.is_empty(),
            "a song with no id is ignored"
        );
    }

    #[test]
    fn transition_trigger_respects_mode_window_album_and_arm_guard() {
        let mut app = test_app();
        let mut e1 = entry("t1", "One", "Artist", 180_000);
        e1.album = Some("Album A".into());
        let mut e2 = entry("t2", "Two", "Artist", 180_000);
        e2.album = Some("Album B".into());
        let mut e3 = entry("t3", "Three", "Artist", 180_000);
        e3.album = Some("Album B".into());
        app.player.queue = vec![e1, e2, e3];
        app.player.index = Some(0);

        let report_mid = PlayerReport {
            playing: true,
            track_id: Some("t1".into()),
            position_ms: 100_000,
            duration_ms: 180_000,
            engine_has_source: true,
            ..PlayerReport::default()
        };
        let report_near = PlayerReport {
            playing: true,
            track_id: Some("t1".into()),
            position_ms: 176_500,
            duration_ms: 180_000,
            engine_has_source: true,
            ..PlayerReport::default()
        };

        // Default mode is Off -> never triggers.
        assert_eq!(app.settings.transition.mode, shell::TransitionMode::Off);
        assert_eq!(app.should_trigger_transition(&report_near), None);

        // Enable 4s Crossfade: mid-track does not trigger, last 3.5s triggers with same_album=false.
        app.settings.transition.mode = shell::TransitionMode::Crossfade;
        app.settings.transition.duration_ms = 4_000;
        assert_eq!(app.should_trigger_transition(&report_mid), None);
        assert_eq!(
            app.should_trigger_transition(&report_near),
            Some((1, false))
        );

        // Arm guard prevents duplicate triggers for the same track.
        app.player.transition_armed_for = Some("t1".into());
        assert_eq!(app.should_trigger_transition(&report_near), None);

        // Same-album tracks: preserve_album_flow uses Gapless stage lead (6s), so 9s remaining
        // does not trigger early, while 4s remaining triggers with same_album=true.
        app.player.index = Some(1);
        app.player.transition_armed_for = None;
        let same_album_far = PlayerReport {
            playing: true,
            track_id: Some("t2".into()),
            position_ms: 171_000,
            duration_ms: 180_000,
            engine_has_source: true,
            ..PlayerReport::default()
        };
        let same_album_near = PlayerReport {
            playing: true,
            track_id: Some("t2".into()),
            position_ms: 176_000,
            duration_ms: 180_000,
            engine_has_source: true,
            ..PlayerReport::default()
        };
        assert_eq!(app.should_trigger_transition(&same_album_far), None);
        assert_eq!(
            app.should_trigger_transition(&same_album_near),
            Some((2, true))
        );

        // Old settings JSON without `transition` field deserializes cleanly with Off default.
        let legacy: crate::app::Settings = serde_json::from_str(r#"{"volume":75.0}"#).unwrap();
        assert_eq!(legacy.transition.mode, shell::TransitionMode::Off);
        assert!(!legacy.transition.fade_on_skip);
    }

    #[test]
    fn smart_mix_does_not_arm_on_the_decode_frontier() {
        let mut app = test_app();
        let mut e1 = entry("t1", "This Is What You Came For", "Calvin Harris", 221_901);
        e1.album = Some("Single A".into());
        let mut e2 = entry("t2", "One Kiss", "Calvin Harris", 214_847);
        e2.album = Some("Single B".into());
        app.player.queue = vec![e1, e2];
        app.player.index = Some(0);
        app.settings.transition.mode = shell::TransitionMode::SmartMix;
        app.settings.transition.preserve_album_flow = false;

        // Engine duration is only the decoded frontier (~77s). The queue
        // knows the song is 3:42. Position 0:50 must not arm.
        let frontier = PlayerReport {
            playing: true,
            track_id: Some("t1".into()),
            position_ms: 50_000,
            duration_ms: 77_252,
            engine_has_source: true,
            ..PlayerReport::default()
        };
        assert_eq!(app.should_trigger_transition(&frontier), None);

        let outro = PlayerReport {
            playing: true,
            track_id: Some("t1".into()),
            position_ms: 200_000,
            duration_ms: 77_252,
            engine_has_source: true,
            ..PlayerReport::default()
        };
        assert_eq!(app.should_trigger_transition(&outro), Some((1, false)));
    }
}
