//! Apple Music AutoMix-grade smooth transitions:
//! - Disk-streaming global 3-probe BPM & 12-bin Camelot key analysis (~30 KB transient)
//! - 45 s bar/downbeat & center-channel vocal-gap phrase detection
//! - Seamless 1–2 bar DJ beat-looping (`i16` compact buffer with 15 ms equal-power seam)
//! - Pitch-preserving WSOLA time-stretching (≤ 32 KB ring, dropped once rate hits 1.0×)
//! - Stack-only 3-band DJ EQ (`Low`/`Mid`/`High`) + RMS loudness matching + 1/2-beat echo wash
//! - Sample-exact inline [`MixSource`] (0.00 ms handoff jitter) with live `mix_progress` telemetry
//! - Active RSS ceiling guard (`RSS_GUARD_MB = 320`) to keep process RAM strictly under 350–400 MB.

use std::f32::consts::{FRAC_PI_2, PI};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::pcm_cache::{self, PcmMeta};

/// Minimum and maximum configurable transition duration in milliseconds.
pub const MIN_DURATION_MS: u32 = 1_000;
pub const MAX_DURATION_MS: u32 = 20_000;
pub const DEFAULT_DURATION_MS: u32 = 4_000;

/// Anti-click micro-ramp for Gapless handoffs (15 ms).
pub const GAPLESS_RAMP_MS: u32 = 15;
/// Brief breath of silence in the middle of FadeThrough (200 ms).
pub const FADE_THROUGH_GAP_MS: u32 = 200;
/// Short fade-out used when `fade_on_skip` is enabled (150 ms).
pub const SKIP_FADE_MS: u32 = 150;

/// Soft RSS threshold (in MiB) to keep average RSS in the 250–300 MiB band
/// and peak RSS below 350 MiB (never approaching 400 MiB).
pub const RSS_GUARD_MB: usize = 320;

/// Maximum channel count handled by stack-allocated DSP state.
const MAX_DSP_CHANNELS: usize = 8;

/// Read current resident set size in MiB from `/proc/self/statm` on Linux.
/// Zero heap allocations (reads into a 64-byte stack buffer).
pub fn process_rss_mb() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/proc/self/statm").ok()?;
        let mut buf = [0u8; 64];
        let n = f.read(&mut buf).ok()?;
        let text = std::str::from_utf8(&buf[..n]).ok()?;
        let rss_pages: usize = text.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf(_SC_PAGESIZE) is thread-safe and read-only.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page <= 0 {
            return None;
        }
        Some(rss_pages.saturating_mul(page as usize) / (1024 * 1024))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// True when process RSS is comfortably under [`RSS_GUARD_MB`].
pub fn rss_under_budget() -> bool {
    process_rss_mb().is_none_or(|mb| mb < RSS_GUARD_MB)
}

/// Available track-to-track transition modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum TransitionMode {
    /// Hard stop and start next track (zero extra work).
    #[default]
    Off,
    /// Sample-accurate handoff trimming digital silence padding with a 15 ms anti-click ramp.
    Gapless,
    /// Smooth S-curve crossfade keeping perceived loudness steady across tracks.
    Crossfade,
    /// Smooth fade-out to silence, brief breath, then smooth fade-in of the next track.
    FadeThrough,
    /// DJ-style high-pass wash-out with subtle echo tail into low-pass reveal.
    FilterSweep,
    /// Apple Music AutoMix-style DJ transition: global BPM/key match, pitch-preserving
    /// WSOLA tempo glide, downbeat/vocal-gap phrasing, 1–2 bar beat looping, 3-band EQ & bass swap.
    SmartMix,
}

impl TransitionMode {
    pub const ALL: &'static [TransitionMode] = &[
        TransitionMode::Off,
        TransitionMode::Gapless,
        TransitionMode::Crossfade,
        TransitionMode::FadeThrough,
        TransitionMode::FilterSweep,
        TransitionMode::SmartMix,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Gapless => "Gapless",
            Self::Crossfade => "Crossfade",
            Self::FadeThrough => "Fade Through",
            Self::FilterSweep => "Filter Sweep",
            Self::SmartMix => "Smart Mix",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Off => "Play each track to the end and switch immediately.",
            Self::Gapless => "Seamless handoff trimming silence at track boundaries.",
            Self::Crossfade => "Smooth loudness-matched blend across tracks.",
            Self::FadeThrough => "Fade smoothly to silence, pause briefly, then fade in.",
            Self::FilterSweep => "DJ-style high-pass wash-out with echo tail into the next track.",
            Self::SmartMix => {
                "AutoMix DJ blend: beat/bar & key matching, pitch-safe tempo glide, 3-band EQ, and beat looping."
            }
        }
    }

    /// Whether this mode uses the configurable duration slider.
    /// `SmartMix` chooses musical phrase/bar lengths automatically like Apple Music AutoMix.
    pub fn uses_duration(self) -> bool {
        matches!(
            self,
            Self::Crossfade | Self::FadeThrough | Self::FilterSweep
        )
    }
}

fn default_allow_looping() -> bool {
    true
}

/// Persisted user configuration for smooth transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TransitionConfig {
    pub mode: TransitionMode,
    /// Overlap or fade duration in milliseconds (`1000..=12000`).
    pub duration_ms: u32,
    /// Use Gapless instead of overlap when consecutive tracks share the same album.
    pub preserve_album_flow: bool,
    /// Apply a quick 150 ms fade-out on manual Next/Prev/queue jumps.
    pub fade_on_skip: bool,
    /// Allow Smart Mix to seamlessly loop a 1–2 bar groove segment on Track A's
    /// outro or Track B's intro to avoid abrupt cuts or vocal clashes.
    #[serde(default = "default_allow_looping")]
    pub allow_looping: bool,
}

impl Default for TransitionConfig {
    fn default() -> Self {
        Self {
            mode: TransitionMode::Off,
            duration_ms: DEFAULT_DURATION_MS,
            preserve_album_flow: true,
            fade_on_skip: false,
            allow_looping: true,
        }
    }
}

impl TransitionConfig {
    pub fn clamped_duration_ms(self) -> u32 {
        self.duration_ms.clamp(MIN_DURATION_MS, MAX_DURATION_MS)
    }

    /// Resolve the effective mode for a handoff, respecting `preserve_album_flow`.
    pub fn effective_mode(self, same_album: bool) -> TransitionMode {
        if self.mode == TransitionMode::Off {
            return TransitionMode::Off;
        }
        if same_album && self.preserve_album_flow {
            TransitionMode::Gapless
        } else {
            self.mode
        }
    }

    /// How many milliseconds before track end the UI should stage the upcoming
    /// transition. SmartMix stages ~34 s early so early outro exits on
    /// synced-lyric finishes / quiet fade-outs (capped at 30 s) are always caught.
    pub fn stage_lead_ms(self, same_album: bool) -> u64 {
        match self.effective_mode(same_album) {
            TransitionMode::Off => 0,
            TransitionMode::Gapless => 6_000,
            TransitionMode::Crossfade
            | TransitionMode::FadeThrough
            | TransitionMode::FilterSweep => u64::from(self.clamped_duration_ms()) + 6_000,
            TransitionMode::SmartMix => 36_000,
        }
    }
}

/// Envelope curve shape applied to a deck.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeKind {
    None = 0,
    /// Equal-power fade (`cos`/`sin` of `t * pi/2`).
    EqualPower = 1,
    /// Smooth S-curve cosine fade (`0.5 * (1 +- cos(t * pi))`).
    Cosine = 2,
    /// Linear ramp (used for short anti-click micro-ramps).
    Linear = 3,
    /// DJ high-pass wash-out (outgoing) + low-pass reveal (incoming), optionally with echo tail.
    FilterSweep = 4,
    /// True 3-band DJ EQ (`Low < 200 Hz`, `Mid 200–3200 Hz`, `High > 3200 Hz`):
    /// highs blend first, bass swaps cleanly on the midpoint downbeat, mids avoid vocal clash.
    ThreeBandDj = 5,
}

impl EnvelopeKind {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::EqualPower,
            2 => Self::Cosine,
            3 => Self::Linear,
            4 => Self::FilterSweep,
            5 => Self::ThreeBandDj,
            _ => Self::None,
        }
    }
}

/// Which deck (if any) uses a seamless 1–2 bar DJ beat loop during the transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoopTarget {
    #[default]
    None,
    /// Loop a clean 1–2 bar groove segment of Track A's outro while Track B builds in.
    Outgoing,
    /// Loop a clean 1–2 bar intro groove of Track B underneath Track A, releasing right on Bar 1.
    Incoming,
}

/// Compact specification for a 1–2 bar DJ beat loop (loaded on demand in `i16`, ≤ 4 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LoopSpec {
    pub target: LoopTarget,
    pub start_frame: u64,
    pub len_frames: u64,
    pub repeats: u8,
}

impl LoopSpec {
    pub fn is_active(self) -> bool {
        self.target != LoopTarget::None && self.len_frames > 0 && self.repeats > 0
    }
}

/// Resolved per-handoff transition parameters computed from the actual on-disk
/// outgoing and incoming PCM files.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitionPlan {
    pub effective_mode: TransitionMode,
    /// Exact outgoing track position (in ms) when the mix starts.
    pub trigger_at_ms: u64,
    pub out_curve: EnvelopeKind,
    pub out_ms: u32,
    pub in_curve: EnvelopeKind,
    pub in_delay_ms: u32,
    pub in_ms: u32,
    /// Starting frame in the incoming track's PCM file.
    pub incoming_start_frame: u64,
    /// Initial pitch-preserving WSOLA tempo ratio (`1.0` = native speed;
    /// e.g. `bpm_out / bpm_in` in `[0.84, 1.16]` for beat-matched SmartMix).
    pub incoming_start_rate: f32,
    /// How long (in ms) WSOLA holds `incoming_start_rate` locked to Track A
    /// (typically the full overlap duration so drums never drift mid-mix!).
    pub rate_hold_ms: u32,
    /// How long (in ms) the WSOLA tempo ratio glides back to `1.0` AFTER
    /// `rate_hold_ms` finishes. `0` disables WSOLA.
    pub rate_glide_ms: u32,
    /// Initial RMS loudness-match gain on Track B (`0.65..=1.55`), gliding to `1.0`.
    pub incoming_gain_start: f32,
    /// Optional 1/2-beat DJ echo-out delay in ms on Track A (`0` = off).
    pub out_echo_ms: u32,
    /// Optional 1–2 bar DJ beat loop on Track A's outro or Track B's intro.
    pub loop_spec: LoopSpec,
    /// Diagnostic telemetry for debug logs.
    pub bpm_out: f32,
    pub bpm_in: f32,
    pub harmonic_match: bool,
    /// Detected timestamp (ms) where Track A's drums/beat ended (0 if beatless).
    pub drum_end_ms: u64,
}

impl TransitionPlan {
    /// Build a concrete, sample-aligned transition plan using both the outgoing
    /// and incoming on-disk PCM files (when available), plus optional
    /// `last_lyric_end_ms` from Track A's synced lyrics so SmartMix targets the
    /// exact downbeat right after the final lyric (clamped to the last 30 s).
    pub fn build(
        config: TransitionConfig,
        same_album: bool,
        outgoing: Option<(&Path, &PcmMeta)>,
        incoming: Option<(&Path, &PcmMeta)>,
        fallback_out_duration_ms: u64,
        last_lyric_end_ms: Option<u64>,
    ) -> Self {
        let mode = config.effective_mode(same_album);
        let dur = config.clamped_duration_ms();
        let out_dur_ms = outgoing
            .map(|(_, m)| m.duration_ms)
            .unwrap_or(fallback_out_duration_ms);

        match mode {
            TransitionMode::Off => Self::noop(out_dur_ms),
            TransitionMode::Gapless => {
                let out_tail_ms = outgoing
                    .map(|(p, m)| {
                        let f = scan_tail_frame(p, m.rate, m.channels, m.frames, 4_000, 0.002);
                        f.saturating_mul(1000) / u64::from(m.rate.max(1))
                    })
                    .unwrap_or(out_dur_ms);
                let in_head_frame = incoming
                    .map(|(p, m)| scan_head_frame(p, m.rate, m.channels, m.frames, 4_000, 0.002))
                    .unwrap_or(0);
                Self {
                    effective_mode: TransitionMode::Gapless,
                    trigger_at_ms: out_tail_ms.saturating_sub(u64::from(GAPLESS_RAMP_MS)),
                    out_curve: EnvelopeKind::Linear,
                    out_ms: GAPLESS_RAMP_MS,
                    in_curve: EnvelopeKind::Linear,
                    in_delay_ms: 0,
                    in_ms: GAPLESS_RAMP_MS,
                    incoming_start_frame: in_head_frame,
                    incoming_start_rate: 1.0,
                    rate_hold_ms: 0,
                    rate_glide_ms: 0,
                    incoming_gain_start: 1.0,
                    out_echo_ms: 0,
                    loop_spec: LoopSpec::default(),
                    bpm_out: 0.0,
                    bpm_in: 0.0,
                    harmonic_match: true,
                    drum_end_ms: 0,
                }
            }
            TransitionMode::Crossfade => {
                let out_tail_ms = outgoing
                    .map(|(p, m)| {
                        let f = scan_tail_frame(p, m.rate, m.channels, m.frames, 8_000, 0.003);
                        f.saturating_mul(1000) / u64::from(m.rate.max(1))
                    })
                    .unwrap_or(out_dur_ms);
                let in_head_frame = incoming
                    .map(|(p, m)| scan_head_frame(p, m.rate, m.channels, m.frames, 4_000, 0.002))
                    .unwrap_or(0);
                let actual_dur = dur.min((out_tail_ms / 2) as u32).max(500);
                let gain_match =
                    compute_boundary_gain_match(outgoing, incoming, out_tail_ms, in_head_frame);
                Self {
                    effective_mode: TransitionMode::Crossfade,
                    trigger_at_ms: out_tail_ms.saturating_sub(u64::from(actual_dur)),
                    out_curve: EnvelopeKind::Cosine,
                    out_ms: actual_dur,
                    in_curve: EnvelopeKind::Cosine,
                    in_delay_ms: 0,
                    in_ms: actual_dur,
                    incoming_start_frame: in_head_frame,
                    incoming_start_rate: 1.0,
                    rate_hold_ms: 0,
                    rate_glide_ms: 0,
                    incoming_gain_start: gain_match,
                    out_echo_ms: 0,
                    loop_spec: LoopSpec::default(),
                    bpm_out: 0.0,
                    bpm_in: 0.0,
                    harmonic_match: true,
                    drum_end_ms: 0,
                }
            }
            TransitionMode::FadeThrough => {
                let out_tail_ms = outgoing
                    .map(|(p, m)| {
                        let f = scan_tail_frame(p, m.rate, m.channels, m.frames, 8_000, 0.003);
                        f.saturating_mul(1000) / u64::from(m.rate.max(1))
                    })
                    .unwrap_or(out_dur_ms);
                let in_head_frame = incoming
                    .map(|(p, m)| scan_head_frame(p, m.rate, m.channels, m.frames, 4_000, 0.002))
                    .unwrap_or(0);
                let half = (dur / 2).max(400).min((out_tail_ms / 3) as u32).max(300);
                Self {
                    effective_mode: TransitionMode::FadeThrough,
                    trigger_at_ms: out_tail_ms.saturating_sub(u64::from(half)),
                    out_curve: EnvelopeKind::Cosine,
                    out_ms: half,
                    in_curve: EnvelopeKind::Cosine,
                    in_delay_ms: half + FADE_THROUGH_GAP_MS,
                    in_ms: half,
                    incoming_start_frame: in_head_frame,
                    incoming_start_rate: 1.0,
                    rate_hold_ms: 0,
                    rate_glide_ms: 0,
                    incoming_gain_start: 1.0,
                    out_echo_ms: 0,
                    loop_spec: LoopSpec::default(),
                    bpm_out: 0.0,
                    bpm_in: 0.0,
                    harmonic_match: true,
                    drum_end_ms: 0,
                }
            }
            TransitionMode::FilterSweep => {
                let out_tail_ms = outgoing
                    .map(|(p, m)| {
                        let f = scan_tail_frame(p, m.rate, m.channels, m.frames, 8_000, 0.003);
                        f.saturating_mul(1000) / u64::from(m.rate.max(1))
                    })
                    .unwrap_or(out_dur_ms);
                let in_head_frame = incoming
                    .map(|(p, m)| scan_head_frame(p, m.rate, m.channels, m.frames, 4_000, 0.002))
                    .unwrap_or(0);
                let actual_dur = dur.min((out_tail_ms / 2) as u32).max(500);
                let gain_match =
                    compute_boundary_gain_match(outgoing, incoming, out_tail_ms, in_head_frame);
                Self {
                    effective_mode: TransitionMode::FilterSweep,
                    trigger_at_ms: out_tail_ms.saturating_sub(u64::from(actual_dur)),
                    out_curve: EnvelopeKind::FilterSweep,
                    out_ms: actual_dur,
                    in_curve: EnvelopeKind::FilterSweep,
                    in_delay_ms: 0,
                    in_ms: actual_dur,
                    incoming_start_frame: in_head_frame,
                    incoming_start_rate: 1.0,
                    rate_hold_ms: 0,
                    rate_glide_ms: 0,
                    incoming_gain_start: gain_match,
                    out_echo_ms: if rss_under_budget() { 240 } else { 0 },
                    loop_spec: LoopSpec::default(),
                    bpm_out: 0.0,
                    bpm_in: 0.0,
                    harmonic_match: true,
                    drum_end_ms: 0,
                }
            }
            TransitionMode::SmartMix => {
                build_smart_mix_plan(config, outgoing, incoming, out_dur_ms, last_lyric_end_ms)
            }
        }
    }

