//! 8D spatial audio effect applied to the final stereo mix.
//!
//! A mono fold of the mix is placed on a circular path around the listener
//! (one orbit every [`ORBIT_PERIOD_SECS`]), using equal-power panning,
//! inter-aural delay on the far ear, head-shadow/rear low-pass cues and a
//! small stereo room reverb. The dry/wet mix is ramped so toggling never
//! clicks, and at `amount == 0` the source is a bit-exact pass-through.

use std::f32::consts::{FRAC_PI_4, TAU};
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rodio::Source;

/// Seconds per full orbit around the listener.
pub const ORBIT_PERIOD_SECS: f32 = 8.0;
/// Maximum inter-aural time difference (~0.65 ms).
const MAX_ITD_MS: f32 = 0.65;
/// Time constant of the on/off dry-wet ramp.
const FADE_TAU_SECS: f32 = 0.02;
/// Output trim on the processed path.
const DRY_GAIN: f32 = 0.9;
const WET_GAIN: f32 = 0.18;
/// Reverb comb feedback / damping and all-pass feedback.
const REVERB_FEEDBACK: f32 = 0.80;
const REVERB_DAMP: f32 = 0.25;
const ALLPASS_FEEDBACK: f32 = 0.5;

/// Shared toggle for the output-stage effect.
#[derive(Clone, Debug, Default)]
pub struct EightDControl {
    enabled: Arc<AtomicBool>,
}

impl EightDControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
}

struct Comb {
    buf: Vec<f32>,
    pos: usize,
    filter: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            pos: 0,
            filter: 0.0,
        }
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
        self.filter = 0.0;
    }

    fn process(&mut self, input: f32, feedback: f32, damp: f32) -> f32 {
        let out = self.buf[self.pos];
        self.filter = out * (1.0 - damp) + self.filter * damp;
        self.buf[self.pos] = input + self.filter * feedback;
        self.pos += 1;
        if self.pos >= self.buf.len() {
            self.pos = 0;
        }
        out
    }
}

struct Allpass {
    buf: Vec<f32>,
    pos: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len.max(1)],
            pos: 0,
        }
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
    }

    fn process(&mut self, input: f32, feedback: f32) -> f32 {
        let delayed = self.buf[self.pos];
        let out = delayed - feedback * input;
        self.buf[self.pos] = input + feedback * out;
        self.pos += 1;
        if self.pos >= self.buf.len() {
            self.pos = 0;
        }
        out
    }
}

/// Small stereo Schroeder room: two parallel damped comb filters per ear
/// followed by an all-pass diffuser. Delay lengths are scaled from 44.1 kHz
/// and differ slightly between ears for width.
struct StereoReverb {
    combs_l: [Comb; 2],
    combs_r: [Comb; 2],
    ap_l: Allpass,
    ap_r: Allpass,
}

impl StereoReverb {
    fn new(rate: f32) -> Self {
        let scale = (rate / 44_100.0).max(0.25);
        let len = |base: usize| ((base as f32 * scale).round() as usize).max(1);
        Self {
            combs_l: [Comb::new(len(1_116)), Comb::new(len(1_188))],
            combs_r: [Comb::new(len(1_139)), Comb::new(len(1_211))],
            ap_l: Allpass::new(len(556)),
            ap_r: Allpass::new(len(579)),
        }
    }

    fn clear(&mut self) {
        for c in &mut self.combs_l {
            c.clear();
        }
        for c in &mut self.combs_r {
            c.clear();
        }
        self.ap_l.clear();
        self.ap_r.clear();
    }

    fn process(&mut self, input: f32, feedback: f32, damp: f32) -> (f32, f32) {
        let scaled = input * 0.5 * (1.0 - feedback);
        let mut gl = 0.0;
        let mut gr = 0.0;
        for c in &mut self.combs_l {
            gl += c.process(scaled, feedback, damp);
        }
        for c in &mut self.combs_r {
            gr += c.process(scaled, feedback, damp);
        }
        let l = self.ap_l.process(gl, ALLPASS_FEEDBACK) * WET_GAIN;
        let r = self.ap_r.process(gr, ALLPASS_FEEDBACK) * WET_GAIN;
        (l, r)
    }
}

/// Stereo source wrapper that applies the 8D effect to the final mix.
pub struct EightDSource<S> {
    inner: S,
    control: EightDControl,
    rate: f32,
    is_stereo: bool,
    amount: f32,
    fade_coeff: f32,
    phase: f32,
    delay: Vec<f32>,
    delay_pos: usize,
    lp_left: f32,
    lp_right: f32,
    lp_rear: f32,
    reverb: StereoReverb,
    pending: Option<f32>,
    running: bool,
}

impl<S: Source> EightDSource<S> {
    pub fn new(inner: S, control: EightDControl) -> Self {
        let rate = inner.sample_rate().get() as f32;
        let is_stereo = inner.channels().get() == 2;
        let delay_len = ((MAX_ITD_MS / 1000.0) * rate).ceil() as usize + 4;
        Self {
            inner,
            control,
            rate,
            is_stereo,
            amount: 0.0,
            fade_coeff: 1.0 - (-1.0 / (FADE_TAU_SECS * rate)).exp(),
            phase: 0.0,
            delay: vec![0.0; delay_len.max(4)],
            delay_pos: 0,
            lp_left: 0.0,
            lp_right: 0.0,
            lp_rear: 0.0,
            reverb: StereoReverb::new(rate),
            pending: None,
            running: false,
        }
    }

    fn reset_state(&mut self) {
        self.phase = 0.0;
        self.delay.fill(0.0);
        self.delay_pos = 0;
        self.lp_left = 0.0;
        self.lp_right = 0.0;
        self.lp_rear = 0.0;
        self.reverb.clear();
    }

    fn read_delay(&self, delay: f32) -> f32 {
        let len = self.delay.len() as f32;
        let idx = (self.delay_pos as f32 - 1.0 - delay).rem_euclid(len);
        let i0 = idx.floor() as usize % self.delay.len();
        let i1 = (i0 + 1) % self.delay.len();
        let frac = idx - idx.floor();
        self.delay[i0] + (self.delay[i1] - self.delay[i0]) * frac
    }

    fn process_frame(&mut self, l: f32, r: f32) -> (f32, f32) {
        let target = if self.control.enabled() { 1.0 } else { 0.0 };
        if target == 0.0 && self.amount <= 1e-5 {
            self.amount = 0.0;
            if self.running {
                self.reset_state();
                self.running = false;
            }
            return (l, r);
        }
        self.running = true;
        self.amount += (target - self.amount) * self.fade_coeff;
        if target == 0.0 && self.amount < 1e-4 {
            self.amount = 0.0;
            self.reset_state();
            self.running = false;
            return (l, r);
        }

        self.phase += TAU / (ORBIT_PERIOD_SECS * self.rate);
        if self.phase >= TAU {
            self.phase -= TAU;
        }
        let x = self.phase.sin();
        let front = self.phase.cos();

        // Collapse to mono and place it in the room: sounds behind the head
        // are slightly darker and quieter.
        let mono = 0.5 * (l + r);
        let behind = (-front).max(0.0);
        let rear_cut = 18_000.0_f32 * (3_500.0_f32 / 18_000.0_f32).powf(behind);
        let rear_a = 1.0 - (-TAU * rear_cut / self.rate).exp();
        self.lp_rear += rear_a * (mono - self.lp_rear);
        let mono_rear = self.lp_rear * (1.0 - 0.12 * behind);

        self.delay[self.delay_pos] = mono_rear;
        self.delay_pos += 1;
        if self.delay_pos >= self.delay.len() {
            self.delay_pos = 0;
        }
        let max_delay = MAX_ITD_MS / 1000.0 * self.rate;
        let d_left = x.max(0.0) * max_delay;
        let d_right = (-x).max(0.0) * max_delay;
        let dl = self.read_delay(d_left);
        let dr = self.read_delay(d_right);

        // Equal-power pan: x = -1 is hard left, +1 hard right.
        let pan = (x + 1.0) * FRAC_PI_4;
        let gl = pan.cos();
        let gr = pan.sin();

        // Far-ear head shadow: the ear opposite the source loses highs.
        let cut_l = 18_000.0_f32 * (2_500.0_f32 / 18_000.0_f32).powf(x.max(0.0));
        let cut_r = 18_000.0_f32 * (2_500.0_f32 / 18_000.0_f32).powf((-x).max(0.0));
        let al = 1.0 - (-TAU * cut_l / self.rate).exp();
        let ar = 1.0 - (-TAU * cut_r / self.rate).exp();
        self.lp_left += al * (dl * gl - self.lp_left);
        self.lp_right += ar * (dr * gr - self.lp_right);

        let (wl, wr) = self.reverb.process(mono_rear, REVERB_FEEDBACK, REVERB_DAMP);
        let pl = (self.lp_left + wl) * DRY_GAIN;
        let pr = (self.lp_right + wr) * DRY_GAIN;

        let a = self.amount;
        (l + (pl - l) * a, r + (pr - r) * a)
    }
}

impl<S: Source> Iterator for EightDSource<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if let Some(sample) = self.pending.take() {
            return Some(sample);
        }
        if !self.is_stereo {
            return self.inner.next();
        }
        let l = self.inner.next()?;
        let r = self.inner.next().unwrap_or(l);
        let (ol, or) = self.process_frame(l, r);
        self.pending = Some(or);
        Some(ol)
    }
}

impl<S: Source> Source for EightDSource<S> {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    struct VecSource {
        data: Vec<f32>,
        pos: usize,
        rate: u32,
    }