    fn noop(out_dur_ms: u64) -> Self {
        Self {
            effective_mode: TransitionMode::Off,
            trigger_at_ms: out_dur_ms,
            out_curve: EnvelopeKind::None,
            out_ms: 0,
            in_curve: EnvelopeKind::None,
            in_delay_ms: 0,
            in_ms: 0,
            incoming_start_frame: 0,
            incoming_start_rate: 1.0,
            rate_hold_ms: 0,
            rate_glide_ms: 0,
            incoming_gain_start: 1.0,
            out_echo_ms: 0,
            loop_spec: LoopSpec::default(),
            bpm_out: 0.0,
            bpm_in: 0.0,
            harmonic_match: true,
            drum_end_ms: 0,
        }
    }

    /// Total time in milliseconds until the outgoing deck has completely faded out.
    pub fn outgoing_total_ms(self) -> u64 {
        u64::from(self.out_ms)
            .saturating_add(u64::from(self.out_echo_ms))
            .saturating_add(150)
    }

    /// Total visual mix duration in milliseconds (spans from `trigger_at_ms` until
    /// Track A has faded out and Track B has fully arrived).
    pub fn mix_span_ms(self) -> u32 {
        self.out_ms
            .max(self.in_delay_ms.saturating_add(self.in_ms))
            .max(1)
    }
}

// ---------------------------------------------------------------------------
// Global 3-Probe BPM/Key Analyzer & 45 s Bar/Vocal-Gap Phrase Scanner
// ---------------------------------------------------------------------------

/// Global tempo & musical key extracted from the core body of a track (25%, 50%, 75%).
#[derive(Debug, Clone)]
pub struct GlobalTrackProfile {
    pub bpm: f32,
    pub beat_confidence: f32,
    pub chroma: [f32; 12],
    pub camelot: (u8, bool),
}

/// Metrics for a single 4-beat musical bar (Bar 1 downbeat → next Bar 1).
#[derive(Debug, Clone, Copy)]
pub struct BarInfo {
    /// Absolute downbeat frame in the PCM file (1 ms refined).
    pub start_frame: u64,
    /// Duration of this bar in frames (~4 beats).
    pub len_frames: u64,
    /// Absolute downbeat timestamp in ms.
    pub start_ms: u64,
    /// Overall normalized RMS loudness `[0.0, 1.0]`.
    pub rms: f32,
    /// Sub-bass / kick energy `< 180 Hz`.
    pub bass_energy: f32,
    /// Percussive drum activity (kick/snare transient flux + sub-bass punch)
    /// used to detect where the beat actually stops before spoken/ambient outros.
    pub drum_score: f32,
    /// Center-channel 300–3400 Hz vocal presence indicator `[0.0, 1.0]`.
    pub vocal_score: f32,
}

/// Structural phrase analysis of an outro or intro window locked to `global.bpm`.
#[derive(Debug, Clone)]
pub struct PhraseAnalysis {
    pub global: GlobalTrackProfile,
    pub bars: Vec<BarInfo>,
    pub active_edge_ms: u64,
}