    impl Iterator for VecSource {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            let v = *self.data.get(self.pos)?;
            self.pos += 1;
            Some(v)
        }
    }

    impl Source for VecSource {
        fn current_span_len(&self) -> Option<usize> {
            Some(self.data.len())
        }

        fn channels(&self) -> NonZeroU16 {
            NonZeroU16::new(2).unwrap()
        }

        fn sample_rate(&self) -> NonZeroU32 {
            NonZeroU32::new(self.rate).unwrap()
        }

        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    fn source(control: EightDControl, rate: u32) -> EightDSource<VecSource> {
        EightDSource::new(
            VecSource {
                data: Vec::new(),
                pos: 0,
                rate,
            },
            control,
        )
    }

    fn rms_pair(src: &mut EightDSource<VecSource>, freq: f32, frames: usize) -> (f32, f32) {
        let (mut sl, mut sr) = (0.0, 0.0);
        for n in 0..frames {
            let x = (TAU * freq * n as f32 / src.rate).sin() * 0.5;
            let (l, r) = src.process_frame(x, x);
            sl += l * l;
            sr += r * r;
        }
        ((sl / frames as f32).sqrt(), (sr / frames as f32).sqrt())
    }

    #[test]
    fn bypass_is_bit_exact() {
        let input = vec![0.1, -0.2, 0.3, 0.4, -0.5, 0.6];
        let out: Vec<f32> = EightDSource::new(
            VecSource {
                data: input.clone(),
                pos: 0,
                rate: 48_000,
            },
            EightDControl::new(),
        )
        .collect();
        assert_eq!(out, input);
    }

    #[test]
    fn pan_orbit_moves_right_then_balances_at_front() {
        let control = EightDControl::new();
        control.set_enabled(true);

        let mut front = source(control.clone(), 48_000);
        front.amount = 1.0;
        front.phase = 0.0;
        let (fl, fr) = rms_pair(&mut front, 440.0, 512);
        assert!(
            (fl / fr - 1.0).abs() < 0.25,
            "front should be balanced: {fl} vs {fr}"
        );

        let mut right = source(control.clone(), 48_000);
        right.amount = 1.0;
        right.phase = std::f32::consts::FRAC_PI_2;
        let (rl, rr) = rms_pair(&mut right, 440.0, 512);
        assert!(rr > rl * 1.8, "right pan should favor right: {rl} vs {rr}");

        let mut left = source(control, 48_000);
        left.amount = 1.0;
        left.phase = -std::f32::consts::FRAC_PI_2;
        let (ll, lr) = rms_pair(&mut left, 440.0, 512);
        assert!(ll > lr * 1.8, "left pan should favor left: {ll} vs {lr}");
    }

    #[test]
    fn rear_cue_is_darker_than_front() {
        let control = EightDControl::new();
        control.set_enabled(true);

        let mut front = source(control.clone(), 48_000);
        front.amount = 1.0;
        front.phase = 0.0;
        let (fl, fr) = rms_pair(&mut front, 6_000.0, 512);

        let mut behind = source(control, 48_000);
        behind.amount = 1.0;
        behind.phase = std::f32::consts::PI;
        let (bl, br) = rms_pair(&mut behind, 6_000.0, 512);

        let front_power = fl * fl + fr * fr;
        let back_power = bl * bl + br * br;
        assert!(
            back_power < front_power * 0.75,
            "high frequency should be dulled behind the head: front {front_power}, back {back_power}"
        );
    }

    #[test]
    fn toggle_ramps_smoothly_and_clears_tail() {
        let control = EightDControl::new();
        let mut src = source(control.clone(), 48_000);

        let (l0, r0) = src.process_frame(0.25, 0.25);
        assert_eq!((l0, r0), (0.25, 0.25));

        control.set_enabled(true);
        let mut last = (0.25, 0.25);
        for _ in 0..6_000 {
            let (l, r) = src.process_frame(0.25, 0.25);
            assert!((l - last.0).abs() < 0.05 && (r - last.1).abs() < 0.05);
            last = (l, r);
        }
        assert!(src.amount > 0.99);

        control.set_enabled(false);
        for _ in 0..12_000 {
            let _ = src.process_frame(0.25, 0.25);
        }
        assert_eq!(src.amount, 0.0);
        assert_eq!(src.process_frame(0.25, 0.25), (0.25, 0.25));
    }

    #[test]
    fn enabled_output_stays_finite_and_bounded() {
        let control = EightDControl::new();
        control.set_enabled(true);
        let rate = 44_100u32;
        let frames = rate as usize;
        let mut data = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let x = (TAU * 997.0 * n as f32 / rate as f32).sin() * 0.7;
            data.push(x);
            data.push(-x * 0.5);
        }
        let src = EightDSource::new(VecSource { data, pos: 0, rate }, control);
        let out: Vec<f32> = src.collect();
        assert_eq!(out.len(), frames * 2);
        assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.5));
    }
}