/// Stream a 100 Hz onset flux + 12-bin chroma pass over `[start_frame, end_frame)`.
/// Uses only a tiny ~18 KB chunk read buffer.
#[allow(clippy::too_many_arguments)]
fn scan_flux_and_chroma(
    file: &mut std::fs::File,
    meta: &PcmMeta,
    start_frame: u64,
    end_frame: u64,
    flux_out: &mut Vec<f32>,
    rms_out: &mut Vec<f32>,
    bass_out: &mut Vec<f32>,
    vocal_out: &mut Vec<f32>,
    chroma_acc: &mut [f64; 12],
    chroma_hops: &mut usize,
) {
    let rate = meta.rate.max(1);
    let ch = meta.channels.max(1) as usize;
    let end_frame = end_frame.min(meta.frames);
    if end_frame <= start_frame + u64::from(rate / 2) {
        return;
    }

    let hop_frames = (rate / 100).max(1) as usize; // 10 ms hop
    let chunk_frames = (hop_frames * 10) as u64; // 100 ms read chunks (~18 KB)

    // 1-pole filters: 180 Hz low-pass (kick), 300 Hz & 3400 Hz bandpass (vocal mid/side).
    let dt = 1.0 / rate as f32;
    let alpha_180 = dt / (1.0 / (2.0 * PI * 180.0) + dt);
    let alpha_300 = dt / (1.0 / (2.0 * PI * 300.0) + dt);
    let alpha_3400 = dt / (1.0 / (2.0 * PI * 3400.0) + dt);
    let mut lp_180 = 0.0f32;
    let mut mid_lp300 = 0.0f32;
    let mut mid_lp3400 = 0.0f32;
    let mut side_lp300 = 0.0f32;
    let mut side_lp3400 = 0.0f32;
    let mut prev_low_e = 0.0f32;
    let mut prev_hi_e = 0.0f32;

    // 36 Goertzel pitch bins across 3 octaves (C3..B5, stack-allocated 144 B).
    let mut goertzel_coeff = [0.0f32; 36];
    for (idx, coeff) in goertzel_coeff.iter_mut().enumerate() {
        let midi = 48 + idx as i32;
        let freq = 440.0 * 2.0f32.powf((midi - 69) as f32 / 12.0);
        *coeff = 2.0 * (2.0 * PI * freq / rate as f32).cos();
    }

    let mut cur = start_frame;
    while cur < end_frame {
        let n = chunk_frames.min(end_frame - cur);
        let Ok(pcm) = pcm_cache::read_at(file, meta.channels, cur, n) else {
            break;
        };
        let got_frames = pcm.len() / ch;
        if got_frames == 0 {
            break;
        }
        let mut off = 0usize;
        while off + hop_frames <= got_frames {
            let mut low_sq = 0.0f32;
            let mut hi_sq = 0.0f32;
            let mut tot_sq = 0.0f32;
            let mut v_mid_sq = 0.0f32;
            let mut v_side_sq = 0.0f32;

            let do_chroma = (flux_out.len() & 7) == 0;
            let mut s1 = [0.0f32; 36];
            let mut s2 = [0.0f32; 36];

            for f in 0..hop_frames {
                let base = (off + f) * ch;
                let (l, r) = if ch >= 2 {
                    (pcm[base] as f32 / 32768.0, pcm[base + 1] as f32 / 32768.0)
                } else {
                    let m = pcm[base] as f32 / 32768.0;
                    (m, m)
                };
                let mid = (l + r) * 0.5;
                let side = (l - r) * 0.5;

                lp_180 += alpha_180 * (mid - lp_180);
                let hi = mid - lp_180;
                low_sq += lp_180 * lp_180;
                hi_sq += hi * hi;
                tot_sq += mid * mid;

                // Vocal band (300–3400 Hz) center vs stereo side energy.
                mid_lp300 += alpha_300 * (mid - mid_lp300);
                mid_lp3400 += alpha_3400 * (mid - mid_lp3400);
                let v_mid = mid_lp3400 - mid_lp300;
                side_lp300 += alpha_300 * (side - side_lp300);
                side_lp3400 += alpha_3400 * (side - side_lp3400);
                let v_side = side_lp3400 - side_lp300;
                v_mid_sq += v_mid * v_mid;
                v_side_sq += v_side * v_side;

                if do_chroma {
                    for b in 0..36 {
                        let s0 = mid + goertzel_coeff[b] * s1[b] - s2[b];
                        s2[b] = s1[b];
                        s1[b] = s0;
                    }
                }
            }

            if do_chroma {
                for b in 0..36 {
                    let power = (s1[b] * s1[b] + s2[b] * s2[b] - goertzel_coeff[b] * s1[b] * s2[b])
                        .max(0.0) as f64;
                    chroma_acc[b % 12] += power.sqrt();
                }
                *chroma_hops += 1;
            }

            let inv = 1.0 / hop_frames as f32;
            let low_e = (low_sq * inv).sqrt();
            let hi_e = (hi_sq * inv).sqrt();
            let rms = (tot_sq * inv).sqrt();
            let v_mid_e = (v_mid_sq * inv).sqrt();
            let v_side_e = (v_side_sq * inv).sqrt();
            // Center-focused vocal indicator weighted by vocal-band amplitude relative to bass.
            let center_dom = v_mid_e / (v_mid_e + v_side_e + 1e-4);
            let vocal_ratio = (v_mid_e / (rms + 1e-4)).clamp(0.0, 1.0);
            let vocal = (vocal_ratio * center_dom * (rms * 5.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);

            let flux = (low_e - prev_low_e).max(0.0) * 2.4 + (hi_e - prev_hi_e).max(0.0);
            prev_low_e = low_e;
            prev_hi_e = hi_e;

            flux_out.push(flux);
            rms_out.push(rms);
            bass_out.push(low_e);
            vocal_out.push(vocal);
            off += hop_frames;
        }
        cur += got_frames as u64;
    }
}

/// Estimate true global BPM & Camelot key by probing three 10-second windows
/// across the core body of the song (25%, 50%, 75%) so beatless intros and
/// ambient fade-outs never corrupt tempo detection.
pub fn analyze_global_bpm_key(path: &Path, meta: &PcmMeta) -> Option<GlobalTrackProfile> {
    let mut file = std::fs::File::open(path).ok()?;
    let rate = meta.rate.max(1) as u64;
    if meta.frames < rate * 6 {
        return None;
    }

    let probe_frames = (rate * 10).min(meta.frames / 3).max(rate * 4);
    let centers = [
        meta.frames * 25 / 100,
        meta.frames * 50 / 100,
        meta.frames * 75 / 100,
    ];

    // Accumulate lag autocorrelation across all 3 body probes (68..=178 BPM -> lags 34..=88).
    const MIN_LAG: usize = 34;
    const MAX_LAG: usize = 88;
    let mut lag_scores = [0.0f32; MAX_LAG + 1];
    let mut valid_probes = 0usize;
    let mut chroma_acc = [0.0f64; 12];
    let mut chroma_hops = 0usize;

    let mut flux = Vec::with_capacity(1100);
    let mut rms = Vec::with_capacity(1100);
    let mut bass = Vec::with_capacity(1100);
    let mut vocal = Vec::with_capacity(1100);

    for center in centers {
        let start = center.saturating_sub(probe_frames / 2);
        let end = (start + probe_frames).min(meta.frames);
        flux.clear();
        rms.clear();
        bass.clear();
        vocal.clear();
        scan_flux_and_chroma(
            &mut file,
            meta,
            start,
            end,
            &mut flux,
            &mut rms,
            &mut bass,
            &mut vocal,
            &mut chroma_acc,
            &mut chroma_hops,
        );
        let n = flux.len();
        if n < MAX_LAG * 2 + 10 {
            continue;
        }
        let mean: f32 = flux.iter().sum::<f32>() / n as f32;
        let centered: Vec<f32> = flux.iter().map(|&v| (v - mean).max(0.0)).collect();
        let energy: f32 = centered.iter().map(|&v| v * v).sum();
        if energy < 1e-6 {
            continue;
        }
        valid_probes += 1;
        for lag in MIN_LAG..=MAX_LAG {
            let mut s1 = 0.0f32;
            for i in 0..(n - lag) {
                s1 += centered[i] * centered[i + lag];
            }
            let mut comb = s1;
            if lag * 2 < n {
                let mut s2 = 0.0f32;
                for i in 0..(n - lag * 2) {
                    s2 += centered[i] * centered[i + lag * 2];
                }
                comb += 0.55 * s2;
            }
            if lag * 4 < n {
                let mut s4 = 0.0f32;
                for i in 0..(n - lag * 4) {
                    s4 += centered[i] * centered[i + lag * 4];
                }
                comb += 0.30 * s4;
            }
            lag_scores[lag] += comb / energy;
        }
    }

    let mut chroma = [0.0f32; 12];
    if chroma_hops > 0 {
        let norm: f64 = chroma_acc.iter().map(|v| v * v).sum::<f64>().sqrt();
        if norm > 1e-9 {
            for i in 0..12 {
                chroma[i] = (chroma_acc[i] / norm) as f32;
            }
        }
    }
    let camelot = estimate_camelot_key(&chroma);

    if valid_probes == 0 {
        return Some(GlobalTrackProfile {
            bpm: 0.0,
            beat_confidence: 0.0,
            chroma,
            camelot,
        });
    }

    let inv_p = 1.0 / valid_probes as f32;
    let mut best_lag = 50usize;
    let mut best_score = 0.0f32;
    for (lag, score) in lag_scores
        .iter_mut()
        .enumerate()
        .skip(MIN_LAG)
        .take(MAX_LAG - MIN_LAG + 1)
    {
        let bpm = 6000.0 / lag as f32;
        let prior = 1.0 - ((bpm - 120.0) / 150.0).powi(2) * 0.16;
        *score *= inv_p * prior;
        if *score > best_score {
            best_score = *score;
            best_lag = lag;
        }
    }

    // Parabolic sub-hop interpolation for fractional BPM accuracy.
    let refined_lag = if best_lag > MIN_LAG && best_lag < MAX_LAG {
        let y0 = lag_scores[best_lag - 1];
        let y1 = lag_scores[best_lag];
        let y2 = lag_scores[best_lag + 1];
        let denom = y0 - 2.0 * y1 + y2;
        if denom.abs() > 1e-6 {
            best_lag as f32 + (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5)
        } else {
            best_lag as f32
        }
    } else {
        best_lag as f32
    };

    let bpm = (6000.0 / refined_lag).clamp(68.0, 178.0);
    let beat_confidence = (best_score * 1.15).clamp(0.0, 1.0);

    Some(GlobalTrackProfile {
        bpm,
        beat_confidence,
        chroma,
        camelot,
    })
}

/// Lock the known `global.bpm` onto Track A's last 45 s (outro) or Track B's
/// first 45 s (intro), identify true 4-beat Bar 1 downbeats (`phase % 4`),
/// refine downbeats to 1 ms kick onset accuracy, and compute per-bar loudness
/// and center-channel vocal presence.
pub fn analyze_phrase_window(
    path: &Path,
    meta: &PcmMeta,
    is_outro: bool,
) -> Option<PhraseAnalysis> {
    let global = analyze_global_bpm_key(path, meta)?;
    let mut file = std::fs::File::open(path).ok()?;
    let rate = meta.rate.max(1) as u64;
    let win_frames = (rate * 45)
        .min(meta.frames / 2)
        .max(rate * 8)
        .min(meta.frames);
    let (start_frame, end_frame) = if is_outro {
        (meta.frames.saturating_sub(win_frames), meta.frames)
    } else {
        (0, win_frames)
    };

    let mut flux = Vec::with_capacity(4600);
    let mut rms = Vec::with_capacity(4600);
    let mut bass = Vec::with_capacity(4600);
    let mut vocal = Vec::with_capacity(4600);
    let mut dummy_chroma = [0.0f64; 12];
    let mut dummy_hops = 0usize;

    scan_flux_and_chroma(
        &mut file,
        meta,
        start_frame,
        end_frame,
        &mut flux,
        &mut rms,
        &mut bass,
        &mut vocal,
        &mut dummy_chroma,
        &mut dummy_hops,
    );

    let n = flux.len();
    if n < 100 {
        return None;
    }

    let start_ms = start_frame.saturating_mul(1000) / rate;
    let active_edge_ms = if is_outro {
        let last_loud = rms
            .iter()
            .rposition(|&r| r >= 0.025)
            .unwrap_or(n.saturating_sub(1));
        start_ms + (last_loud as u64 + 1) * 10
    } else {
        let first_loud = rms.iter().position(|&r| r >= 0.02).unwrap_or(0);
        start_ms + first_loud as u64 * 10
    };

    if global.bpm < 50.0 || global.beat_confidence < 0.16 {
        return Some(PhraseAnalysis {
            global,
            bars: Vec::new(),
            active_edge_ms,
        });
    }

    // Lock beat phase in this window using the true global BPM (`hop = 10 ms`).
    let beat_hops = 6000.0 / global.bpm;
    let lag_int = (beat_hops.round() as usize).clamp(34, 90);
    let mean: f32 = flux.iter().sum::<f32>() / n as f32;
    let centered: Vec<f32> = flux.iter().map(|&v| (v - mean).max(0.0)).collect();

    let mut best_phase = 0usize;
    let mut best_phase_score = -1.0f32;
    for phase in 0..lag_int {
        let mut s = 0.0f32;
        let mut k = 0usize;
        loop {
            let idx = (phase as f32 + k as f32 * beat_hops).round() as usize;
            if idx >= n {
                break;
            }
            s += centered[idx]
                + 0.45 * centered[idx.saturating_sub(1)]
                + 0.45 * centered.get(idx + 1).copied().unwrap_or(0.0);
            k += 1;
        }
        if s > best_phase_score {
            best_phase_score = s;
            best_phase = phase;
        }
    }

    // Build beat list and score which modulo-4 phase (`0..4`) is true Bar 1 (Downbeat)
    // using kick-accent + harmonic/energy change on beat 1.
    let mut beats: Vec<usize> = Vec::new();
    let mut k = 0usize;
    loop {
        let nom = (best_phase as f32 + k as f32 * beat_hops).round() as usize;
        if nom >= n {
            break;
        }
        let lo = nom.saturating_sub(2);
        let hi = (nom + 2).min(n - 1);
        let mut pk = nom;
        let mut pv = centered[nom];
        for (i, &v) in centered.iter().enumerate().take(hi + 1).skip(lo) {
            if v > pv {
                pv = v;
                pk = i;
            }
        }
        beats.push(pk);
        k += 1;
    }

    let mut bar_phase_score = [0.0f32; 4];
    for (bi, &hop) in beats.iter().enumerate() {
        let bass_at =
            bass.get(hop).copied().unwrap_or(0.0) + bass.get(hop + 1).copied().unwrap_or(0.0);
        let flux_at = centered[hop];
        bar_phase_score[bi % 4] += bass_at * 1.6 + flux_at;
    }
    let downbeat_mod = (0..4)
        .max_by(|&a, &b| bar_phase_score[a].total_cmp(&bar_phase_score[b]))
        .unwrap_or(0);

    // Aggregate metrics per 4-beat bar, refining every downbeat to 1 ms onset accuracy.
    let bar_len_frames = ((beat_hops * 4.0 * 0.01) * rate as f32).round() as u64;
    let mut bars = Vec::new();
    let mut bi = downbeat_mod;
    while bi + 4 < beats.len() {
        let h0 = beats[bi];
        let h1 = beats[bi + 4].min(n);
        if h1 <= h0 + 10 {
            bi += 4;
            continue;
        }
        let len = (h1 - h0) as f32;
        let bar_rms = rms[h0..h1].iter().sum::<f32>() / len;
        let bar_bass = bass[h0..h1].iter().sum::<f32>() / len;
        let bar_flux = centered[h0..h1].iter().sum::<f32>() / len;
        let bar_peak_flux = centered[h0..h1].iter().copied().fold(0.0f32, f32::max);
        // Drum score: combines average percussive onset flux, transient peak punch,
        // and sub-bass energy so spoken talking + soft bg music scores very low!
        let bar_drum = bar_flux * 2.5 + bar_peak_flux * 0.45 + bar_bass * 1.4;
        let bar_vocal = vocal[h0..h1].iter().sum::<f32>() / len;

        let nom_ms = start_ms + (h0 as u64) * 10;
        let nom_frame = nom_ms.saturating_mul(rate) / 1000;
        let refined = refine_onset_frame(path, meta, nom_frame).saturating_sub(rate * 6 / 1000);
        let refined_ms = refined.saturating_mul(1000) / rate;
        let exact_len = ((beats[bi + 4] - beats[bi]) as u64 * 10 * rate / 1000)
            .clamp(bar_len_frames * 9 / 10, bar_len_frames * 11 / 10);

        bars.push(BarInfo {
            start_frame: refined,
            len_frames: exact_len,
            start_ms: refined_ms,
            rms: bar_rms,
            bass_energy: bar_bass,
            drum_score: bar_drum,
            vocal_score: bar_vocal,
        });
        bi += 4;
    }

    Some(PhraseAnalysis {
        global,
        bars,
        active_edge_ms,
    })
}

/// Krumhansl-Schmuckler major/minor key correlation -> Camelot wheel `(1..=12, is_minor)`.
fn estimate_camelot_key(chroma: &[f32; 12]) -> (u8, bool) {
    const MAJOR: [f32; 12] = [
        6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
    ];
    const MINOR: [f32; 12] = [
        6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
    ];
    const MAJ_CAM: [u8; 12] = [8, 3, 10, 5, 12, 7, 2, 9, 4, 11, 6, 1];
    const MIN_CAM: [u8; 12] = [5, 12, 7, 2, 9, 4, 11, 6, 1, 8, 3, 10];

    let mut best_score = f32::NEG_INFINITY;
    let mut best = (8u8, false);
    for root in 0..12 {
        let mut maj = 0.0f32;
        let mut min = 0.0f32;
        for i in 0..12 {
            let c = chroma[(root + i) % 12];
            maj += c * MAJOR[i];
            min += c * MINOR[i];
        }
        if maj > best_score {
            best_score = maj;
            best = (MAJ_CAM[root], false);
        }
        if min > best_score {
            best_score = min;
            best = (MIN_CAM[root], true);
        }
    }
    best
}

fn keys_compatible(a: &GlobalTrackProfile, b: &GlobalTrackProfile) -> bool {
    let dot: f32 = a
        .chroma
        .iter()
        .zip(b.chroma.iter())
        .map(|(x, y)| x * y)
        .sum();
    if dot >= 0.80 {
        return true;
    }
    let (ca, ma) = a.camelot;
    let (cb, mb) = b.camelot;
    let diff = (ca as i8 - cb as i8).rem_euclid(12);
    let wheel_dist = diff.min(12 - diff);
    (ca == cb) || (ma == mb && wheel_dist <= 1)
}

/// Fold `bpm_in` by 0.5x / 2x octaves if closer to `bpm_out`, returning
/// `Some(bpm_out / folded_bpm_in)` when within ±16% pitch-preserving WSOLA range.
fn match_tempo_ratio(bpm_out: f32, bpm_in: f32) -> Option<f32> {
    if bpm_out < 50.0 || bpm_in < 50.0 {
        return None;
    }
    let candidates = [bpm_in, bpm_in * 0.5, bpm_in * 2.0];
    let best = candidates
        .into_iter()
        .min_by(|a, b| (a - bpm_out).abs().total_cmp(&(b - bpm_out).abs()))?;
    let ratio = bpm_out / best;
    if (0.84..=1.16).contains(&ratio) {
        Some(ratio)
    } else {
        None
    }
}

/// Compute loudness-match gain between outgoing tail and incoming head for non-SmartMix modes.
fn compute_boundary_gain_match(
    outgoing: Option<(&Path, &PcmMeta)>,
    incoming: Option<(&Path, &PcmMeta)>,
    out_tail_ms: u64,
    in_head_frame: u64,
) -> f32 {
    let (Some((op, om)), Some((ip, im))) = (outgoing, incoming) else {
        return 1.0;
    };
    let out_start_ms = out_tail_ms.saturating_sub(6_000);
    let out_start_frame = out_start_ms.saturating_mul(u64::from(om.rate)) / 1000;
    let out_rms = window_rms(op, om, out_start_frame, 4_000);
    let in_rms = window_rms(ip, im, in_head_frame, 4_000);
    if out_rms > 0.015 && in_rms > 0.015 {
        (out_rms / in_rms).clamp(0.70, 1.45)
    } else {
        1.0
    }
}

fn window_rms(path: &Path, meta: &PcmMeta, start_frame: u64, span_ms: u64) -> f32 {
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0.0;
    };
    let rate = meta.rate.max(1) as u64;
    let step = (rate / 5).max(1); // 200 ms chunks
    let end = (start_frame + span_ms * rate / 1000).min(meta.frames);
    let mut sum = 0.0f64;
    let mut cnt = 0usize;
    let mut cur = start_frame;
    while cur < end {
        let n = step.min(end - cur);
        let Ok(pcm) = pcm_cache::read_at(&mut file, meta.channels, cur, n) else {
            break;
        };
        if pcm.is_empty() {
            break;
        }
        sum += f64::from(chunk_rms(&pcm));
        cnt += 1;
        cur += n;
    }
    if cnt > 0 {
        (sum / cnt as f64) as f32
    } else {
        0.0
    }
}

/// Maximum milliseconds before track end that SmartMix is allowed to begin
/// transitioning (never exits earlier than the final 30 seconds).
const MAX_EARLY_EXIT_MS: u64 = 30_000;

/// Build an Apple Music AutoMix-grade DJ SmartMix plan:
/// 1. Global 3-probe BPM & Camelot key matching
/// 2. 45 s downbeat & vocal-gap phrase alignment, preferring the exact downbeat
///    right after `last_lyric_end_ms` (strictly clamped to the final 30 s!)
/// 3. Optional 1–2 bar seamless DJ beat-looping when outro is abrupt or intro vocals jump in early
/// 4. Pitch-preserving WSOLA tempo glide + 3-band DJ EQ + RMS loudness matching + echo wash-out
fn build_smart_mix_plan(
    config: TransitionConfig,
    outgoing: Option<(&Path, &PcmMeta)>,
    incoming: Option<(&Path, &PcmMeta)>,
    out_dur_ms: u64,
    last_lyric_end_ms: Option<u64>,
) -> TransitionPlan {
    // SmartMix determines its own musical phrase length automatically (no manual slider).
    let auto_dur_ms: u32 = 6_000;
    let earliest_exit_ms = out_dur_ms.saturating_sub(MAX_EARLY_EXIT_MS);
    let out_p = outgoing.and_then(|(p, m)| analyze_phrase_window(p, m, true));
    let in_p = incoming.and_then(|(p, m)| analyze_phrase_window(p, m, false));

    let (Some(out_p), Some(in_p), Some((_, in_meta))) = (out_p, in_p, incoming) else {
        let actual = 4_000u32.min((out_dur_ms / 2) as u32).max(500);
        return TransitionPlan {
            effective_mode: TransitionMode::SmartMix,
            trigger_at_ms: out_dur_ms.saturating_sub(u64::from(actual)),
            out_curve: EnvelopeKind::EqualPower,
            out_ms: actual,
            in_curve: EnvelopeKind::EqualPower,
            in_delay_ms: 0,
            in_ms: actual,
            incoming_start_frame: 0,
            incoming_start_rate: 1.0,
            rate_hold_ms: 0,
            rate_glide_ms: 0,
            incoming_gain_start: 1.0,
            out_echo_ms: 0,
            loop_spec: LoopSpec::default(),
            bpm_out: 0.0,
            bpm_in: 0.0,
            harmonic_match: true,
            drum_end_ms: 0,
        };
    };

    let harmonic = keys_compatible(&out_p.global, &in_p.global);
    let rhythmic = out_p.global.beat_confidence >= 0.16
        && in_p.global.beat_confidence >= 0.16
        && out_p.bars.len() >= 2
        && in_p.bars.len() >= 2;
    let tempo_ratio = if rhythmic {
        match_tempo_ratio(out_p.global.bpm, in_p.global.bpm)
    } else {
        None
    };

    // Detect the exact bar where Track A's drums/beat stop (so we exit BEFORE
    // drumless talking skits / soft ambient outros like "Runnin"!).
    let (last_drum_idx, drum_end_ms, has_drum_drop_outro) =
        detect_drum_end_bar(&out_p.bars, out_p.active_edge_ms, earliest_exit_ms);

    let can_alloc_extras = rss_under_budget();

    if let Some(ratio) = tempo_ratio {
        let beat_ms = (60_000.0 / out_p.global.bpm).round() as u32;
        let bar_ms = beat_ms * 4;

        // --- Measure Track A outro & Track B intro space FIRST so we can scale
        //     the blend up to 4–8 bars (up to 16 s!) whenever both tracks have room ---
        let out_max_rms = out_p.bars.iter().map(|b| b.rms).fold(0.01f32, f32::max);
        let earliest_bar_idx = out_p
            .bars
            .iter()
            .position(|b| b.start_ms >= earliest_exit_ms)
            .unwrap_or(0);
        let last_groove_idx = last_drum_idx.max(earliest_bar_idx);

        // Only trust `last_lyric_end_ms` when it occurs BEFORE the drums stop.
        let lyric_sweet_idx = last_lyric_end_ms
            .filter(|&ms| ms > 0 && ms <= drum_end_ms.saturating_add(400))
            .and_then(|ms| {
                let target_ms = ms.max(earliest_exit_ms);
                out_p
                    .bars
                    .iter()
                    .take(last_groove_idx + 1)
                    .position(|b| b.start_ms >= target_ms)
            });

        let last_vocal_idx = out_p.bars[..=last_groove_idx]
            .iter()
            .rposition(|b| b.vocal_score >= 0.34);

        let natural_clean_start = match lyric_sweet_idx {
            Some(idx) => idx.max(earliest_bar_idx),
            None => match last_vocal_idx {
                Some(vi) => (vi + 1).max(earliest_bar_idx),
                None => earliest_bar_idx,
            },
        };
        let natural_out_bars = if natural_clean_start <= last_groove_idx {
            last_groove_idx - natural_clean_start + 1
        } else {
            0
        };

        let in_max_rms = in_p.bars.iter().map(|b| b.rms).fold(0.01f32, f32::max);
        let entry_idx = in_p
            .bars
            .iter()
            .position(|b| b.rms >= in_max_rms * 0.22 && b.start_ms <= 16_000)
            .unwrap_or(0);
        let first_in_vocal_idx = in_p.bars[entry_idx..]
            .iter()
            .position(|b| b.vocal_score >= 0.34)
            .map(|rel| entry_idx + rel);
        let in_clean_intro_bars = match first_in_vocal_idx {
            Some(vi) => vi.saturating_sub(entry_idx),
            None => in_p.bars.len().saturating_sub(entry_idx),
        };

        // Adaptive bar count: stretch up to 8 bars (12–16 s!) when harmonically
        // matched with clean instrumental outro & intro, 4 bars (7–11 s) standard,
        // or 2–4 bars (4.5–9 s) for non-harmonic transitions.
        let target_bars: usize = if harmonic {
            if natural_out_bars >= 6 && in_clean_intro_bars >= 6 && bar_ms * 8 <= 16_500 {
                8
            } else if bar_ms * 4 <= 14_500 {
                4
            } else {
                2
            }
        } else if natural_out_bars >= 4 && in_clean_intro_bars >= 4 && bar_ms * 4 <= 9_500 {
            4
        } else {
            2
        };
        let overlap_ms = ((target_bars as u32) * bar_ms)
            .clamp(4_000, 16_000)
            .min((drum_end_ms / 2) as u32)
            .max(bar_ms.min(2_500));

        let clean_start_idx = if has_drum_drop_outro {
            let drum_exit = last_groove_idx
                .saturating_sub(target_bars.saturating_sub(1))
                .max(earliest_bar_idx);
            match lyric_sweet_idx {
                Some(idx) if idx <= last_groove_idx => idx.min(drum_exit).max(earliest_bar_idx),
                _ => drum_exit,
            }
        } else {
            match lyric_sweet_idx {
                Some(idx) => idx.max(earliest_bar_idx),
                None => match last_vocal_idx {
                    Some(vi) => (vi + 1).max(earliest_bar_idx),
                    None => last_groove_idx
                        .saturating_sub(target_bars.saturating_sub(1))
                        .max(earliest_bar_idx),
                },
            }
        };
        let bars_after_vocal = if clean_start_idx <= last_groove_idx {
            last_groove_idx - clean_start_idx + 1
        } else {
            0
        };

        // --- Decide Seamless 1–2 Bar DJ Beat Looping (reuses same 1-bar i16 buffer = 0 extra RAM!) ---
        let mut loop_spec = LoopSpec::default();
        let exit_idx: usize;

        let max_loop_frames_out = outgoing
            .map(|(_, m)| u64::from(m.rate) * 4)
            .unwrap_or(176_400);
        let max_loop_frames_in = u64::from(in_meta.rate) * 4;

        if config.allow_looping && can_alloc_extras && bars_after_vocal < target_bars {
            let best_loop_bar = out_p.bars[earliest_bar_idx..=last_groove_idx]
                .iter()
                .enumerate()
                .rev()
                .take(6)
                .filter(|(_, b)| b.rms >= out_max_rms * 0.30 && b.len_frames <= max_loop_frames_out)
                .min_by(|(_, a), (_, b)| a.vocal_score.total_cmp(&b.vocal_score))
                .map(|(rel, _)| earliest_bar_idx + rel)
                .unwrap_or(last_groove_idx);
            let bar = out_p.bars[best_loop_bar];
            exit_idx = best_loop_bar;
            if bar.len_frames > 0 && bar.len_frames <= max_loop_frames_out {
                loop_spec = LoopSpec {
                    target: LoopTarget::Outgoing,
                    start_frame: bar.start_frame,
                    len_frames: bar.len_frames,
                    repeats: (target_bars as u8).clamp(2, 6),
                };
            }
        } else {
            let ideal_exit = last_groove_idx
                .saturating_sub(target_bars.saturating_sub(1))
                .max(earliest_bar_idx);
            exit_idx = clean_start_idx.min(ideal_exit).max(earliest_bar_idx);

            if config.allow_looping
                && can_alloc_extras
                && in_clean_intro_bars < target_bars
                && in_clean_intro_bars >= 1
            {
                let bar = in_p.bars[entry_idx];
                if bar.len_frames > 0 && bar.len_frames <= max_loop_frames_in {
                    loop_spec = LoopSpec {
                        target: LoopTarget::Incoming,
                        start_frame: bar.start_frame,
                        len_frames: bar.len_frames,
                        repeats: (target_bars.saturating_sub(in_clean_intro_bars) as u8)
                            .clamp(1, 5),
                    };
                }
            }
        }

        let exit_bar = out_p.bars[exit_idx];
        let entry_bar = in_p.bars[entry_idx];
        let incoming_start_frame = if loop_spec.target == LoopTarget::Incoming {
            loop_spec.start_frame.saturating_add(loop_spec.len_frames)
        } else {
            entry_bar.start_frame
        };

        let gain_match = if exit_bar.rms > 0.015 && entry_bar.rms > 0.015 {
            (exit_bar.rms / entry_bar.rms).clamp(0.65, 1.55)
        } else {
            1.0
        };

        // Hold Track B locked at `bpm_out` for the ENTIRE overlap, then glide back
        // imperceptibly solo over 12 beats (3 bars)!
        let (hold_ms, glide_ms) = if (ratio - 1.0).abs() > 0.003 {
            (overlap_ms, beat_ms * 12)
        } else {
            (0, 0)
        };

        let (out_curve, in_curve, out_echo_ms) = if harmonic {
            (EnvelopeKind::ThreeBandDj, EnvelopeKind::ThreeBandDj, 0)
        } else {
            let half_beat = (beat_ms / 2).clamp(160, 290);
            (
                EnvelopeKind::FilterSweep,
                EnvelopeKind::ThreeBandDj,
                if can_alloc_extras { half_beat } else { 0 },
            )
        };

        TransitionPlan {
            effective_mode: TransitionMode::SmartMix,
            trigger_at_ms: exit_bar.start_ms,
            out_curve,
            out_ms: overlap_ms,
            in_curve,
            in_delay_ms: 0,
            in_ms: overlap_ms,
            incoming_start_frame,
            incoming_start_rate: if glide_ms > 0 { ratio } else { 1.0 },
            rate_hold_ms: hold_ms,
            rate_glide_ms: glide_ms,
            incoming_gain_start: gain_match,
            out_echo_ms,
            loop_spec,
            bpm_out: out_p.global.bpm,
            bpm_in: in_p.global.bpm,
            harmonic_match: harmonic,
            drum_end_ms,
        }
    } else {
        // Tempos incompatible (> ±16% even after octave folding) or beatless track:
        // Adaptively extend blend duration (5.5–9.0 s when Track B has a clean
        // low-vocal intro and harmonic compatibility, 4.5–6.0 s otherwise) so the
        // two tracks weave together naturally without rushing!
        let _ = auto_dur_ms;
        let in_head_frame = incoming
            .map(|(p, m)| scan_head_frame(p, m.rate, m.channels, m.frames, 4_000, 0.002))
            .unwrap_or(0);

        let anchor_end_ms = if has_drum_drop_outro {
            drum_end_ms
        } else {
            out_p.active_edge_ms
        };
        let in_first_vocal_ms = in_p
            .bars
            .iter()
            .find(|b| b.vocal_score >= 0.34)
            .map(|b| b.start_ms)
            .unwrap_or(10_000);
        let base_wash_ms: u32 = if harmonic && in_first_vocal_ms >= 6_500 {
            8_000
        } else if in_first_vocal_ms >= 5_000 {
            6_500
        } else {
            5_000
        };
        let max_room_ms = anchor_end_ms
            .saturating_sub(earliest_exit_ms)
            .min(anchor_end_ms / 3) as u32;
        let wash_ms = base_wash_ms.min(max_room_ms.max(2_500)).max(2_000);
        let ideal_trigger = if has_drum_drop_outro {
            drum_end_ms
                .saturating_sub(u64::from(wash_ms))
                .max(earliest_exit_ms)
        } else {
            last_lyric_end_ms
                .filter(|&ms| {
                    ms >= earliest_exit_ms && ms.saturating_add(u64::from(wash_ms)) <= anchor_end_ms
                })
                .unwrap_or_else(|| anchor_end_ms.saturating_sub(u64::from(wash_ms)))
                .max(earliest_exit_ms)
        };
        let trigger_at_ms = out_p
            .bars
            .iter()
            .filter(|b| b.start_ms >= earliest_exit_ms && b.start_ms <= anchor_end_ms)
            .map(|b| b.start_ms)
            .min_by_key(|&ms| ms.abs_diff(ideal_trigger))
            .unwrap_or(ideal_trigger);
        let half_beat = if out_p.global.bpm >= 50.0 {
            ((30_000.0 / out_p.global.bpm).round() as u32).clamp(160, 290)
        } else {
            230
        };
        let gain_match =
            compute_boundary_gain_match(outgoing, incoming, anchor_end_ms, in_head_frame);

        TransitionPlan {
            effective_mode: TransitionMode::SmartMix,
            trigger_at_ms,
            out_curve: EnvelopeKind::FilterSweep,
            out_ms: wash_ms,
            in_curve: EnvelopeKind::FilterSweep,
            in_delay_ms: 0,
            in_ms: wash_ms,
            incoming_start_frame: in_head_frame,
            incoming_start_rate: 1.0,
            rate_hold_ms: 0,
            rate_glide_ms: 0,
            incoming_gain_start: gain_match,
            out_echo_ms: if can_alloc_extras { half_beat } else { 0 },
            loop_spec: LoopSpec::default(),
            bpm_out: out_p.global.bpm,
            bpm_in: in_p.global.bpm,
            harmonic_match: harmonic,
            drum_end_ms,
        }
    }
}

/// Detect the last bar where drums/beat are still active, returning
/// `(last_drum_idx, drum_end_ms, has_drum_drop_outro)`.
///
/// If drums drop below 35% of the outro's robust drum level for ≥ 2 trailing
/// bars (a classic talking skit / ambient outro like 21 Savage's "Runnin"),
/// `has_drum_drop_outro` is `true` and `drum_end_ms` marks the exact end of
/// the last drum bar (clamped so we never exit earlier than `earliest_exit_ms`).
fn detect_drum_end_bar(
    bars: &[BarInfo],
    active_edge_ms: u64,
    earliest_exit_ms: u64,
) -> (usize, u64, bool) {
    if bars.is_empty() {
        return (0, active_edge_ms, false);
    }
    let mut scores: Vec<f32> = bars.iter().map(|b| b.drum_score).collect();
    scores.sort_by(|a, b| a.total_cmp(b));
    // 75th percentile avoids a single loud cymbal/snare spike skewing the threshold.
    let ref_drum = scores[(scores.len() * 3 / 4).min(scores.len() - 1)];
    if ref_drum < 0.03 {
        // Beatless / ambient track: no drum drop to detect.
        return (bars.len() - 1, active_edge_ms, false);
    }
    let drum_thresh = ref_drum * 0.36;
    let last_drum_idx = bars
        .iter()
        .rposition(|b| b.drum_score >= drum_thresh)
        .unwrap_or(bars.len() - 1);
    let trailing_drumless = bars.len().saturating_sub(1).saturating_sub(last_drum_idx);
    let bar_end_ms = bars[last_drum_idx]
        .start_ms
        .saturating_add(
            bars.get(last_drum_idx + 1)
                .map(|n| n.start_ms.saturating_sub(bars[last_drum_idx].start_ms))
                .unwrap_or(2_000),
        )
        .min(active_edge_ms);

    // Only treat as a drum-drop outro when ≥ 2 bars (~4+ s) of drumless talking/pad
    // follow the beat AND the drum end falls within our 30 s early-exit window.
    let has_drop = trailing_drumless >= 2 && bar_end_ms >= earliest_exit_ms.saturating_add(1_500);
    if has_drop {
        (last_drum_idx, bar_end_ms, true)
    } else {
        (bars.len() - 1, active_edge_ms, false)
    }
}

// ---------------------------------------------------------------------------
// Seamless Compact `i16` Beat Loop Segment (≤ 4 s, 15 ms equal-power seam)
// ---------------------------------------------------------------------------

/// Compact `i16` 1–2 bar groove segment loaded directly from disk for DJ beat
/// looping. Applies a 15 ms equal-power crossfade across the loop wrap boundary
/// so repeats are 100% click-free, then drops immediately once repeats finish.
pub struct LoopBuffer {
    pcm: Vec<i16>,
    channels: usize,
    frames: usize,
    xfade_frames: usize,
    frame_pos: usize,
    ch_pos: usize,
    repeats_left: u8,
}

impl LoopBuffer {
    /// Load `[start_frame, start_frame + len_frames)` from `path` in compact `i16`.
    /// Capped strictly at 4.0 seconds (`≤ 705 KB` stereo at 44.1 kHz).
    pub fn load(path: &Path, meta: &PcmMeta, spec: LoopSpec) -> Option<Self> {
        if !spec.is_active() || !rss_under_budget() {
            return None;
        }
        let max_frames = u64::from(meta.rate.max(1)) * 4;
        let len = spec.len_frames.min(max_frames);
        if len < u64::from(meta.rate) / 4 {
            return None;
        }
        let mut file = std::fs::File::open(path).ok()?;
        let pcm = pcm_cache::read_at(&mut file, meta.channels, spec.start_frame, len).ok()?;
        let channels = usize::from(meta.channels.max(1));
        let frames = pcm.len() / channels;
        let xfade_frames = ((meta.rate as usize) * 15 / 1000).min(frames / 8).max(16);
        if frames < xfade_frames * 4 {
            return None;
        }
        Some(Self {
            pcm,
            channels,
            frames,
            xfade_frames,
            frame_pos: 0,
            ch_pos: 0,
            repeats_left: spec.repeats,
        })
    }

    #[cfg(test)]
    fn from_i16(pcm: Vec<i16>, channels: usize, rate: u32, repeats: u8) -> Self {
        let frames = pcm.len() / channels.max(1);
        let xfade_frames = ((rate as usize) * 15 / 1000).min(frames / 8).max(4);
        Self {
            pcm,
            channels: channels.max(1),
            frames,
            xfade_frames,
            frame_pos: 0,
            ch_pos: 0,
            repeats_left: repeats,
        }
    }

    /// Yield the next `f32` sample with 15 ms equal-power crossfade across the
    /// wrap seam. Returns `None` once all repeats have finished.
    pub fn next_sample(&mut self) -> Option<f32> {
        if self.repeats_left == 0 || self.frames == 0 {
            return None;
        }
        let c = self.ch_pos;
        let f = self.frame_pos;
        let s = self.pcm[f * self.channels + c] as f32 / 32768.0;

        // Equal-power crossfade over the last `xfade_frames` into frame `0..xfade_frames`
        // when another repeat follows (seamless, zero click!).
        let seam_start = self.frames - self.xfade_frames;
        let out = if self.repeats_left > 1 && f >= seam_start {
            let k = f - seam_start;
            let t = k as f32 / self.xfade_frames as f32;
            let head = self.pcm[k * self.channels + c] as f32 / 32768.0;
            s * (t * FRAC_PI_2).cos() + head * (t * FRAC_PI_2).sin()
        } else {
            s
        };

        self.ch_pos += 1;
        if self.ch_pos >= self.channels {
            self.ch_pos = 0;
            self.frame_pos += 1;
            if self.frame_pos >= self.frames {
                self.repeats_left -= 1;
                // Next repeat starts right after the crossfaded head frames so phase stays continuous!
                self.frame_pos = if self.repeats_left > 0 {
                    self.xfade_frames
                } else {
                    0
                };
            }
        }
        Some(out)
    }
}

// ---------------------------------------------------------------------------
// Pitch-Preserving WSOLA Time-Stretcher (≤ 32 KB transient, dropped at 1.0×)
// ---------------------------------------------------------------------------

/// Lightweight streaming WSOLA (Waveform Similarity Overlap-Add) time-stretcher.
/// Changes tempo by `rate` (`0.84..=1.16`) while preserving exact musical pitch/key!
/// Total memory footprint: ~32 KB stereo ring, allocated lazily and dropped to
/// `None` the moment the tempo glide finishes.
struct WsolaStretcher {
    channels: usize,
    win_frames: usize, // ~40 ms Hann grain
    hop_out: usize,    // 50% overlap synthesis hop (~20 ms)
    search_rad: usize, // ±5 ms similarity search radius
    in_buf: Vec<f32>,  // interleaved input sliding window
    in_frames: usize,
    out_ola: Vec<f32>, // 2 * hop_out overlap-add buffer
    out_read_frame: usize,
    out_valid_frames: usize,
    out_ch: usize,
    ana_pos: f64,
    last_best_off: usize,
    prev_tail_ref: Vec<f32>, // mono reference for similarity matching
    eof: bool,
}

impl WsolaStretcher {
    fn new(rate: u32, channels: usize) -> Self {
        let ch = channels.clamp(1, MAX_DSP_CHANNELS);
        let win_frames = ((rate as usize) * 40 / 1000).clamp(256, 2048) & !1;
        let hop_out = win_frames / 2;
        let search_rad = ((rate as usize) * 5 / 1000).clamp(32, hop_out / 2);
        Self {
            channels: ch,
            win_frames,
            hop_out,
            search_rad,
            in_buf: Vec::with_capacity((win_frames * 3 + search_rad * 2) * ch),
            in_frames: 0,
            out_ola: vec![0.0; win_frames * ch],
            out_read_frame: 0,
            out_valid_frames: 0,
            out_ch: 0,
            ana_pos: 0.0,
            last_best_off: 0,
            prev_tail_ref: vec![0.0; hop_out],
            eof: false,
        }
    }

    fn ensure_input<F>(&mut self, need_frames: usize, pull: &mut F)
    where
        F: FnMut() -> Option<f32>,
    {
        while self.in_frames < need_frames && !self.eof {
            for _ in 0..self.channels {
                match pull() {
                    Some(v) => self.in_buf.push(v),
                    None => {
                        self.eof = true;
                        break;
                    }
                }
            }
            if !self.eof {
                self.in_frames += 1;
            }
        }
    }

    fn synthesize_hop<F>(&mut self, cur_rate: f64, pull: &mut F) -> bool
    where
        F: FnMut() -> Option<f32>,
    {
        let nom = self.ana_pos.round() as usize;
        let need = nom + self.win_frames + self.search_rad + 2;
        self.ensure_input(need, pull);
        if self.in_frames < nom + self.win_frames {
            return false;
        }

        // Waveform similarity search within ±search_rad around `nom` (stride 4 for speed).
        let lo = nom.saturating_sub(self.search_rad);
        let hi = (nom + self.search_rad).min(self.in_frames.saturating_sub(self.win_frames));
        let mut best_off = nom.clamp(lo, hi);
        let mut best_corr = f32::NEG_INFINITY;
        let ch = self.channels;
        let ref_len = self.hop_out.min(self.prev_tail_ref.len());
        let mut cand = lo;
        while cand <= hi {
            let mut dot = 0.0f32;
            let mut i = 0usize;
            while i < ref_len {
                let s = self.in_buf[(cand + i) * ch];
                dot += s * self.prev_tail_ref[i];
                i += 4;
            }
            if dot > best_corr {
                best_corr = dot;
                best_off = cand;
            }
            cand += 2;
        }

        // Overlap-add Hann-windowed grain into `out_ola`.
        // First shift second half of `out_ola` into first half and zero second half.
        let half_samples = self.hop_out * ch;
        self.out_ola.copy_within(half_samples..half_samples * 2, 0);
        for s in &mut self.out_ola[half_samples..half_samples * 2] {
            *s = 0.0;
        }

        let inv_win = 2.0 * PI / (self.win_frames as f32);
        for f in 0..self.win_frames {
            let w = 0.5 * (1.0 - (f as f32 * inv_win).cos());
            let src_base = (best_off + f) * ch;
            let dst_base = f * ch;
            for c in 0..ch {
                self.out_ola[dst_base + c] += self.in_buf[src_base + c] * w;
            }
        }

        // Save natural continuation after this grain as the similarity target for next hop.
        let ref_start = (best_off + self.hop_out).min(self.in_frames.saturating_sub(ref_len));
        for i in 0..ref_len {
            self.prev_tail_ref[i] = self.in_buf[(ref_start + i) * ch];
        }

        // Advance analysis cursor by `hop_out * cur_rate` and trim consumed input prefix.
        self.last_best_off = best_off;
        self.ana_pos += self.hop_out as f64 * cur_rate;
        let trim_frames = (self.ana_pos as usize)
            .min(self.last_best_off)
            .saturating_sub(self.search_rad + 4);
        if trim_frames > self.hop_out {
            let drop_n = trim_frames.min(self.in_frames);
            self.in_buf.drain(0..drop_n * ch);
            self.in_frames -= drop_n;
            self.ana_pos -= drop_n as f64;
            self.last_best_off = self.last_best_off.saturating_sub(drop_n);
        }

        self.out_read_frame = 0;
        self.out_valid_frames = self.hop_out;
        self.out_ch = 0;
        true
    }

    fn next_sample<F>(&mut self, cur_rate: f64, pull: &mut F) -> Option<f32>
    where
        F: FnMut() -> Option<f32>,
    {
        if self.out_read_frame >= self.out_valid_frames && !self.synthesize_hop(cur_rate, pull) {
            return None;
        }
        let sample = self.out_ola[self.out_read_frame * self.channels + self.out_ch];
        self.out_ch += 1;
        if self.out_ch >= self.channels {
            self.out_ch = 0;
            self.out_read_frame += 1;
        }
        Some(sample)
    }

    /// Phase-exact WSOLA exit drain:
    /// 1. Emit any unread samples in the first half of `out_ola` (`out_read_frame..hop_out`).
    /// 2. Complete the second half (`hop_out..win_frames`) by summing the falling Hann tail
    ///    in `out_ola` with the complementary rising Hann half-window of `in_buf` at the
    ///    exact aligned offset `last_best_off + hop_out + f` (`w + (1 - w) == 1.0`, zero phase jump!).
    /// 3. Emit all remaining buffered frames `last_best_off + win_frames .. in_frames` straight
    ///    into direct `inner` playback so zero audio is ever lost or clicked.
    fn into_drain_tail(self) -> std::collections::VecDeque<f32> {
        let ch = self.channels;
        let mut tail = std::collections::VecDeque::new();
        // 1. Finish any unread samples in the current synthesized hop.
        for f in self.out_read_frame..self.out_valid_frames {
            for c in 0..ch {
                if f == self.out_read_frame && c < self.out_ch {
                    continue;
                }
                tail.push_back(self.out_ola[f * ch + c]);
            }
        }
        // 2. Complete the falling Hann half-window with exact phase-aligned `in_buf`!
        let inv_win = 2.0 * PI / (self.win_frames as f32);
        let cont_base = self.last_best_off + self.hop_out;
        for f in 0..self.hop_out {
            // In `synthesize_hop`, `out_ola[hop_out + f]` holds `in_buf[cont_base + f] * w_fall`
            // where `w_fall = 0.5 * (1 - cos(2*pi*(hop_out + f)/win))`.
            // Adding `in_buf[cont_base + f] * (1 - w_fall)` reconstructs the EXACT untouched sample!
            let w_fall = 0.5 * (1.0 - ((self.hop_out + f) as f32 * inv_win).cos());
            let w_rise = 1.0 - w_fall;
            let src_f = cont_base + f;
            for c in 0..ch {
                let s_ola = self.out_ola[(self.hop_out + f) * ch + c];
                let s_raw = if src_f < self.in_frames {
                    self.in_buf[src_f * ch + c]
                } else {
                    0.0
                };
                tail.push_back(s_ola + s_raw * w_rise);
            }
        }
        // 3. Emit every remaining buffered input frame verbatim.
        let tail_start = (self.last_best_off + self.win_frames).min(self.in_frames);
        for f in tail_start..self.in_frames {
            for c in 0..ch {
                tail.push_back(self.in_buf[f * ch + c]);
            }
        }
        tail
    }
}
// ---------------------------------------------------------------------------

/// Lock-free handle shared between `NativeEngine` and a live [`TransitionSource`]
/// so an already-playing deck can arm fade-out / 3-band EQ / echo wash in place.
#[derive(Debug, Default)]
pub struct FadeControl {
    curve: AtomicU8,
    duration_ms: AtomicU32,
    echo_ms: AtomicU32,
    /// Set once a fade-out completes so any trailing progressive chunklets
    /// queued behind the finished one terminate immediately instead of restarting.
    completed: AtomicBool,
}

impl FadeControl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn arm_fade_out(&self, curve: EnvelopeKind, duration_ms: u32) {
        self.arm_fade_out_with_echo(curve, duration_ms, 0);
    }

    pub fn arm_fade_out_with_echo(&self, curve: EnvelopeKind, duration_ms: u32, echo_ms: u32) {
        self.completed.store(false, Ordering::Relaxed);
        self.duration_ms.store(duration_ms, Ordering::Relaxed);
        self.echo_ms.store(echo_ms, Ordering::Relaxed);
        self.curve.store(curve as u8, Ordering::Release);
    }

    fn mark_completed(&self) {
        self.completed.store(true, Ordering::Release);
    }

    fn is_completed(&self) -> bool {
        self.completed.load(Ordering::Acquire)
    }

    fn poll_armed(&self) -> Option<(EnvelopeKind, u32, u32)> {
        let raw = self.curve.load(Ordering::Acquire);
        if raw == EnvelopeKind::None as u8 {
            return None;
        }
        Some((
            EnvelopeKind::from_u8(raw),
            self.duration_ms.load(Ordering::Relaxed),
            self.echo_ms.load(Ordering::Relaxed),
        ))
    }
}

/// Per-channel 1-pole low-pass filter state (stack-allocated, zero heap).
struct OnePoleLp {
    z: [f32; MAX_DSP_CHANNELS],
}

impl OnePoleLp {
    fn new() -> Self {
        Self {
            z: [0.0; MAX_DSP_CHANNELS],
        }
    }

    #[inline]
    fn process(&mut self, ch: usize, x: f32, fc_hz: f32, sample_rate: f32) -> f32 {
        let idx = ch.min(MAX_DSP_CHANNELS - 1);
        let rc = 1.0 / (2.0 * PI * fc_hz.max(40.0));
        let dt = 1.0 / sample_rate.max(1.0);
        let alpha = (dt / (rc + dt)).clamp(0.0001, 1.0);
        let y = self.z[idx] + alpha * (x - self.z[idx]);
        self.z[idx] = y;
        y
    }
}

/// Stack-only 3-band DJ crossover (`Low < 200 Hz`, `Mid 200–3200 Hz`, `High > 3200 Hz`).
struct ThreeBandXover {
    lp_lo: OnePoleLp,
    lp_hi: OnePoleLp,
}

impl ThreeBandXover {
    fn new() -> Self {
        Self {
            lp_lo: OnePoleLp::new(),
            lp_hi: OnePoleLp::new(),
        }
    }

    #[inline]
    fn split(&mut self, ch: usize, x: f32, rate: f32) -> (f32, f32, f32) {
        let low = self.lp_lo.process(ch, x, 200.0, rate);
        let lo_mid = self.lp_hi.process(ch, x, 3_200.0, rate);
        let mid = lo_mid - low;
        let high = x - lo_mid;
        (low, mid, high)
    }
}

/// Compact 1/2-beat DJ echo-out feedback delay ring (≤ 300 ms, ≤ 105 KB stereo),
/// with warm 1800 Hz low-pass damping inside the feedback loop so the tail
/// dissolves like studio reverb instead of harsh metallic slapback.
struct EchoOut {
    ring: Vec<f32>,
    pos: usize,
    feedback: f32,
    damp_lp: OnePoleLp,
    rate: f32,
    channels: usize,
    ch_pos: usize,
}

impl EchoOut {
    fn new(rate: u32, channels: u16, delay_ms: u32) -> Self {
        let delay_ms = delay_ms.clamp(120, 300);
        let ch = channels.max(1);
        let samples = ((u64::from(delay_ms) * u64::from(rate) / 1000).saturating_mul(u64::from(ch))
            as usize)
            .max(64);
        Self {
            ring: vec![0.0; samples],
            pos: 0,
            feedback: 0.34,
            damp_lp: OnePoleLp::new(),
            rate: rate.max(1) as f32,
            channels: usize::from(ch),
            ch_pos: 0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32, wet_send: f32) -> f32 {
        let ch = self.ch_pos;
        self.ch_pos = (self.ch_pos + 1) % self.channels;
        let delayed = self.ring[self.pos];
        // Warm low-pass damping at 1800 Hz inside the feedback loop.
        let damped = self.damp_lp.process(ch, delayed, 1_800.0, self.rate);
        self.ring[self.pos] = (x * wet_send + damped * self.feedback).clamp(-1.0, 1.0);
        self.pos += 1;
        if self.pos >= self.ring.len() {
            self.pos = 0;
        }
        soft_limit(x + damped * 0.26)
    }
}

/// Transparent soft-knee mastering limiter: 1:1 linear below `0.85`, smooth
/// `tanh` knee approaching `0.98` above `0.85` so two hot mastered tracks
/// overlapping never produce harsh digital clipping distortion.
#[inline]
pub fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.85;
    const HEADROOM: f32 = 0.13;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let excess = (ax - KNEE) / HEADROOM;
        x.signum() * (KNEE + HEADROOM * excess.tanh())
    }
}

#[inline]
pub fn fade_in_gain(curve: EnvelopeKind, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match curve {
        EnvelopeKind::None => 1.0,
        EnvelopeKind::Linear => t,
        EnvelopeKind::EqualPower | EnvelopeKind::FilterSweep | EnvelopeKind::ThreeBandDj => {
            (t * FRAC_PI_2).sin()
        }
        EnvelopeKind::Cosine => 0.5 * (1.0 - (t * PI).cos()),
    }
}

#[inline]
pub fn fade_out_gain(curve: EnvelopeKind, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match curve {
        EnvelopeKind::None => 1.0,
        EnvelopeKind::Linear => 1.0 - t,
        EnvelopeKind::EqualPower | EnvelopeKind::FilterSweep | EnvelopeKind::ThreeBandDj => {
            (t * FRAC_PI_2).cos().max(0.0)
        }
        EnvelopeKind::Cosine => 0.5 * (1.0 + (t * PI).cos()),
    }
}

/// 3-band DJ incoming gains `(low, mid, high)`:
/// - Highs blend in smoothly first (`0.00..0.55`)
/// - Mids open steadily (`0.25..0.78`) to avoid vocal clash
/// - Lows swap crisply right across the midpoint downbeat (`0.44..0.56`)
#[inline]
pub fn dj_3band_in_gains(t: f32) -> (f32, f32, f32) {
    let t = t.clamp(0.0, 1.0);
    let hi = fade_in_gain(EnvelopeKind::Cosine, (t / 0.55).clamp(0.0, 1.0));
    let mid = fade_in_gain(EnvelopeKind::Cosine, ((t - 0.25) / 0.53).clamp(0.0, 1.0));
    let lo = (((t - 0.44) / 0.12).clamp(0.0, 1.0) * FRAC_PI_2).sin();
    (lo, mid, hi)
}

/// 3-band DJ outgoing gains `(low, mid, high)`:
/// - Lows drop crisply right at the midpoint downbeat (`0.44..0.56`)
/// - Mids clear out (`0.22..0.75`)
/// - Highs float away last (`0.45..1.00`)
#[inline]
pub fn dj_3band_out_gains(t: f32) -> (f32, f32, f32) {
    let t = t.clamp(0.0, 1.0);
    let lo = (((t - 0.44) / 0.12).clamp(0.0, 1.0) * FRAC_PI_2)
        .cos()
        .max(0.0);
    let mid = fade_out_gain(EnvelopeKind::Cosine, ((t - 0.22) / 0.53).clamp(0.0, 1.0));
    let hi = fade_out_gain(EnvelopeKind::Cosine, ((t - 0.45) / 0.55).clamp(0.0, 1.0));
    (lo, mid, hi)
}

#[inline]
fn sweep_cutoff_hz(f0: f32, f1: f32, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    f0 * (f1 / f0).powf(t)
}

/// Zero-steady-state-RAM streaming DSP wrapper around any `rodio::Source<Item = f32>`.
/// Handles pre-delay silence, 1–2 bar incoming/outgoing beat loops, pitch-preserving
/// WSOLA tempo gliding, RMS loudness-match gliding, 3-band DJ EQ, high-pass wash-out,
/// and 1/2-beat DJ echo tail.
pub struct TransitionSource<S> {
    inner: S,
    rate: u32,
    channels: u16,
    ch_cursor: usize,
    // Incoming pre-delay + envelope + loudness-match glide
    delay_samples_left: u64,
    in_curve: EnvelopeKind,
    in_total_samples: u64,
    in_pos: u64,
    in_gain_start: f32,
    in_gain_total_samples: u64,
    in_gain_pos: u64,
    // Optional incoming 1–2 bar beat loop (played BEFORE `inner`, dropped immediately after!)
    in_loop: Option<LoopBuffer>,
    // Optional outgoing 1–2 bar beat loop (replaces `inner` during outgoing fade, dropped on end!)
    out_loop: Option<LoopBuffer>,
    // Optional pitch-preserving WSOLA time-stretcher (holds locked during overlap,
    // glides smoothly to 1.0× solo, then drains into `wsola_tail` with zero skip!)
    start_rate: f32,
    rate_hold_samples: u64,
    rate_glide_samples: u64,
    rate_sample_pos: u64,
    wsola: Option<WsolaStretcher>,
    wsola_tail: std::collections::VecDeque<f32>,
    // Dynamically armed fade-out + optional echo tail
    control: Arc<FadeControl>,
    out_active: Option<(EnvelopeKind, u64, u64)>, // (curve, pos, total)
    out_echo: Option<EchoOut>,
    echo_tail_left: u64,
    finished: bool,
    lp: OnePoleLp,
    xover: ThreeBandXover,
}

impl<S> TransitionSource<S>
where
    S: rodio::Source<Item = f32>,
{
    pub fn passthrough(inner: S, control: Arc<FadeControl>) -> Self {
        let rate = inner.sample_rate().get();
        let channels = inner.channels().get();
        Self {
            inner,
            rate,
            channels,
            ch_cursor: 0,
            delay_samples_left: 0,
            in_curve: EnvelopeKind::None,
            in_total_samples: 0,
            in_pos: 0,
            in_gain_start: 1.0,
            in_gain_total_samples: 0,
            in_gain_pos: 0,
            in_loop: None,
            out_loop: None,
            start_rate: 1.0,
            rate_hold_samples: 0,
            rate_glide_samples: 0,
            rate_sample_pos: 0,
            wsola: None,
            wsola_tail: std::collections::VecDeque::new(),
            control,
            out_active: None,
            out_echo: None,
            echo_tail_left: 0,
            finished: false,
            lp: OnePoleLp::new(),
            xover: ThreeBandXover::new(),
        }
    }

    pub fn incoming(
        inner: S,
        plan: TransitionPlan,
        control: Arc<FadeControl>,
        in_loop: Option<LoopBuffer>,
    ) -> Self {
        let rate = inner.sample_rate().get();
        let channels = inner.channels().get();
        let ms_to_samples = |ms: u32| -> u64 {
            (u64::from(ms) * u64::from(rate) / 1000).saturating_mul(u64::from(channels))
        };
        let use_wsola = plan.rate_glide_ms > 0
            && (plan.incoming_start_rate - 1.0).abs() > 0.003
            && usize::from(channels) <= MAX_DSP_CHANNELS;
        let hold_samples = if use_wsola {
            ms_to_samples(plan.rate_hold_ms)
        } else {
            0
        };
        let glide_samples = if use_wsola {
            ms_to_samples(plan.rate_glide_ms)
        } else {
            0
        };
        let in_samples = ms_to_samples(plan.in_ms);
        let gain_samples = if (plan.incoming_gain_start - 1.0).abs() > 0.01 {
            (in_samples * 3 / 2).max(ms_to_samples(2_000))
        } else {
            0
        };
        Self {
            inner,
            rate,
            channels,
            ch_cursor: 0,
            delay_samples_left: ms_to_samples(plan.in_delay_ms),
            in_curve: plan.in_curve,
            in_total_samples: in_samples,
            in_pos: 0,
            in_gain_start: plan.incoming_gain_start.clamp(0.60, 1.60),
            in_gain_total_samples: gain_samples,
            in_gain_pos: 0,
            in_loop,
            out_loop: None,
            start_rate: plan.incoming_start_rate.clamp(0.84, 1.16),
            rate_hold_samples: hold_samples,
            rate_glide_samples: glide_samples,
            rate_sample_pos: 0,
            wsola: use_wsola.then(|| WsolaStretcher::new(rate, usize::from(channels))),
            wsola_tail: std::collections::VecDeque::new(),
            control,
            out_active: None,
            out_echo: None,
            echo_tail_left: 0,
            finished: false,
            lp: OnePoleLp::new(),
            xover: ThreeBandXover::new(),
        }
    }

    /// Attach an outgoing 1–2 bar beat loop right as Track A enters fade-out.
    pub fn attach_outgoing_loop(&mut self, loop_buf: LoopBuffer) {
        self.out_loop = Some(loop_buf);
    }

    /// Pull the next raw sample from: outgoing loop (if attached), incoming loop
    /// (until finished, then dropped immediately!), or `inner`, routed through
    /// pitch-preserving WSOLA while tempo-gliding (dropped once rate hits `1.0×`).
    fn next_raw_sample(&mut self) -> Option<f32> {
        if let Some(ref mut lp) = self.out_loop {
            if let Some(s) = lp.next_sample() {
                return Some(s);
            }
            self.out_loop = None;
            return None;
        }

        // First drain any crossfaded WSOLA exit tail so zero samples are ever lost!
        if let Some(s) = self.wsola_tail.pop_front() {
            return Some(s);
        }

        // If WSOLA is active: HOLD locked at `start_rate` across `rate_hold_samples`
        // (the entire overlap!), then smoothly glide back to 1.0× over `rate_glide_samples`.
        if let Some(mut wsola) = self.wsola.take() {
            let total_wsola = self
                .rate_hold_samples
                .saturating_add(self.rate_glide_samples);
            if self.rate_sample_pos < total_wsola {
                let cur_rate = if self.rate_sample_pos < self.rate_hold_samples {
                    f64::from(self.start_rate)
                } else {
                    let gpos = self.rate_sample_pos - self.rate_hold_samples;
                    let t = gpos as f64 / self.rate_glide_samples.max(1) as f64;
                    // Smooth cosine ease back to 1.0× so the pitch/tempo glide is imperceptible!
                    let eased = 0.5 * (1.0 - (t * std::f64::consts::PI).cos());
                    f64::from(self.start_rate) + (1.0 - f64::from(self.start_rate)) * eased
                };
                self.rate_sample_pos += 1;
                let in_loop = &mut self.in_loop;
                let inner = &mut self.inner;
                let mut pull = || -> Option<f32> {
                    if let Some(ref mut lp) = in_loop {
                        if let Some(s) = lp.next_sample() {
                            return Some(s);
                        }
                        *in_loop = None;
                    }
                    inner.next()
                };
                let sample = wsola.next_sample(cur_rate, &mut pull);
                self.wsola = Some(wsola);
                return sample;
            }
            // Glide finished -> flush remaining buffered frames cleanly with a 20 ms
            // crossfade so there is ZERO 70 ms jump or click, then drop WSOLA!
            self.wsola_tail = wsola.into_drain_tail();
            if let Some(s) = self.wsola_tail.pop_front() {
                return Some(s);
            }
        }

        if let Some(ref mut lp) = self.in_loop {
            if let Some(s) = lp.next_sample() {
                return Some(s);
            }
            // Intro loop finished -> drop `in_loop` immediately and seamlessly continue `inner`!
            self.in_loop = None;
        }
        self.inner.next()
    }
}

impl<S> Iterator for TransitionSource<S>
where
    S: rodio::Source<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.finished || self.control.is_completed() {
            self.finished = true;
            return None;
        }
        if self.delay_samples_left > 0 {
            self.delay_samples_left -= 1;
            return Some(0.0);
        }

        // Drain any remaining 1/2-beat echo tail after Track A's dry fade completes.
        if self.echo_tail_left > 0 {
            self.echo_tail_left -= 1;
            let out = if let Some(ref mut echo) = self.out_echo {
                echo.process(0.0, 0.0)
            } else {
                0.0
            };
            if self.echo_tail_left == 0 {
                self.out_echo = None;
                self.out_loop = None;
                self.finished = true;
                self.control.mark_completed();
            }
            return Some(out);
        }

        let mut sample = self.next_raw_sample()?;
        let ch = self.ch_cursor;
        self.ch_cursor = (self.ch_cursor + 1) % usize::from(self.channels.max(1));

        // 1. Incoming loudness-match glide (smoothly resolves to 1.0×).
        if self.in_gain_pos < self.in_gain_total_samples {
            let t = self.in_gain_pos as f32 / self.in_gain_total_samples.max(1) as f32;
            self.in_gain_pos += 1;
            let g = self.in_gain_start + (1.0 - self.in_gain_start) * t;
            sample *= g;
        }

        // 2. Incoming envelope (runs only for `in_total_samples`).
        if self.in_curve != EnvelopeKind::None && self.in_pos < self.in_total_samples {
            let t = self.in_pos as f32 / self.in_total_samples.max(1) as f32;
            self.in_pos += 1;
            match self.in_curve {
                EnvelopeKind::FilterSweep => {
                    // Crystal-clear Track B entry (NO underwater 350 Hz muffle!):
                    // keep highs/mids 100% transparent while gently tucking only sub-bass
                    // (< 140 Hz) during the first 40% so Track A's last kick clears first.
                    let sub = self.lp.process(ch, sample, 140.0, self.rate as f32);
                    let rest = sample - sub;
                    let sub_g = ((t - 0.15) / 0.35).clamp(0.0, 1.0);
                    sample = (rest + sub * sub_g) * fade_in_gain(EnvelopeKind::EqualPower, t);
                }
                EnvelopeKind::ThreeBandDj => {
                    let (low, mid, high) = self.xover.split(ch, sample, self.rate as f32);
                    let (lo_g, mid_g, hi_g) = dj_3band_in_gains(t);
                    sample = low * lo_g + mid * mid_g + high * hi_g;
                }
                _ => {
                    sample *= fade_in_gain(self.in_curve, t);
                }
            }
        }

        // 3. Check if engine armed a dynamic fade-out on this live deck.
        if self.out_active.is_none() {
            if let Some((curve, ms, echo_ms)) = self.control.poll_armed() {
                let total = (u64::from(ms) * u64::from(self.rate) / 1000)
                    .saturating_mul(u64::from(self.channels));
                if total == 0 {
                    self.finished = true;
                    return None;
                }
                if echo_ms > 0 {
                    self.out_echo = Some(EchoOut::new(self.rate, self.channels, echo_ms));
                }
                self.out_active = Some((curve, 0, total));
            }
        }

        if let Some((curve, ref mut pos, total)) = self.out_active {
            if *pos >= total {
                if let Some(ref echo) = self.out_echo {
                    // Let echo tail decay cleanly for ~1.5× delay length, then drop!
                    self.echo_tail_left = (echo.ring.len() as u64 * 3 / 2)
                        .min(u64::from(self.rate) * u64::from(self.channels));
                    return self.next();
                }
                self.out_loop = None;
                self.finished = true;
                self.control.mark_completed();
                return None;
            }
            let t = *pos as f32 / total as f32;
            *pos += 1;
            match curve {
                EnvelopeKind::FilterSweep => {
                    // Warm, studio-smooth high-pass wash-out (30 Hz -> 900 Hz, never harsh
                    // thin telephone!) + EqualPower gain + damped studio echo tail.
                    let fc = sweep_cutoff_hz(30.0, 900.0, t);
                    let low = self.lp.process(ch, sample, fc, self.rate as f32);
                    let hp = sample - low;
                    let wet = (t * 6.0).min(1.0);
                    sample = sample * (1.0 - wet) + hp * wet;
                    sample *= fade_out_gain(EnvelopeKind::EqualPower, t);
                    if let Some(ref mut echo) = self.out_echo {
                        let send = ((t - 0.25) / 0.55).clamp(0.0, 0.60);
                        sample = echo.process(sample, send);
                    }
                }
                EnvelopeKind::ThreeBandDj => {
                    let (low, mid, high) = self.xover.split(ch, sample, self.rate as f32);
                    let (lo_g, mid_g, hi_g) = dj_3band_out_gains(t);
                    sample = low * lo_g + mid * mid_g + high * hi_g;
                }
                _ => {
                    sample *= fade_out_gain(curve, t);
                }
            }
        }

        Some(sample)
    }
}

impl<S> rodio::Source for TransitionSource<S>
where
    S: rodio::Source<Item = f32>,
{
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }

    fn channels(&self) -> NonZeroU16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> NonZeroU32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> std::result::Result<(), rodio::source::SeekError> {
        self.delay_samples_left = 0;
        self.in_pos = self.in_total_samples;
        self.in_gain_pos = self.in_gain_total_samples;
        self.rate_sample_pos = self
            .rate_hold_samples
            .saturating_add(self.rate_glide_samples);
        self.wsola = None;
        self.wsola_tail.clear();
        self.in_loop = None;
        self.out_loop = None;
        self.out_echo = None;
        self.echo_tail_left = 0;
        self.inner.try_seek(pos)
    }
}

// ---------------------------------------------------------------------------
// Boundary Silence & 1 ms Onset Scanners
// ---------------------------------------------------------------------------

fn chunk_rms(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = pcm
        .iter()
        .map(|&s| {
            let v = s as f64 / 32768.0;
            v * v
        })
        .sum();
    (sum_sq / pcm.len() as f64).sqrt() as f32
}

pub fn scan_head_frame(
    path: &Path,
    rate: u32,
    channels: u16,
    total_frames: u64,
    max_scan_ms: u64,
    threshold: f32,
) -> u64 {
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let rate = rate.max(1) as u64;
    let step = (rate / 10).max(1);
    let limit = (max_scan_ms * rate / 1000).min(total_frames / 4);
    let mut frame = 0u64;
    while frame < limit {
        let n = step.min(limit - frame);
        let Ok(pcm) = pcm_cache::read_at(&mut file, channels, frame, n) else {
            break;
        };
        if pcm.is_empty() {
            break;
        }
        if chunk_rms(&pcm) >= threshold {
            let backoff = rate / 20;
            return frame.saturating_sub(backoff);
        }
        frame += n;
    }
    0
}

pub fn scan_tail_frame(
    path: &Path,
    rate: u32,
    channels: u16,
    total_frames: u64,
    max_scan_ms: u64,
    threshold: f32,
) -> u64 {
    let Ok(mut file) = std::fs::File::open(path) else {
        return total_frames;
    };
    let rate = rate.max(1) as u64;
    let step = (rate / 10).max(1);
    let scan_frames = (max_scan_ms * rate / 1000).min(total_frames / 3);
    let floor = total_frames.saturating_sub(scan_frames);
    let mut end = total_frames;
    while end > floor {
        let start = end.saturating_sub(step).max(floor);
        let n = end - start;
        let Ok(pcm) = pcm_cache::read_at(&mut file, channels, start, n) else {
            break;
        };
        if !pcm.is_empty() && chunk_rms(&pcm) >= threshold {
            return end;
        }
        end = start;
    }
    floor
}

/// Refine a nominal beat frame to 1 ms onset accuracy by scanning `±30 ms`
/// around `nominal_frame` on disk for the sharpest positive energy jump.
pub fn refine_onset_frame(path: &Path, meta: &PcmMeta, nominal_frame: u64) -> u64 {
    let Ok(mut file) = std::fs::File::open(path) else {
        return nominal_frame;
    };
    let rate = meta.rate.max(1) as u64;
    let ch = meta.channels.max(1) as usize;
    let margin = (rate * 30 / 1000).max(1);
    let win_start = nominal_frame.saturating_sub(margin);
    let win_end = (nominal_frame + margin).min(meta.frames);
    let total = win_end.saturating_sub(win_start);
    let step = (rate / 1000).max(1) as usize;
    if total < (step as u64) * 4 {
        return nominal_frame;
    }
    let Ok(pcm) = pcm_cache::read_at(&mut file, meta.channels, win_start, total) else {
        return nominal_frame;
    };
    let got_frames = pcm.len() / ch;
    let mut prev_e = 0.0f32;
    let mut best_flux = -1.0f32;
    let mut best_off = (nominal_frame.saturating_sub(win_start)) as usize;
    let mut off = 0usize;
    while off + step <= got_frames {
        let mut sq = 0.0f32;
        for f in 0..step {
            let base = (off + f) * ch;
            let mono = if ch >= 2 {
                (pcm[base] as f32 + pcm[base + 1] as f32) * (0.5 / 32768.0)
            } else {
                pcm[base] as f32 / 32768.0
            };
            sq += mono * mono;
        }
        let e = (sq / step as f32).sqrt();
        let flux = e - prev_e;
        if off > 0 && flux > best_flux {
            best_flux = flux;
            best_off = off;
        }
        prev_e = e;
        off += step;
    }
    win_start + best_off as u64
}

// ---------------------------------------------------------------------------
// Sample-Exact Inline MixSource (0.00 ms Jitter + Live Mix Progress Telemetry)
// ---------------------------------------------------------------------------

pub const HANDOFF_IDLE: u8 = 0;
pub const HANDOFF_OVERLAPPING: u8 = 1;
pub const HANDOFF_COMPLETED: u8 = 2;

/// Sentinel for `mix_progress_milli` when no mix is active.
pub const MIX_PROGRESS_NONE: u32 = u32::MAX;

/// Pre-opened, pre-primed incoming deck waiting for `MixSource` to hit `trigger_frame`.
pub struct StagedDeck<S> {
    pub source: TransitionSource<S>,
    pub fade: Arc<FadeControl>,
    pub out_curve: EnvelopeKind,
    pub out_ms: u32,
    pub out_echo_ms: u32,
    pub out_loop: Option<LoopBuffer>,
    pub mix_total_frames: u64,
    pub incoming_start_frame: u64,
    pub incoming_delay_frames: u64,
}

/// Shared lock-free handle between `NativeEngine` and a live [`MixSource`].
pub struct MixHandle<S> {
    pub active_frame: AtomicU64,
    pub incoming_frame: AtomicU64,
    pub trigger_frame: AtomicU64,
    pub handoff_state: AtomicU8,
    /// Real-time mix progress in `0..=1000` during active overlap, or `MIX_PROGRESS_NONE`.
    pub mix_progress_milli: AtomicU32,
    pub staged: Mutex<Option<StagedDeck<S>>>,
}

impl<S> MixHandle<S> {
    pub fn new(start_frame: u64) -> Arc<Self> {
        Arc::new(Self {
            active_frame: AtomicU64::new(start_frame),
            incoming_frame: AtomicU64::new(0),
            trigger_frame: AtomicU64::new(u64::MAX),
            handoff_state: AtomicU8::new(HANDOFF_IDLE),
            mix_progress_milli: AtomicU32::new(MIX_PROGRESS_NONE),
            staged: Mutex::new(None),
        })
    }

    pub fn stage(&self, trigger_frame: u64, deck: StagedDeck<S>) {
        if let Ok(mut g) = self.staged.lock() {
            *g = Some(deck);
        }
        self.handoff_state.store(HANDOFF_IDLE, Ordering::Release);
        self.mix_progress_milli
            .store(MIX_PROGRESS_NONE, Ordering::Release);
        self.trigger_frame.store(trigger_frame, Ordering::Release);
    }

    pub fn cancel_staged(&self) {
        self.trigger_frame.store(u64::MAX, Ordering::Release);
        if let Ok(mut g) = self.staged.lock() {
            *g = None;
        }
    }

    pub fn state(&self) -> u8 {
        self.handoff_state.load(Ordering::Acquire)
    }

    /// Current audio mix progress in `[0.0, 1.0]`, or `None` when not actively mixing.
    pub fn mix_progress(&self) -> Option<f32> {
        let raw = self.mix_progress_milli.load(Ordering::Acquire);
        if raw == MIX_PROGRESS_NONE {
            None
        } else {
            Some((raw.min(1000) as f32) / 1000.0)
        }
    }
}

/// Incoming mix: source, fade, frames of delay left, frames mixed, mix length.
type IncomingMix<S> = (TransitionSource<S>, Arc<FadeControl>, u64, u64, u64);

/// Single `rodio::Source` executing sample-exact transitions with live
/// `mix_progress` telemetry, optional 1–2 bar beat looping, WSOLA tempo glide,
/// 3-band DJ EQ, and immediate memory release of outgoing buffers upon completion.
pub struct MixSource<S> {
    active: TransitionSource<S>,
    active_fade: Arc<FadeControl>,
    incoming: Option<IncomingMix<S>>,
    handle: Arc<MixHandle<S>>,
    channels: u16,
    ch_cursor: usize,
}

impl<S> MixSource<S>
where
    S: rodio::Source<Item = f32>,
{
    pub fn new(
        active: TransitionSource<S>,
        active_fade: Arc<FadeControl>,
        handle: Arc<MixHandle<S>>,
    ) -> Self {
        let channels = active.channels;
        Self {
            active,
            active_fade,
            incoming: None,
            handle,
            channels,
            ch_cursor: 0,
        }
    }

    fn try_trigger_staged(&mut self) {
        if self.incoming.is_some() {
            return;
        }
        let trig = self.handle.trigger_frame.load(Ordering::Acquire);
        if trig == u64::MAX {
            return;
        }
        let cur = self.handle.active_frame.load(Ordering::Relaxed);
        if cur < trig {
            return;
        }
        self.handle.trigger_frame.store(u64::MAX, Ordering::Release);
        let deck = self
            .handle
            .staged
            .try_lock()
            .ok()
            .and_then(|mut g| g.take());
        if let Some(deck) = deck {
            if let Some(out_loop) = deck.out_loop {
                self.active.attach_outgoing_loop(out_loop);
            }
            if deck.out_curve != EnvelopeKind::None {
                self.active_fade.arm_fade_out_with_echo(
                    deck.out_curve,
                    deck.out_ms,
                    deck.out_echo_ms,
                );
            }
            self.handle
                .incoming_frame
                .store(deck.incoming_start_frame, Ordering::Release);
            self.handle.mix_progress_milli.store(0, Ordering::Release);
            self.incoming = Some((
                deck.source,
                deck.fade,
                deck.incoming_delay_frames,
                0,
                deck.mix_total_frames.max(1),
            ));
            self.handle
                .handoff_state
                .store(HANDOFF_OVERLAPPING, Ordering::Release);
        }
    }
}

impl<S> Iterator for MixSource<S>
where
    S: rodio::Source<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.ch_cursor == 0 {
            self.try_trigger_staged();
        }

        let ch_count = usize::from(self.channels.max(1));
        let end_of_frame = self.ch_cursor + 1 >= ch_count;

        let out = if let Some((ref mut inc, _, ref mut delay_left, ref mut mix_done, mix_total)) =
            self.incoming
        {
            let a = self.active.next();
            let b = inc.next();
            if end_of_frame {
                self.handle.active_frame.fetch_add(1, Ordering::Relaxed);
                *mix_done += 1;
                let milli = ((*mix_done).saturating_mul(1000) / mix_total).min(1000) as u32;
                self.handle
                    .mix_progress_milli
                    .store(milli, Ordering::Relaxed);
                if *delay_left > 0 {
                    *delay_left -= 1;
                } else {
                    self.handle.incoming_frame.fetch_add(1, Ordering::Relaxed);
                }
            }
            match (a, b) {
                (Some(sa), Some(sb)) => Some(soft_limit(sa + sb)),
                (Some(sa), None) => Some(sa),
                (None, Some(sb)) => {
                    if let Some((inc_src, inc_fade, _, _, _)) = self.incoming.take() {
                        // Track A + its loop/echo buffers drop right here!
                        self.active = inc_src;
                        self.active_fade = inc_fade;
                        let cur_in = self.handle.incoming_frame.load(Ordering::Relaxed);
                        self.handle.active_frame.store(cur_in, Ordering::Release);
                        self.handle
                            .mix_progress_milli
                            .store(MIX_PROGRESS_NONE, Ordering::Release);
                        self.handle
                            .handoff_state
                            .store(HANDOFF_COMPLETED, Ordering::Release);
                    }
                    Some(sb)
                }
                (None, None) => {
                    self.incoming = None;
                    self.handle
                        .mix_progress_milli
                        .store(MIX_PROGRESS_NONE, Ordering::Release);
                    self.handle
                        .handoff_state
                        .store(HANDOFF_COMPLETED, Ordering::Release);
                    None
                }
            }
        } else {
            let a = self.active.next();
            if a.is_some() && end_of_frame {
                self.handle.active_frame.fetch_add(1, Ordering::Relaxed);
            }
            if a.is_none() && self.handle.trigger_frame.load(Ordering::Acquire) != u64::MAX {
                self.handle.trigger_frame.store(u64::MAX, Ordering::Release);
                if let Some(deck) = self
                    .handle
                    .staged
                    .try_lock()
                    .ok()
                    .and_then(|mut g| g.take())
                {
                    self.active = deck.source;
                    self.active_fade = deck.fade;
                    self.handle
                        .active_frame
                        .store(deck.incoming_start_frame, Ordering::Release);
                    self.handle
                        .incoming_frame
                        .store(deck.incoming_start_frame, Ordering::Release);
                    self.handle
                        .mix_progress_milli
                        .store(MIX_PROGRESS_NONE, Ordering::Release);
                    self.handle
                        .handoff_state
                        .store(HANDOFF_COMPLETED, Ordering::Release);
                    let s = self.active.next();
                    if s.is_some() && end_of_frame {
                        self.handle.active_frame.fetch_add(1, Ordering::Relaxed);
                    }
                    self.ch_cursor = (self.ch_cursor + 1) % ch_count;
                    return s;
                }
            }
            a
        };

        self.ch_cursor = (self.ch_cursor + 1) % ch_count;
        out
    }
}

impl<S> rodio::Source for MixSource<S>
where
    S: rodio::Source<Item = f32>,
{
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> NonZeroU16 {
        self.active.channels()
    }

    fn sample_rate(&self) -> NonZeroU32 {
        self.active.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.active.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> std::result::Result<(), rodio::source::SeekError> {
        self.handle.cancel_staged();
        self.handle
            .mix_progress_milli
            .store(MIX_PROGRESS_NONE, Ordering::Release);
        self.incoming = None;
        self.active.try_seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;
    use std::io::Write;

    fn write_test_pcm(rate: u32, ch: u16, samples: &[f32]) -> (tempfile::NamedTempFile, PcmMeta) {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut f = tmp.reopen().unwrap();
        let frames = (samples.len() / usize::from(ch)) as u64;
        f.write_all(b"SPCM").unwrap();
        f.write_all(&1u32.to_le_bytes()).unwrap();
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&u32::from(ch).to_le_bytes()).unwrap();
        f.write_all(&frames.to_le_bytes()).unwrap();
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            f.write_all(&v.to_le_bytes()).unwrap();
        }
        f.flush().unwrap();
        let meta = PcmMeta {
            rate,
            channels: ch,
            frames,
            duration_ms: frames * 1000 / u64::from(rate),
        };
        (tmp, meta)
    }

    /// Generate a synthetic 4/4 stereo groove with accented Bar-1 downbeats,
    /// optional beatless intro/outro, and optional center-channel vocal band.
    fn synth_full_track(
        rate: u32,
        secs: u32,
        bpm: f32,
        root_hz: f32,
        silent_intro_s: u32,
        silent_outro_s: u32,
        vocal_until_s: u32,
    ) -> Vec<f32> {
        let total_frames = (rate * secs) as usize;
        let beat_frames = (rate as f32 * 60.0 / bpm) as usize;
        let intro_end = (rate * silent_intro_s) as usize;
        let outro_start = (rate * secs.saturating_sub(silent_outro_s)) as usize;
        let vocal_end = (rate * vocal_until_s) as usize;
        let mut out = vec![0.0f32; total_frames * 2];
        for i in 0..total_frames {
            let t = i as f32 / rate as f32;
            // Stereo pad (wide)
            let pad_l = 0.08 * (2.0 * PI * root_hz * t).sin()
                + 0.06 * (2.0 * PI * root_hz * 1.2599 * t).sin();
            let pad_r = 0.08 * (2.0 * PI * root_hz * t + 1.1).sin()
                + 0.06 * (2.0 * PI * root_hz * 1.4983 * t).sin();
            let kick = if i >= intro_end && i < outro_start {
                let beat_idx = i / beat_frames;
                let phase = i % beat_frames;
                if phase < (rate as usize / 18) {
                    let kt = phase as f32 / rate as f32;
                    let accent = if beat_idx.is_multiple_of(4) {
                        0.85
                    } else {
                        0.55
                    };
                    accent * (-kt * 45.0).exp() * (2.0 * PI * 72.0 * kt).sin()
                } else {
                    0.0
                }
            } else {
                0.0
            };
            // Center-channel vocal formant (1.1 kHz)
            let vocal = if i >= intro_end && i < vocal_end {
                0.28 * (2.0 * PI * 1100.0 * t).sin()
            } else {
                0.0
            };
            out[i * 2] = (pad_l + kick + vocal).clamp(-0.98, 0.98);
            out[i * 2 + 1] = (pad_r + kick + vocal).clamp(-0.98, 0.98);
        }
        out
    }

    #[test]
    fn equal_power_preserves_combined_energy() {
        for i in 0..=100 {
            let t = i as f32 / 100.0;
            let a = fade_out_gain(EnvelopeKind::EqualPower, t);
            let b = fade_in_gain(EnvelopeKind::EqualPower, t);
            assert!(((a * a + b * b) - 1.0).abs() < 1e-5);
        }
    }

    #[test]
    fn dj_3band_swaps_bass_at_midpoint_and_enters_highs_first() {
        let (in_lo0, in_mid0, in_hi0) = dj_3band_in_gains(0.2);
        let (out_lo0, _, _) = dj_3band_out_gains(0.2);
        assert_eq!(in_lo0, 0.0, "incoming bass stays muted early");
        assert!(in_hi0 > 0.25, "incoming highs enter first");
        assert_eq!(
            in_mid0, 0.0,
            "incoming mids tucked early to prevent vocal clash"
        );
        assert!((out_lo0 - 1.0).abs() < 1e-5, "outgoing bass holds early");

        let (in_lo1, _, _) = dj_3band_in_gains(0.65);
        let (out_lo1, _, _) = dj_3band_out_gains(0.65);
        assert!(
            (in_lo1 - 1.0).abs() < 1e-5,
            "incoming bass full after downbeat swap"
        );
        assert_eq!(out_lo1, 0.0, "outgoing bass cut after downbeat swap");
    }

    #[test]
    fn global_bpm_ignores_beatless_intro_and_ambient_outro() {
        let rate = 22_050u32;
        // 60 s song: 12 s beatless intro + 36 s 128 BPM body + 12 s ambient outro!
        let pcm = synth_full_track(rate, 60, 128.0, 261.63, 12, 12, 42);
        let (f, m) = write_test_pcm(rate, 2, &pcm);
        let prof = analyze_global_bpm_key(f.path(), &m).unwrap();
        assert!(
            (prof.bpm - 128.0).abs() < 2.5,
            "global BPM should ignore beatless intro/outro and recover ~128, got {}",
            prof.bpm
        );
    }

    #[test]
    fn wsola_changes_duration_while_preserving_pitch() {
        let rate = 22_050u32;
        let freq = 440.0f32;
        let len = rate as usize * 2; // 2.0 s of pure 440 Hz tone
        let samples: Vec<f32> = (0..len)
            .map(|i| 0.5 * (2.0 * PI * freq * i as f32 / rate as f32).sin())
            .collect();
        let mut wsola = WsolaStretcher::new(rate, 1);
        let mut iter = samples.into_iter();
        let mut pull = || iter.next();
        let mut out = Vec::new();
        // Speed up by 1.12x (shortens duration ~11%, pitch MUST stay ~440 Hz!)
        while let Some(s) = wsola.next_sample(1.12, &mut pull) {
            out.push(s);
        }
        let ratio = len as f32 / out.len().max(1) as f32;
        assert!(
            (ratio - 1.12).abs() < 0.08,
            "WSOLA should speed up by ~1.12x, got {ratio:.3}"
        );
        // Estimate pitch from zero-crossing rate in the steady middle half.
        let mid = &out[out.len() / 4..out.len() * 3 / 4];
        let zc = mid.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        let est_hz = zc as f32 * rate as f32 / mid.len() as f32;
        assert!(
            (est_hz - 440.0).abs() < 12.0,
            "WSOLA must preserve 440 Hz pitch (naive resampler would be ~493 Hz), got {est_hz:.1} Hz"
        );
    }

    #[test]
    fn beat_loop_repeats_seamlessly_without_clicks() {
        let rate = 10_000u32;
        // 1 s smooth 100 Hz sine (exact integer cycles -> continuous loop!)
        let len = rate as usize;
        let pcm: Vec<i16> = (0..len)
            .map(|i| ((2.0 * PI * 100.0 * i as f32 / rate as f32).sin() * 16000.0) as i16)
            .collect();
        let mut lp = LoopBuffer::from_i16(pcm, 1, rate, 3);
        let mut out = Vec::new();
        while let Some(s) = lp.next_sample() {
            out.push(s);
        }
        assert!(out.len() > len * 2, "must emit multiple repeats");
        let max_step = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_step < 0.08,
            "loop seam must be click-free, max sample jump = {max_step}"
        );
    }

    #[test]
    fn smart_mix_detects_global_bpm_key_and_selects_3band_wsola_and_loop() {
        let rate = 22_050u32;
        // Track A: 55 s, 120 BPM C major, vocals end right at 52 s (abrupt vocal ending -> triggers Outgoing loop!)
        let pcm_a = synth_full_track(rate, 55, 120.0, 261.63, 0, 1, 52);
        // Track B: 55 s, 126 BPM G major (+1 Camelot compatible!), clean 8s intro
        let pcm_b = synth_full_track(rate, 55, 126.0, 392.00, 0, 0, 0);
        let (fa, ma) = write_test_pcm(rate, 2, &pcm_a);
        let (fb, mb) = write_test_pcm(rate, 2, &pcm_b);

        let cfg = TransitionConfig {
            mode: TransitionMode::SmartMix,
            duration_ms: 6_000,
            preserve_album_flow: false,
            fade_on_skip: false,
            allow_looping: true,
        };
        let plan = TransitionPlan::build(
            cfg,
            false,
            Some((fa.path(), &ma)),
            Some((fb.path(), &mb)),
            ma.duration_ms,
            None,
        );
        assert!(
            (plan.bpm_out - 120.0).abs() < 3.0,
            "expected ~120 BPM, got {}",
            plan.bpm_out
        );
        assert!(
            (plan.bpm_in - 126.0).abs() < 3.0,
            "expected ~126 BPM, got {}",
            plan.bpm_in
        );
        assert!(plan.harmonic_match, "C major and G major should match");
        assert_eq!(plan.in_curve, EnvelopeKind::ThreeBandDj);
        assert!(
            plan.incoming_start_rate < 0.98 && plan.incoming_start_rate > 0.92,
            "126 BPM should stretch down to 120 BPM, got {}",
            plan.incoming_start_rate
        );
        assert_eq!(
            plan.loop_spec.target,
            LoopTarget::Outgoing,
            "abrupt vocal ending on Track A should trigger seamless Outgoing beat loop"
        );

        // Verify synced lyric finish sweet spot (20 s before end) & hard 30 s cap:
        let pcm_long_outro = synth_full_track(rate, 70, 120.0, 261.63, 0, 1, 45);
        let (fl, ml) = write_test_pcm(rate, 2, &pcm_long_outro);
        let plan_lyric = TransitionPlan::build(
            cfg,
            false,
            Some((fl.path(), &ml)),
            Some((fb.path(), &mb)),
            ml.duration_ms,
            Some(50_000), // 20 s before 70 s end -> sweet spot!
        );
        assert!(
            plan_lyric.trigger_at_ms >= 48_000 && plan_lyric.trigger_at_ms <= 54_000,
            "should snap near 50 s lyric finish, got {} ms",
            plan_lyric.trigger_at_ms
        );
        let plan_clamped = TransitionPlan::build(
            cfg,
            false,
            Some((fl.path(), &ml)),
            Some((fb.path(), &mb)),
            ml.duration_ms,
            Some(25_000), // 45 s before 70 s end -> must clamp to >= 40 s (last 30 s)!
        );
        assert!(
            plan_clamped.trigger_at_ms >= 40_000,
            "must never exit earlier than final 30 s (>= 40000 ms), got {} ms",
            plan_clamped.trigger_at_ms
        );
    }

    #[test]
    fn smart_mix_exits_at_drum_drop_before_talking_outro() {
        let rate = 22_050u32;
        // 70 s song at 120 BPM (like "Runnin"): drums stop at 54 s (16 s before end!),
        // followed by 16 s of drumless talking + soft bg music (lyrics end at 68 s!).
        let pcm_a = synth_full_track(rate, 70, 120.0, 261.63, 0, 16, 68);
        // Track B at 146 BPM (mismatched tempo) so we verify drum-drop exit works even on mismatched BPMs!
        let pcm_b = synth_full_track(rate, 50, 146.0, 392.00, 0, 0, 0);
        let (fa, ma) = write_test_pcm(rate, 2, &pcm_a);
        let (fb, mb) = write_test_pcm(rate, 2, &pcm_b);

        let cfg = TransitionConfig {
            mode: TransitionMode::SmartMix,
            duration_ms: 4_000,
            preserve_album_flow: false,
            fade_on_skip: false,
            allow_looping: true,
        };
        let plan = TransitionPlan::build(
            cfg,
            false,
            Some((fa.path(), &ma)),
            Some((fb.path(), &mb)),
            ma.duration_ms,
            Some(68_000), // talking skit ends at 68 s, MUST NOT wait for 68 s!
        );
        assert!(
            plan.drum_end_ms >= 52_000 && plan.drum_end_ms <= 57_000,
            "should detect drums ending around 54 s, got drum_end={} ms",
            plan.drum_end_ms
        );
        assert!(
            plan.trigger_at_ms >= 44_000 && plan.trigger_at_ms <= 55_000,
            "should start extended blend so it finishes right at the 54 s drum drop (not wait for 68 s!), got trigger={} ms (out={} ms)",
            plan.trigger_at_ms,
            plan.out_ms
        );
        assert!(
            plan.out_ms >= 5_000,
            "extended blend should be >= 5 s when tracks have room, got {} ms",
            plan.out_ms
        );
    }

    #[test]
    fn mix_source_triggers_sample_exact_and_reports_live_mix_progress() {
        let rate = 1000u32;
        let src_a = SamplesBuffer::new(
            NonZeroU16::new(1).unwrap(),
            NonZeroU32::new(rate).unwrap(),
            vec![0.25f32; 1000],
        );
        let src_b = SamplesBuffer::new(
            NonZeroU16::new(1).unwrap(),
            NonZeroU32::new(rate).unwrap(),
            vec![0.50f32; 1000],
        );
        let fade_a = FadeControl::new();
        let fade_b = FadeControl::new();
        let handle = MixHandle::new(0);
        let plan = TransitionPlan {
            effective_mode: TransitionMode::Crossfade,
            trigger_at_ms: 400,
            out_curve: EnvelopeKind::Linear,
            out_ms: 200,
            in_curve: EnvelopeKind::Linear,
            in_delay_ms: 0,
            in_ms: 200,
            incoming_start_frame: 0,
            incoming_start_rate: 1.0,
            rate_hold_ms: 0,
            rate_glide_ms: 0,
            incoming_gain_start: 1.0,
            out_echo_ms: 0,
            loop_spec: LoopSpec::default(),
            bpm_out: 0.0,
            bpm_in: 0.0,
            harmonic_match: true,
            drum_end_ms: 0,
        };
        let mut mix = MixSource::new(
            TransitionSource::passthrough(src_a, fade_a.clone()),
            fade_a,
            handle.clone(),
        );
        for _ in 0..100 {
            assert_eq!(mix.next(), Some(0.25));
        }
        assert_eq!(handle.mix_progress(), None);
        handle.stage(
            400,
            StagedDeck {
                source: TransitionSource::incoming(src_b, plan, fade_b.clone(), None),
                fade: fade_b,
                out_curve: plan.out_curve,
                out_ms: plan.out_ms,
                out_echo_ms: 0,
                out_loop: None,
                mix_total_frames: 200,
                incoming_start_frame: 0,
                incoming_delay_frames: 0,
            },
        );
        for _ in 100..400 {
            assert_eq!(mix.next(), Some(0.25));
        }
        let _ = mix.next().unwrap();
        assert_eq!(handle.state(), HANDOFF_OVERLAPPING);
        assert!(handle.mix_progress().is_some());
        for _ in 401..=500 {
            let _ = mix.next().unwrap();
        }
        let mid_p = handle.mix_progress().unwrap();
        assert!((mid_p - 0.5).abs() < 0.03, "midpoint progress={mid_p}");
        for _ in 501..=605 {
            let _ = mix.next().unwrap();
        }
        assert_eq!(handle.state(), HANDOFF_COMPLETED);
        assert_eq!(handle.mix_progress(), None);
    }

    #[test]
    fn album_flow_overrides_crossfade_to_gapless() {
        let cfg = TransitionConfig {
            mode: TransitionMode::Crossfade,
            duration_ms: 5000,
            preserve_album_flow: true,
            fade_on_skip: false,
            allow_looping: true,
        };
        assert_eq!(cfg.effective_mode(true), TransitionMode::Gapless);
        assert_eq!(cfg.effective_mode(false), TransitionMode::Crossfade);
    }

    #[test]
    fn soft_limit_is_transparent_below_knee_and_prevents_hard_clip() {
        assert_eq!(soft_limit(0.5), 0.5);
        assert_eq!(soft_limit(-0.84), -0.84);
        let hot = soft_limit(1.7);
        assert!(hot > 0.90 && hot < 0.99, "hot={hot}");
        assert!(soft_limit(1.9) > hot, "monotonic above knee");
    }

    #[test]
    fn wsola_holds_during_overlap_and_flushes_without_skip_or_click() {
        let rate = 10_000u32;
        let len = rate as usize * 3;
        let samples: Vec<f32> = (0..len)
            .map(|i| 0.4 * (2.0 * PI * 120.0 * i as f32 / rate as f32).sin())
            .collect();
        let src = SamplesBuffer::new(
            NonZeroU16::new(1).unwrap(),
            NonZeroU32::new(rate).unwrap(),
            samples,
        );
        let plan = TransitionPlan {
            effective_mode: TransitionMode::SmartMix,
            trigger_at_ms: 0,
            out_curve: EnvelopeKind::None,
            out_ms: 0,
            in_curve: EnvelopeKind::None,
            in_delay_ms: 0,
            in_ms: 0,
            incoming_start_frame: 0,
            incoming_start_rate: 1.05,
            rate_hold_ms: 400,
            rate_glide_ms: 400,
            incoming_gain_start: 1.0,
            out_echo_ms: 0,
            loop_spec: LoopSpec::default(),
            bpm_out: 126.0,
            bpm_in: 120.0,
            harmonic_match: true,
            drum_end_ms: 0,
        };
        let out: Vec<f32> =
            TransitionSource::incoming(src, plan, FadeControl::new(), None).collect();
        assert!(
            out.len() > 25_000,
            "must play full track cleanly after WSOLA exits"
        );
        let around_exit = &out[7_500..9_500];
        let max_jump = around_exit
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_jump < 0.15,
            "WSOLA exit flush must be click-free, max_jump={max_jump}"
        );
    }
}
