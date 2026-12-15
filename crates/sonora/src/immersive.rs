//! Fullscreen + immersive overlays (old `#fsOverlay` / `#imOverlay`).
//!
//! Classic fullscreen is a cover + title + lyrics + transport over an
//! ambient radial glow sampled from the cover. Immersive swaps that glow
//! for a lava-lamp background driven by the cover palette: a base gradient
//! through six extracted colors, optional wandering blobs, a still
//! blurred cover, or the Kawarp dynamic warp (`Dynamic`) drawn through an
//! `egui_glow` paint callback over the gradient. Both share the transport
//! bar and the karaoke lyrics engine.
//!
//! Motion covers are the remaining later phase (P3d): `Motion` still
//! renders its `static` degraded look, matching the old app's own
//! fallback path.

use std::time::Instant;

use egui::{
    pos2, vec2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Shape, Stroke, TextureHandle,
    UiBuilder,
};

use crate::app::{FsLayout, ImBg, ImCover, ImLayout, SonoraApp};
use crate::artwork::CoverPalette;
use crate::kawarp;
use crate::lyrics::LyricState;
use crate::motion::Slot;
use crate::theme::c;
use crate::{fonts, icons, widgets};

/// Palette morph duration (old `IM_PAL_TWEEN_MS`): colors ease in over
/// ~1.2s instead of snapping on a track change.
const PAL_TWEEN_MS: f32 = 1200.0;

/// A palette tween: (from-colors, to-colors, start instant).
type PalTween = ([[f32; 3]; 6], [[f32; 3]; 6], Instant);

/// Default immersive palette (old `--im1..6`), used before a cover's
/// extraction lands.
const DEFAULT_PALETTE: [[f32; 3]; 6] = [
    [58.0, 22.0, 32.0],
    [20.0, 20.0, 25.0],
    [36.0, 20.0, 40.0],
    [20.0, 32.0, 58.0],
    [58.0, 42.0, 20.0],
    [20.0, 58.0, 42.0],
];

/// Default classic-fullscreen ambient glow (old `--ambient`).
const DEFAULT_AMBIENT: Color32 = Color32::from_rgb(0x2a, 0x0f, 0x16);

/// One lava-lamp blob (old `flowBlobs` entry): steers toward a random
/// target at its own eased speed, with scale/opacity drifting on random
/// phases. `x`/`y` are offsets from a seeded base position.
struct Blob {
    base: Pos2,
    size: f32,
    x: f32,
    y: f32,
    tx: f32,
    ty: f32,
    s: f32,
    ts: f32,
    o: f32,
    to: f32,
    speed: f32,
    w: f32,
    phase: f32,
    color: usize,
}

/// Egui-side state for the fullscreen/immersive overlays: the cover
/// palette (tweened across track changes), the ambient glow color, and the
/// flow blobs. Seeded lazily from the decoded cover; degrades to the
/// built-in defaults until a palette is available.
pub struct ImmersiveUi {
    /// Currently rendered palette (tween source of truth).
    render: [[f32; 3]; 6],
    /// In-flight tween: (from, to, start).
    tween: Option<PalTween>,
    /// Classic-fullscreen ambient glow (deepened cover average).
    ambient: Color32,
    /// Pale-cover flag (brighter lyrics + stronger scrim).
    light: bool,
    /// Background brightness, eased with the palette. 1, or 0.55 when the
    /// cover is near-white (spicy `brightness(0.55)` on the art layer only).
    bg_gain: f32,
    gain_from: f32,
    gain_to: f32,
    /// Artwork template the current palette/ambient came from.
    last_art: Option<String>,
    /// Flow blobs + the track they were seeded for.
    blobs: Vec<Blob>,
    flow_track: Option<String>,
    flow_last_t: Option<Instant>,
    /// Crossfade weight of the Motion layer over the still cover in
    /// dynamic-blended mode (0 = still only, 1 = video).
    blend_mix: f32,
    /// Last video texture, kept so the layer can fade out when Motion
    /// artwork disappears instead of vanishing on the next frame.
    blend_last: Option<TextureHandle>,
    /// Previous track's texture, held while the next one animates in.
    blend_prev: Option<TextureHandle>,
    /// 0 → previous frame, 1 → current frame.
    blend_swap: f32,
    /// EMA of fullscreen render time and of the real frame rate, shown with
    /// SONORA_PERF=1. Comparing them separates CPU cost from GPU/present cost.
    perf_ms: f32,
    fps: f32,
    pub(crate) motion_pull_ms: f32,
    pub(crate) motion_copy_ms: f32,
    pub(crate) motion_upload_ms: f32,
    /// EMA of the whole Motion tick (bus drain, state changes, frame pull).
    pub(crate) motion_tick_ms: f32,
    /// The last frame's render time, so a single hitch is not hidden by the EMA.
    last_ms: f32,
    /// Progress of the background font-size warm-up for the metadata block.
    meta_warm: u8,
    meta_warm_key: Option<(String, String, String)>,
    /// EMA of each overlay section's CPU time, so a slow transition can be
    /// attributed without a profiler attached.
    cover_ms: f32,
    scrim_ms: f32,
    meta_ms: f32,
    lyrics_ms: f32,
    bar_ms: f32,
    blend_track: Option<String>,
}

impl Default for ImmersiveUi {
    fn default() -> Self {
        Self {
            render: DEFAULT_PALETTE,
            tween: None,
            ambient: DEFAULT_AMBIENT,
            light: false,
            bg_gain: 1.0,
            gain_from: 1.0,
            gain_to: 1.0,
            last_art: None,
            blobs: Vec::new(),
            flow_track: None,
            flow_last_t: None,
            blend_mix: 0.0,
            blend_last: None,
            blend_prev: None,
            blend_swap: 1.0,
            perf_ms: 0.0,
            fps: 0.0,
            motion_pull_ms: 0.0,
            motion_copy_ms: 0.0,
            motion_upload_ms: 0.0,
            motion_tick_ms: 0.0,
            last_ms: 0.0,
            meta_warm: 0,
            meta_warm_key: None,
            cover_ms: 0.0,
            scrim_ms: 0.0,
            meta_ms: 0.0,
            lyrics_ms: 0.0,
            bar_ms: 0.0,
            blend_track: None,
        }
    }
}

impl ImmersiveUi {
    /// Drop retained fullscreen video/crossfade texture handles when leaving
    /// fullscreen or hiding to tray so the GPU texture can actually free.
    pub fn release_textures(&mut self) {
        self.blend_last = None;
        self.blend_prev = None;
        self.blend_mix = 0.0;
        self.blend_swap = 1.0;
        self.blend_track = None;
    }

    /// Adopt a newly-extracted palette for `art` (old
    /// `updateImmersivePalette` + `updateAmbient`): start a 1.2s tween from
    /// the currently-rendered colors, and set the ambient glow + light-bg
    /// flag immediately (readability first). No-op until `pal` is available
    /// or if this art was already applied.
    pub fn note_art(&mut self, art: Option<&str>, pal: Option<&CoverPalette>) {
        let (Some(art), Some(pal)) = (art, pal) else {
            return;
        };
        if pal.colors.is_empty() || self.last_art.as_deref() == Some(art) {
            return;
        }
        self.last_art = Some(art.to_owned());

        // Pad to six slots by cycling (old `writeImPaletteVars`).
        let mut to = [[0.0f32; 3]; 6];
        for (i, slot) in to.iter_mut().enumerate() {
            *slot = pal.colors[i % pal.colors.len()];
        }
        self.tween = Some((self.render, to, Instant::now()));
        self.ambient = pal.ambient();
        self.light = pal.light;
        self.gain_from = self.bg_gain;
        self.gain_to = background_gain(pal.avg_rgb, pal.avg_lum);
    }

    /// Step the palette tween (old `stepImPaletteTween`) — easeInOutQuad
    /// over [`PAL_TWEEN_MS`]. True while still animating.
    pub fn tick(&mut self) -> bool {
        let Some((from, to, t0)) = self.tween else {
            return false;
        };
        // `elapsed` is seconds; PAL_TWEEN_MS is milliseconds.
        let k = (t0.elapsed().as_secs_f32() * 1000.0 / PAL_TWEEN_MS).min(1.0);
        let e = ease_in_out_quad(k);
        for (i, slot) in self.render.iter_mut().enumerate() {
            let t = to[i];
            for ch in 0..3 {
                slot[ch] = from[i][ch] + (t[ch] - from[i][ch]) * e;
            }
        }
        self.bg_gain = self.gain_from + (self.gain_to - self.gain_from) * e;
        if k >= 1.0 {
            self.render = to;
            self.bg_gain = self.gain_to;
            self.tween = None;
            false
        } else {
            true
        }
    }

    fn palette_color(&self, i: usize) -> Color32 {
        let col = self.render[i % self.render.len()];
        Color32::from_rgb(col[0] as u8, col[1] as u8, col[2] as u8).gamma_multiply(self.bg_gain)
    }

    /// Effective scrim strength (old `applyImmersiveLightBgClass`): a pale
    /// cover boosts the dim for readability, but only when a palette wash
    /// is actually painted (not in dynamic mode).
    fn dim(&self, base: f32, dynamic: bool) -> f32 {
        if self.light && !dynamic {
            (base + 0.22).min(0.92)
        } else {
            base
        }
    }

    /// (Re)seed the flow blobs for a track (old `flowSeed`): 8–12 blobs at
    /// random positions/sizes/colors, dealt round-robin from a shuffled
    /// palette so every color appears evenly. Deterministic per track id.
    fn seed_flow(&mut self, track: Option<&str>, rect: Rect) {
        let mut rng = Rng::for_track(track);

        let mut ord = [1usize, 2, 3, 4, 5, 6];
        for i in (1..6).rev() {
            let j = (rng.next() * (i + 1) as f32) as usize;
            ord.swap(i, j.min(i));
        }

        let vmax = rect.width().max(rect.height());
        let n = 8 + (rng.next() * 5.0) as usize;
        self.blobs.clear();
        for i in 0..n {
            let size = (30.0 + rng.next() * 35.0) / 100.0 * vmax;
            let mut b = Blob {
                base: pos2(rng.next() * rect.width(), rng.next() * rect.height()),
                size,
                x: 0.0,
                y: 0.0,
                tx: 0.0,
                ty: 0.0,
                s: 0.8 + rng.next() * 0.5,
                ts: 1.0,
                o: 0.85,
                to: 0.85,
                speed: 60.0,
                w: (2.0 * std::f32::consts::PI) / (6.0 + rng.next() * 7.0),
                phase: rng.next() * std::f32::consts::TAU,
                color: ord[i % 6],
            };
            retarget(&mut b, rect, &mut rng);
            self.blobs.push(b);
        }
        self.flow_track = track.map(str::to_owned);
        self.flow_last_t = None;
    }

    /// Advance the blob wander (old `tickFlow`). True while animating.
    pub fn tick_flow(&mut self, track: Option<&str>, rect: Rect) -> bool {
        if self.flow_track != track.map(str::to_owned) || self.blobs.is_empty() {
            self.seed_flow(track, rect);
        }
        let now = Instant::now();
        let dt = match self.flow_last_t {
            Some(t) => (now - t).as_secs_f32().clamp(0.001, 0.1),
            None => 0.016,
        };
        self.flow_last_t = Some(now);
        let t_s = now.elapsed().as_secs_f32();
        let mut rng = Rng::for_track(track);
        rng.advance(self.blobs.len() as u32 * 7);

        for b in &mut self.blobs {
            let dx = b.tx - b.x;
            let dy = b.ty - b.y;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < 6.0 {
                retarget(b, rect, &mut rng);
            } else {
                let step = dist.min(b.speed * dt);
                b.x += dx / dist * step;
                b.y += dy / dist * step;
            }
            // Ease scale/opacity toward their own targets.
            let ease = (dt * 0.8).min(1.0);
            b.s += (b.ts - b.s) * ease;
            b.o += (b.to - b.o) * ease;
            if (b.ts - b.s).abs() < 0.02 && (b.to - b.o).abs() < 0.02 {
                retarget(b, rect, &mut rng);
            }
            // Sine wobble on the scale (organic, never repeats).
            b.s *= 1.0 + 0.06 * (t_s * b.w + b.phase).sin();
        }
        true
    }

    fn blobs(&self) -> &[Blob] {
        &self.blobs
    }
}

/// Tiny xorshift PRNG (no external dep) seeded from a track id, so each
/// track gets a stable, varied composition.
struct Rng(u32);

impl Rng {
    fn for_track(track: Option<&str>) -> Self {
        let seed = track
            .map(|t| {
                t.bytes()
                    .fold(0x9e37_79b9u32, |a, b| a ^ b as u32)
                    .wrapping_mul(0x85eb_ca6b)
            })
            .unwrap_or(0x1234_5678)
            | 1;
        Self(seed)
    }

    fn advance(&mut self, n: u32) {
        for _ in 0..n {
            self.next();
        }
    }

    fn next(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (x >> 8) as f32 / (1u32 << 24) as f32
    }
}

/// Pick a new wander target for a blob (old `flowRetarget`).
fn retarget(b: &mut Blob, rect: Rect, rng: &mut Rng) {
    b.tx = (rng.next() * 2.0 - 1.0) * rect.width() * 0.13;
    b.ty = (rng.next() * 2.0 - 1.0) * rect.height() * 0.11;
    b.ts = 0.7 + rng.next() * 0.7;
    b.to = 0.6 + rng.next() * 0.4;
    b.speed = 40.0 + rng.next() * 50.0;
}

/// easeInOutQuad over a 0..1 linear t (old tween easing).
fn ease_in_out_quad(k: f32) -> f32 {
    let k = k.clamp(0.0, 1.0);
    if k < 0.5 {
        2.0 * k * k
    } else {
        1.0 - (-2.0 * k + 2.0).powi(2) / 2.0
    }
}

// ---------------------------------------------------------------------------
// Painting helpers
// ---------------------------------------------------------------------------

/// Sample a multi-stop ramp at `t` (0..=1), lerping in gamma space.
fn sample_ramp(stops: &[(f32, Color32)], t: f32) -> Color32 {
    match stops {
        [] => Color32::TRANSPARENT,
        [only] => only.1,
        _ => {
            let t = t.clamp(0.0, 1.0);
            for w in stops.windows(2) {
                let (t0, c0) = w[0];
                let (t1, c1) = w[1];
                if t <= t1 {
                    let span = (t1 - t0).max(1e-4);
                    return c0.lerp_to_gamma(c1, ((t - t0) / span).clamp(0.0, 1.0));
                }
            }
            stops[stops.len() - 1].1
        }
    }
}

/// Exact linear gradient across `rect` at `angle` radians through `stops`.
/// A linear color field interpolates perfectly across two triangles, so a
/// 4-corner quad with per-corner ramp colors renders seamlessly.
fn linear_gradient(painter: &egui::Painter, rect: Rect, angle: f32, stops: &[(f32, Color32)]) {
    let axis = vec2(angle.cos(), angle.sin());
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    let proj: Vec<f32> = corners
        .iter()
        .map(|p| p.x * axis.x + p.y * axis.y)
        .collect();
    let mn = proj.iter().cloned().fold(f32::INFINITY, f32::min);
    let mx = proj.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let span = (mx - mn).max(1e-4);

    let mut mesh = egui::epaint::Mesh::default();
    for (i, p) in corners.iter().enumerate() {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: *p,
            uv: Pos2::ZERO,
            color: sample_ramp(stops, (proj[i] - mn) / span),
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(Shape::Mesh(std::sync::Arc::new(mesh)));
}

/// Soft radial blob from concentric circles (epaint has no feather): drawn
/// outermost-transparent → innermost-opaque so the edge fades out.
fn soft_blob(painter: &egui::Painter, center: Pos2, radius: f32, color: Color32, opacity: f32) {
    const STEPS: usize = 14;
    for k in 0..STEPS {
        let f = k as f32 / (STEPS - 1) as f32; // 0 outer → 1 inner
        let a = (f * f * opacity).clamp(0.0, 1.0);
        if a <= 0.004 {
            continue;
        }
        painter.circle_filled(center, radius * (1.0 - f), color.gamma_multiply(a));
    }
}

/// Stretch a small cover texture across `rect`. `blur` (the settings
/// slider, 0..=40) stacks offset copies so the 48px still is softer than
/// a single bilinear stretch.
fn paint_cover_fill(
    painter: &egui::Painter,
    rect: Rect,
    tex: &TextureHandle,
    blur: f32,
    tint: Color32,
) {
    let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
    if blur < 0.5 {
        painter.image(tex.id(), rect, uv, tint);
        return;
    }
    let radius = blur.clamp(0.0, 40.0);
    const STEPS: usize = 8;
    let alpha = 1.0 / (STEPS as f32 + 1.0);
    painter.image(tex.id(), rect, uv, tint.gamma_multiply(alpha));
    for i in 0..STEPS {
        let a = i as f32 / STEPS as f32 * std::f32::consts::TAU;
        let offset = vec2(a.cos(), a.sin()) * radius;
        painter.image(
            tex.id(),
            rect.translate(offset),
            uv,
            tint.gamma_multiply(alpha),
        );
    }
}

/// `object-fit: cover` for a sharp texture: UVs are cropped so the image
/// fills `rect` without distortion (old `#imBgVideo` over the full bleed).
fn paint_cover_crop(
    painter: &egui::Painter,
    rect: Rect,
    tex: &TextureHandle,
    blur: f32,
    tint: Color32,
) {
    let [tw, th] = tex.size();
    if tw == 0 || th == 0 || rect.height() <= 0.0 || rect.width() <= 0.0 {
        return;
    }
    let ta = tw as f32 / th as f32;
    let ra = rect.width() / rect.height();
    let uv = if ta > ra {
        // Wider than the rect: crop the sides.
        let w = ra / ta;
        Rect::from_x_y_ranges((0.5 - w * 0.5)..=(0.5 + w * 0.5), 0.0..=1.0)
    } else {
        // Taller: crop top/bottom.
        let h = ta / ra;
        Rect::from_x_y_ranges(0.0..=1.0, (0.5 - h * 0.5)..=(0.5 + h * 0.5))
    };
    let draw = |rect: Rect, tint: Color32| painter.image(tex.id(), rect, uv, tint);
    if blur < 0.5 {
        draw(rect, tint);
        return;
    }
    let radius = blur.clamp(0.0, 40.0);
    const STEPS: usize = 8;
    let alpha = 1.0 / (STEPS as f32 + 1.0);
    draw(rect, tint.gamma_multiply(alpha));
    for i in 0..STEPS {
        let a = i as f32 / STEPS as f32 * std::f32::consts::TAU;
        let offset = vec2(a.cos(), a.sin()) * radius;
        draw(rect.translate(offset), tint.gamma_multiply(alpha));
    }
}

/// Geometry for the "dynamic blended" fullscreen mode: a full-height video
/// stage pinned to the left, an eased dissolve on its right edge, a lyrics
/// column on the right and a small metadata row at the bottom-left.
struct BlendLayout {
    stage: Rect,
    feather_w: f32,
    lyrics: Rect,
    meta: Rect,
    bar: Rect,
}

fn blend_layout(full: Rect) -> BlendLayout {
    let pad = (full.width() * 0.04).clamp(24.0, 64.0);
    let stage_w = full.width() * 0.54;
    let stage = Rect::from_min_max(full.left_top(), pos2(full.left() + stage_w, full.bottom()));
    let feather_w = stage_w * 0.45;
    let lyrics = Rect::from_x_y_ranges(
        (stage.right() - feather_w * 0.1)..=(full.right() - pad),
        (full.top() + 80.0)..=(full.bottom() - 150.0),
    );
    let meta = Rect::from_min_size(
        pos2(full.left() + pad, full.bottom() - 190.0),
        vec2(360.0, 96.0),
    );
    let bar = Rect::from_min_size(
        pos2(full.left() + pad, full.bottom() - 84.0),
        vec2((full.width() * 0.42).clamp(360.0, 620.0), 60.0),
    );
    BlendLayout {
        stage,
        feather_w,
        lyrics,
        meta,
        bar,
    }
}

fn elapsed_ms(since: Instant) -> f32 {
    since.elapsed().as_secs_f32() * 1000.0
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    Rect::from_min_max(
        pos2(lerp(a.left(), b.left(), t), lerp(a.top(), b.top(), t)),
        pos2(
            lerp(a.right(), b.right(), t),
            lerp(a.bottom(), b.bottom(), t),
        ),
    )
}

struct ImmersiveRects {
    cover: Rect,
    meta: Rect,
    lyrics: Rect,
    bar: Rect,
}

/// Exact-enough rects of the regular immersive layout. The blended mode
/// animates from these to `blend_layout` so the cover and text actually move
/// between the two layouts instead of two layouts fading over each other.
fn immersive_rects(
    full: Rect,
    split: bool,
    vertical: bool,
    show_lyrics: bool,
    cover_shown: bool,
) -> ImmersiveRects {
    let pad = 48.0;
    let content = Rect::from_x_y_ranges(
        (full.left() + pad)..=(full.right() - pad),
        (full.top() + 48.0)..=(full.bottom() - 104.0),
    );
    let stage_w = content.width().min(if split { 1200.0 } else { 860.0 });
    let cx = full.center().x;
    let stage = Rect::from_x_y_ranges(
        (cx - stage_w / 2.0)..=(cx + stage_w / 2.0),
        content.top()..=content.bottom(),
    );

    let (head, lyrics) = if split && vertical {
        let col_w = stage.width().min(680.0);
        let cx = stage.center().x;
        let col = Rect::from_x_y_ranges(
            (cx - col_w / 2.0)..=(cx + col_w / 2.0),
            stage.top()..=stage.bottom(),
        );
        let lyrics_h = if show_lyrics {
            (stage.height() * 0.42).clamp(140.0, stage.height() * 0.55)
        } else {
            0.0
        };
        (
            Rect::from_x_y_ranges(
                col.left()..=col.right(),
                col.top()..=(col.bottom() - lyrics_h),
            ),
            Rect::from_x_y_ranges(
                col.left()..=col.right(),
                (col.bottom() - lyrics_h)..=col.bottom(),
            ),
        )
    } else if split {
        let lyrics_w = if show_lyrics {
            (stage.width() * 0.46).clamp(200.0, 640.0)
        } else {
            0.0
        };
        let gap = if show_lyrics { 40.0 } else { 0.0 };
        let head_w = (stage.width() - lyrics_w - gap).clamp(200.0, stage.width().max(200.0));
        let group_w = head_w + gap + lyrics_w;
        let left = stage.center().x - group_w / 2.0;
        (
            Rect::from_x_y_ranges(left..=(left + head_w), stage.top()..=stage.bottom()),
            Rect::from_x_y_ranges(
                (left + head_w + gap)..=(left + group_w),
                stage.top()..=stage.bottom(),
            ),
        )
    } else {
        let head_h = 160.0;
        (
            Rect::from_x_y_ranges(
                stage.left()..=stage.right(),
                stage.top()..=(stage.top() + head_h),
            ),
            Rect::from_x_y_ranges(
                stage.left()..=stage.right(),
                (stage.top() + head_h + 12.0)..=stage.bottom(),
            ),
        )
    };

    let side = if cover_shown {
        (head.height() - 140.0)
            .min(head.width() * 0.86)
            .clamp(96.0, 400.0)
    } else {
        0.0
    };
    let top_space = ((head.height() - (side + 130.0)) * 0.5).max(0.0);
    let cover = if side > 0.0 {
        Rect::from_center_size(
            pos2(head.center().x, head.top() + top_space + side * 0.5),
            vec2(side, side),
        )
    } else {
        Rect::from_min_size(head.center(), vec2(0.0, 0.0))
    };
    let meta = Rect::from_x_y_ranges(
        head.left()..=head.right(),
        (cover.bottom() + 12.0).min(head.bottom())..=head.bottom(),
    );
    let bar_w = full.width().min(860.0) - 48.0;
    let bar_cx = full.center().x;
    let bar = Rect::from_x_y_ranges(
        (bar_cx - bar_w / 2.0)..=(bar_cx + bar_w / 2.0),
        (full.bottom() - 76.0)..=(full.bottom() - 16.0),
    );
    ImmersiveRects {
        cover,
        meta,
        lyrics,
        bar,
    }
}

/// Quantise an animating font size to 2 px steps so blended transitions
/// add at most 8 sizes to egui's permanent font atlas instead of 15.
fn qfont(size: f32) -> f32 {
    (size / 2.0).round() * 2.0
}

fn smooth01(k: f32) -> f32 {
    let k = k.clamp(0.0, 1.0);
    k * k * (3.0 - 2.0 * k)
}

/// Spicy Lyrics' static background is `brightness(0.55)` on the artwork
/// layer (`StaticBackground` in spicy-dynamic-bg.css), so white type is
/// never painted on a white field. The filter is the whole background,
/// not a panel behind the words. Only a near-white, near-neutral cover
/// gets it. A colored cover that is already readable stays at 1.
fn background_gain(avg_rgb: [f32; 3], avg_lum: f32) -> f32 {
    let max = avg_rgb[0].max(avg_rgb[1]).max(avg_rgb[2]);
    let min = avg_rgb[0].min(avg_rgb[1]).min(avg_rgb[2]);
    let sat = if max <= 1e-4 { 0.0 } else { (max - min) / max };
    if avg_lum >= 0.45 && sat <= 0.2 {
        0.55
    } else {
        1.0
    }
}

/// Readability shadow under the bottom-left metadata and transport, as a
/// separable smoothstep mesh instead of a gradient-filled rectangle: a filled
/// rect shows its top and right edges as a hard band lying over the artwork,
/// which broke the dissolve into Kawarp.
fn soft_corner_scrim(painter: &egui::Painter, full: Rect, alpha: f32, mix: f32) {
    if alpha <= 0.5 || mix <= 0.001 {
        return;
    }
    const COLS: usize = 40;
    const ROWS: usize = 14;
    let rect = Rect::from_min_max(
        pos2(full.left(), full.bottom() - 280.0),
        pos2(
            full.left() + full.width() * lerp(0.0, 0.85, mix),
            full.bottom(),
        ),
    );
    let mut mesh = egui::Mesh::default();
    for r in 0..=ROWS {
        let v = r as f32 / ROWS as f32;
        // Transparent at the top, solid from ~45% of the band down.
        let sy = smooth01(v / 0.45);
        for c in 0..=COLS {
            let u = c as f32 / COLS as f32;
            // Solid under the text, easing out before the band's right edge.
            let sx = 1.0 - smooth01((u - 0.7) / 0.3);
            let a = (alpha * sx * sy) as u8;
            mesh.vertices.push(egui::epaint::Vertex {
                pos: pos2(
                    rect.left() + rect.width() * u,
                    rect.top() + rect.height() * v,
                ),
                uv: Pos2::ZERO,
                color: Color32::from_black_alpha(a),
            });
        }
    }
    let cols = COLS as u32 + 1;
    for y in 0..ROWS as u32 {
        for x in 0..COLS as u32 {
            let i = y * cols + x;
            mesh.indices
                .extend_from_slice(&[i, i + 1, i + cols + 1, i, i + cols + 1, i + cols]);
        }
    }
    painter.add(egui::Shape::Mesh(std::sync::Arc::new(mesh)));
}

/// Cover-fit UV rect for `tex` drawn into `rect` (same crop as
/// `paint_cover_crop`).
fn cover_uv([tw, th]: [usize; 2], rect: Rect) -> Rect {
    let ta = tw as f32 / th.max(1) as f32;
    let ra = rect.width() / rect.height().max(1e-4);
    if ta > ra {
        let w = ra / ta;
        Rect::from_x_y_ranges((0.5 - w * 0.5)..=(0.5 + w * 0.5), 0.0..=1.0)
    } else {
        let h = ta / ra;
        Rect::from_x_y_ranges(0.0..=1.0, (0.5 - h * 0.5)..=(0.5 + h * 0.5))
    }
}

/// Sample positions and fade factor along the right-edge dissolve. Only the
/// feather zone is subdivided; the opaque part is two points.
fn h_ramp(feather_from: f32, steps: usize) -> Vec<(f32, f32)> {
    let from = feather_from.clamp(0.0, 1.0);
    if from >= 0.998 {
        return vec![(0.0, 1.0), (1.0, 1.0)];
    }
    let mut out = Vec::with_capacity(steps + 3);
    if from > 0.0 {
        out.push((0.0, 1.0));
    }
    for i in 0..=steps {
        let k = i as f32 / steps as f32;
        out.push((from + (1.0 - from) * k, 1.0 - k * k * (3.0 - 2.0 * k)));
    }
    out
}

/// Same for the top/bottom edges: fade in over `vfeather`, stay opaque, fade
/// out again.
fn v_ramp(vfeather: f32, steps: usize) -> Vec<(f32, f32)> {
    let v = vfeather.clamp(0.0, 0.5);
    if v <= 0.002 {
        return vec![(0.0, 1.0), (1.0, 1.0)];
    }
    let mut out = Vec::with_capacity(steps * 2 + 3);
    out.push((0.0, 0.0));
    for i in 1..=steps {
        let k = i as f32 / steps as f32;
        out.push((v * k, k * k * (3.0 - 2.0 * k)));
    }
    out.push((1.0 - v, 1.0));
    for i in 1..=steps {
        let k = i as f32 / steps as f32;
        out.push((1.0 - v + v * k, 1.0 - k * k * (3.0 - 2.0 * k)));
    }
    out
}

/// Draw `tex` with the feathered dissolve, as one grid mesh whose vertex
/// alpha carries the ramp.
///
/// Every frame, moving or not: baking the feather into a bitmap instead cost
/// several milliseconds per decoded frame in a debug build (and a texture
/// upload on top), which is why the steady state used to hitch at the video's
/// frame rate. The mesh is a thousand vertices and costs ~0.2 ms.
fn paint_feather_mesh(
    painter: &egui::Painter,
    rect: Rect,
    tex: &TextureHandle,
    feather_from: f32,
    vfeather: f32,
    alpha: f32,
) {
    if alpha <= 0.001 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let [tw, th] = tex.size();
    if tw == 0 || th == 0 {
        return;
    }
    let uv = cover_uv([tw, th], rect);
    // Grid resolution is an alpha-accuracy budget, not a quality knob: the
    // vertex alpha is interpolated linearly, so a smoothstep sampled `n`
    // times across the ramp deviates by at most ~6/(8n²). 40×14 keeps the
    // worst case near one 8-bit step, while 96×24 cost a full millisecond of
    // debug tessellation per frame for no visible gain.
    let xs = h_ramp(feather_from, 40);
    let ys = v_ramp(vfeather, 14);
    let mut mesh = egui::Mesh::with_texture(tex.id());
    mesh.vertices.reserve(xs.len() * ys.len());
    for (ty, ay) in ys.iter() {
        for (tx, ax) in xs.iter() {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: pos2(
                    rect.left() + rect.width() * tx,
                    rect.top() + rect.height() * ty,
                ),
                uv: pos2(uv.left() + uv.width() * tx, uv.top() + uv.height() * ty),
                color: Color32::from_white_alpha((ax * ay * alpha * 255.0) as u8),
            });
        }
    }
    let cols = xs.len() as u32;
    for y in 0..ys.len() as u32 - 1 {
        for x in 0..cols - 1 {
            let i = y * cols + x;
            mesh.indices
                .extend_from_slice(&[i, i + 1, i + cols + 1, i, i + cols + 1, i + cols]);
        }
    }
    painter.add(egui::Shape::Mesh(std::sync::Arc::new(mesh)));
}

// ---------------------------------------------------------------------------
// Overlay rendering
// ---------------------------------------------------------------------------

impl SonoraApp {
    /// Render the fullscreen/immersive overlay in place of the normal
    /// chrome (the old overlay covers the whole viewport). Dispatches to
    /// the classic or immersive variant per the `immersive` setting.
    pub fn render_fullscreen(&mut self, ui: &mut egui::Ui) {
        let started = Instant::now();
        let full = ui.max_rect();
        let tweening = self.fs.tick();
        if self.settings.immersive {
            let flowing = self.settings.im_bg == ImBg::Flow
                && self.fs.tick_flow(self.now_playing_id().as_deref(), full);
            self.render_immersive(ui, full, tweening || flowing);
        } else {
            self.render_classic(ui, full, tweening);
        }
        let ms = started.elapsed().as_secs_f32() * 1000.0;
        self.fs.perf_ms = lerp(self.fs.perf_ms, ms, 0.1);
        self.fs.last_ms = ms;
        let dt = ui.ctx().input(|i| i.stable_dt).max(1e-4);
        self.fs.fps = lerp(self.fs.fps, 1.0 / dt, 0.1);
        if std::env::var_os("SONORA_PERF").is_some() {
            ui.painter().text(
                pos2(full.left() + 8.0, full.top() + 8.0),
                egui::Align2::LEFT_TOP,
                format!(
                    "{:.1} ms (last {:.1}) · {:.0} fps · blend {:.2}{}\nmotion pull {:.1} copy {:.1} upload {:.1} · tick {:.1}\ncover {:.1} · scrim {:.1} · meta {:.1} · lyrics {:.1} · bar {:.1}",
                    self.fs.perf_ms,
                    self.fs.last_ms,
                    self.fs.fps,
                    self.fs.blend_mix,
                    if cfg!(debug_assertions) { " · debug" } else { "" },
                    self.fs.motion_pull_ms,
                    self.fs.motion_copy_ms,
                    self.fs.motion_upload_ms,
                    self.fs.motion_tick_ms,
                    self.fs.cover_ms,
                    self.fs.scrim_ms,
                    self.fs.meta_ms,
                    self.fs.lyrics_ms,
                    self.fs.bar_ms
                ),
                egui::FontId::proportional(14.0),
                c::TEXT,
            );
        }
    }

    /// Current track's artwork template: the bar's by-track map, else the
    /// queue mirror entry (a restored session only has art there).
    fn fs_art(&self) -> Option<String> {
        self.current_art()
    }

    /// Demand the current track's motion rendition for a surface and hand
    /// back its frame once decoded — callers paint it instead of the
    /// still, which stays underneath as the fallback (`motionFailed` in
    /// the old app). Returns `None` with no demand while animated covers
    /// are off or nothing is playing, so the sweep tears the slot down.
    fn motion_cover(&mut self, slot: Slot) -> Option<TextureHandle> {
        self.motion_cover_inner(slot, self.settings.motion_covers)
    }

    /// Demand a Motion slot regardless of the animated-cover setting, and
    /// return its texture once a frame has landed.
    fn motion_tex_forced(&mut self, slot: Slot, key: &str) -> Option<TextureHandle> {
        let url = self.motion.url(key, slot);
        self.motion.demand(slot, key, url.as_deref());
        self.motion.tex(slot, key)
    }

    fn motion_cover_inner(&mut self, slot: Slot, enabled: bool) -> Option<TextureHandle> {
        if !enabled {
            return None;
        }
        let tid = self.now_playing_id()?;
        let key = self.motion_cache_key(&tid);
        let url = self.motion.url(&key, slot);
        self.motion.demand(slot, &key, url.as_deref());
        self.motion.tex(slot, &key)
    }

    fn fs_meta(&self) -> (String, String, String) {
        self.now_meta()
    }

    fn fs_pos_dur(&self) -> (u64, u64) {
        match &self.player.report {
            Some(r) if r.track_id.is_some() => (self.player.clock.est(), r.duration_ms),
            _ => self.player.restored.unwrap_or((0, 0)),
        }
    }

    /// Fetch the cover palette for `art` (kicking the sized fetch on first
    /// sight) and adopt it into the overlay state.
    fn fs_note_palette(&mut self, ui: &egui::Ui, art: Option<&str>, size: u32) {
        let pal = art.and_then(|a| {
            let ctx = ui.ctx().clone();
            self.covers.palette(&ctx, &self.backend, a, size).cloned()
        });
        self.fs.note_art(art, pal.as_ref());
    }

    /// Stable per-track base-gradient angle (old `--im-angle`).
    fn fs_angle(&self) -> f32 {
        let seed = self.now_playing_id().map(|t| {
            t.bytes()
                .fold(2166136261u32, |a, b| (a ^ b as u32).wrapping_mul(16777619))
        });
        (seed.unwrap_or(7) % 360) as f32 / 360.0 * std::f32::consts::TAU
    }

    // -- classic fullscreen --------------------------------------------------

    /// Whether the fullscreen overlay actually has continuous per-frame
    /// animation running right now. When paused on a static/frozen frame,
    /// skipping continuous repaints avoids spinning the GPU/OpenGL driver
    /// at monitor refresh rate.
    pub fn fullscreen_needs_repaint(&self) -> bool {
        if self.player.mix_vis.active
            || self.fs.tween.is_some()
            || self.fs.blend_prev.is_some()
            || (self.fs.blend_mix > 0.001 && self.fs.blend_mix < 0.999)
        {
            return true;
        }
        let playing = self.player.clock.is_playing();
        if !playing && !self.player.play.loading {
            return false;
        }
        if !self.settings.immersive {
            return playing && self.fs_lyrics_open();
        }
        matches!(
            self.settings.im_bg,
            ImBg::Dynamic | ImBg::DynamicBlended | ImBg::Flow
        ) || (playing && self.fs_lyrics_open())
    }

    fn render_classic(&mut self, ui: &mut egui::Ui, full: Rect, tweening: bool) {
        let art = self.fs_art();
        let art_fallback = self.current_art_local();
        self.fs_note_palette(ui, art.as_deref(), crate::artwork::DYN_PIXEL_SIZE);

        // Ambient radial glow (old `radial-gradient(120% 100% at 50% 0%)`,
        // approximated as a vertical ambient→bg ramp).
        let ambient = self.fs.ambient;
        linear_gradient(
            ui.painter(),
            full,
            std::f32::consts::FRAC_PI_2,
            &[(0.0, ambient), (0.62, c::BG), (1.0, c::BG)],
        );

        let (title, artist, album) = self.fs_meta();
        let (pos_ms, dur_ms) = self.fs_pos_dur();
        let horizontal = self.settings.fs_layout == FsLayout::Horizontal;
        let show_lyrics = self.fs_lyrics_open();

        self.fs_close(ui, full);

        // Animated cover (old `#fsCoverVideo`): square-first rendition,
        // following playback; the still shows until the first frame lands.
        let cover = self.motion_cover(Slot::Fs).or_else(|| {
            art.as_deref().and_then(|a| {
                self.covers.pin(a, 600);
                if let Some(f) = &art_fallback {
                    self.covers.pin(f, 600);
                }
                let ctx = ui.ctx().clone();
                self.covers
                    .get_fallback(&ctx, &self.backend, a, art_fallback.as_deref(), 600)
            })
        });

        // Content column/row, centered between the top pad and the bar.
        let pad_x = 48.0;
        let content = Rect::from_x_y_ranges(
            (full.left() + pad_x)..=(full.right() - pad_x),
            (full.top() + 48.0)..=(full.bottom() - 96.0),
        );

        if horizontal {
            // Centered row: [cover + titles] [lyrics], scaled to the window.
            let lyrics_w = if show_lyrics {
                (content.width() * 0.40).clamp(200.0, 520.0)
            } else {
                0.0
            };
            let gap = if show_lyrics { 40.0 } else { 0.0 };
            let head_w = (content.width() - lyrics_w - gap).clamp(220.0, 460.0);
            let group_w = head_w + gap + lyrics_w;
            let left = content.center().x - group_w / 2.0;
            let head =
                Rect::from_x_y_ranges(left..=(left + head_w), content.top()..=content.bottom());
            let lyrics_rect = Rect::from_x_y_ranges(
                (head.right() + gap)..=(head.right() + gap + lyrics_w),
                content.top()..=content.bottom(),
            );
            self.fs_head(ui, head, &title, &artist, &album, cover.as_ref(), true);
            if show_lyrics {
                self.fs_lyrics(ui, lyrics_rect, pos_ms, false);
            }
        } else {
            let col_w = content.width().min(760.0);
            let cx = full.center().x;
            let col = Rect::from_x_y_ranges(
                (cx - col_w / 2.0)..=(cx + col_w / 2.0),
                content.top()..=content.bottom(),
            );
            let lyrics_h = if show_lyrics {
                (content.height() * 0.36).clamp(120.0, 360.0)
            } else {
                0.0
            };
            let head = Rect::from_x_y_ranges(
                col.left()..=col.right(),
                col.top()..=(col.bottom() - lyrics_h),
            );
            self.fs_head(ui, head, &title, &artist, &album, cover.as_ref(), false);
            if show_lyrics {
                let lyrics_rect = Rect::from_x_y_ranges(
                    col.left()..=col.right(),
                    (col.bottom() - lyrics_h)..=col.bottom(),
                );
                self.fs_lyrics(ui, lyrics_rect, pos_ms, true);
            }
        }

        let bar_w = full.width().min(860.0) - 48.0;
        let cx = full.center().x;
        let bar_rect = Rect::from_x_y_ranges(
            (cx - bar_w / 2.0)..=(cx + bar_w / 2.0),
            (full.bottom() - 76.0)..=(full.bottom() - 16.0),
        );
        self.fs_bar(ui, bar_rect, pos_ms, dur_ms, false);
        if tweening {
            ui.ctx().request_repaint();
        }
    }

    // -- immersive -----------------------------------------------------------

    /// Drive the Kawarp dynamic background for one frame: hand it the
    /// current cover's raw pixels (one delivery per track through the
    /// shared 600² thumbcache path) plus the energy-driven speed
    /// inputs, and report whether its paint callback should be queued
    /// over the gradient.
    ///
    /// The warp is a still cover, not a video. `motion_covers` only gates
    /// the HLS slots; tying Kawarp to that checkbox made "animated covers
    /// off" drop the immersive background back to the old flow.
    fn tick_dynamic_bg(&mut self, ui: &egui::Ui, art: Option<&str>) -> bool {
        if !matches!(self.settings.im_bg, ImBg::Dynamic | ImBg::DynamicBlended) || kawarp::failed()
        {
            kawarp::reset();
            return false;
        }
        // During an active DJ mix, feed Track B's artwork to Kawarp immediately
        // and lock Kawarp's shader blend directly to `mix_vis.progress` (0..1)
        // so the dynamic background morphs smoothly across the full mix!
        let target_art = if self.player.mix_vis.active {
            kawarp::set_mix_override(Some(self.player.mix_vis.progress));
            self.player.mix_vis.to_art.as_deref().or(art)
        } else {
            kawarp::set_mix_override(None);
            art
        };
        let Some(a) = target_art else {
            return kawarp::has_image();
        };
        let pixels = {
            let ctx = ui.ctx().clone();
            self.covers.dyn_pixels(&ctx, &self.backend, a)
        };
        let (playing, energy) = self
            .player
            .report
            .as_ref()
            .map_or((false, 0.0), |r| (r.playing, r.energy));
        // Wanted while playing or still loading the track: loading keeps
        // the OLD cover drifting so the wall-clock crossfade lands as a
        // morph rather than a cut once the new pixels show up; paused
        // freezes the frame (old `dynamicRenderWanted`).
        kawarp::update(
            a,
            pixels,
            energy,
            playing || self.player.play.loading,
            self.settings.kawarp_speed,
            self.settings.kawarp_follow_song,
        );
        true
    }

    fn render_immersive(&mut self, ui: &mut egui::Ui, full: Rect, animating: bool) {
        let art = self.fs_art();
        let art_fallback = self.current_art_local();
        self.fs_note_palette(ui, art.as_deref(), crate::artwork::DYN_PIXEL_SIZE);

        let bg = self.settings.im_bg;
        let blended = bg == ImBg::DynamicBlended;
        let dynamic = matches!(bg, ImBg::Dynamic | ImBg::DynamicBlended);
        let dim = self
            .fs
            .dim(self.settings.im_dim.clamp(0.0, 90.0) / 100.0, dynamic);

        // Base gradient through the six palette colors at a per-track angle.
        let angle = self.fs_angle();
        linear_gradient(
            ui.painter(),
            full,
            angle,
            &[
                (0.0, self.fs.palette_color(0)),
                (0.32, self.fs.palette_color(2)),
                (0.62, self.fs.palette_color(4)),
                (0.88, self.fs.palette_color(1)),
            ],
        );

        // Dynamic paints through Kawarp over the gradient — the gradient
        // stays underneath as the fallback (no cover pixels yet, paused
        // before the first frame, or a permanent GL failure).
        if self.tick_dynamic_bg(ui, art.as_deref()) {
            kawarp::set_brightness(self.fs.bg_gain);
            ui.painter().add(kawarp::paint_callback(full));
        }

        // Background layer by mode. Motion still degrades to static blur
        // until P3d; Dynamic is the Kawarp callback queued above.
        if bg == ImBg::Flow {
            let painter = ui.painter().clone();
            for b in self.fs.blobs() {
                let center = b.base + vec2(b.x, b.y);
                let radius = b.size * 0.5 * b.s;
                soft_blob(
                    &painter,
                    center,
                    radius,
                    self.fs.palette_color(b.color),
                    b.o,
                );
            }
        }
        if matches!(bg, ImBg::Static | ImBg::Motion) {
            // Motion mode draws the decoded loop cover-filled across the
            // bleed (old sharp `#imBgVideo`); the 48px still underneath is
            // the fallback until frames land and after any failure.
            let motion_bg = (bg == ImBg::Motion)
                .then(|| self.motion_cover(Slot::ImBg))
                .flatten();
            let blur = self.settings.im_blur;
            let tint = Color32::WHITE.gamma_multiply(self.fs.bg_gain);
            if let Some(tex) = motion_bg {
                paint_cover_crop(ui.painter(), full, &tex, blur, tint);
            } else if let Some(a) = &art {
                let ctx = ui.ctx().clone();
                if let Some(tex) = self.covers.get(&ctx, &self.backend, a, 48) {
                    paint_cover_fill(ui.painter(), full, &tex, blur, tint);
                }
            }
        }

        // Scrim: vertical black readability gradient + (non-dynamic) wash.
        self.fs_scrim(ui, full, dim, dynamic);

        let (title, artist, album) = self.fs_meta();
        let (pos_ms, dur_ms) = self.fs_pos_dur();
        let show_lyrics = self.fs_lyrics_open();
        let cover_shown = self.settings.im_cover != ImCover::Hidden;
        let split = self.settings.im_layout == ImLayout::Split;
        let vertical = self.settings.fs_layout == crate::app::FsLayout::Vertical;

        // Demand Motion for the blended mode and drive the single geometry
        // animation. The previous track's texture is held across changes.
        let dt = ui.ctx().input(|i| i.stable_dt);
        let track = self.now_playing_id();
        let motion_key = track.as_ref().map(|id| self.motion_cache_key(id));
        let blend_tex = if blended {
            motion_key
                .as_deref()
                .and_then(|key| self.motion_tex_forced(Slot::ImBg, key))
        } else {
            None
        };
        if blended && self.fs.blend_track != track {
            self.fs.blend_track = track;
            if self.fs.blend_mix > 0.01 {
                self.fs.blend_prev = self.fs.blend_last.take();
                self.fs.blend_swap = 0.0;
            } else {
                self.fs.blend_prev = None;
                self.fs.blend_swap = 1.0;
            }
        }
        if let Some(tex) = &blend_tex {
            self.fs.blend_last = Some(tex.clone());
        }
        let target = if blend_tex.is_some() || self.fs.blend_prev.is_some() {
            1.0
        } else {
            0.0
        };
        let step = dt / 0.45;
        self.fs.blend_mix = if self.fs.blend_mix < target {
            (self.fs.blend_mix + step).min(target)
        } else {
            (self.fs.blend_mix - step).max(target)
        };
        if (self.fs.blend_mix - target).abs() > 0.001 {
            ui.ctx().request_repaint();
        }
        if self.fs.blend_prev.is_some() {
            self.fs.blend_swap = (self.fs.blend_swap + dt / 0.5).min(1.0);
            if self.fs.blend_swap >= 1.0 {
                self.fs.blend_prev = None;
            } else {
                ui.ctx().request_repaint();
            }
        }
        if self.fs.blend_mix <= 0.001 {
            self.fs.blend_last = None;
            self.fs.blend_prev = None;
        }
        let mix = self.fs.blend_mix;
        if blended {
            self.fs_warm_meta(ui, &title, &artist, &album, mix);
        }

        let normal = immersive_rects(full, split, vertical, show_lyrics, cover_shown);
        let blend = blend_layout(full);
        let cover_rect = lerp_rect(normal.cover, blend.stage, mix);
        let meta_rect = lerp_rect(normal.meta, blend.meta, mix);
        let lyrics_rect = lerp_rect(normal.lyrics, blend.lyrics, mix);
        let bar_rect = lerp_rect(normal.bar, blend.bar, mix);
        let feather_w = blend.feather_w * mix;
        let vfeather = 0.18 * mix;
        let cover_dim = lerp(1.0, 0.78, mix);

        let feather_from = if cover_rect.width() > 0.0 {
            1.0 - (feather_w / cover_rect.width()).clamp(0.05, 1.0)
        } else {
            1.0
        };
        let motion_front = if !blended && self.settings.im_cover == ImCover::Animated {
            self.motion_cover(Slot::Im)
        } else {
            None
        };
        let need_still = cover_shown
            && motion_front.is_none()
            && (mix <= 0.001 || (self.fs.blend_last.is_none() && self.fs.blend_prev.is_none()));
        let still_tex = if need_still {
            art.as_deref().and_then(|a| {
                self.covers.pin(a, 600);
                if let Some(f) = &art_fallback {
                    self.covers.pin(f, 600);
                }
                let ctx = ui.ctx().clone();
                self.covers
                    .get_fallback(&ctx, &self.backend, a, art_fallback.as_deref(), 600)
            })
        } else {
            None
        };
        let t_cover = Instant::now();
        if cover_shown {
            if self.player.mix_vis.active && mix <= 0.001 {
                // Apple Music AutoMix fullscreen cover cross-dissolve + gentle depth glide.
                let blend = widgets::smoothstep(0.30, 0.70, self.player.mix_vis.progress);
                let ctx = ui.ctx().clone();
                let from_tex = self
                    .player
                    .mix_vis
                    .from_art
                    .as_deref()
                    .and_then(|u| self.covers.get(&ctx, &self.backend, u, 600))
                    .or_else(|| still_tex.clone());
                let to_tex = self
                    .player
                    .mix_vis
                    .to_art
                    .as_deref()
                    .and_then(|u| self.covers.get(&ctx, &self.backend, u, 600));
                if let Some(tex) = &from_tex {
                    let s = 1.0 - 0.04 * blend;
                    let r = Rect::from_center_size(
                        cover_rect.center() + vec2(-cover_rect.width() * 0.04 * blend, 0.0),
                        cover_rect.size() * s,
                    );
                    widgets::paint_cover_alpha(ui.painter(), r, tex, 20.0, 1.0 - blend);
                }
                if let Some(tex) = &to_tex {
                    let s = 1.04 - 0.04 * blend;
                    let r = Rect::from_center_size(
                        cover_rect.center() + vec2(cover_rect.width() * 0.04 * (1.0 - blend), 0.0),
                        cover_rect.size() * s,
                    );
                    widgets::paint_cover_alpha(ui.painter(), r, tex, 20.0, blend);
                }
            } else if let Some(tex) = motion_front {
                crate::widgets::paint_cover(ui.painter(), cover_rect, &tex, 20.0);
            } else if mix <= 0.001 {
                if let Some(tex) = still_tex {
                    crate::widgets::paint_cover(ui.painter(), cover_rect, &tex, 20.0);
                }
            } else if self.fs.blend_last.is_none() && self.fs.blend_prev.is_none() {
                // A Motion frame covers the still completely; only dissolve
                // the still when there is no video at all.
                if let Some(tex) = still_tex {
                    paint_feather_mesh(
                        ui.painter(),
                        cover_rect,
                        &tex,
                        feather_from,
                        vfeather,
                        mix * cover_dim,
                    );
                }
            }
        }
        let has_prev = self.fs.blend_prev.is_some();
        if let Some(tex) = self.fs.blend_prev.clone() {
            let old =
                cover_rect.translate(vec2(-cover_rect.width() * 0.08 * self.fs.blend_swap, 0.0));
            let alpha = mix * (1.0 - self.fs.blend_swap) * cover_dim;
            paint_feather_mesh(ui.painter(), old, &tex, feather_from, vfeather, alpha);
        }
        if let Some(tex) = self.fs.blend_last.clone() {
            // The incoming frame slides in from the right while the old one
            // leaves, so the crossfade reads as movement rather than a fade.
            let incoming = if has_prev {
                cover_rect.translate(vec2(
                    cover_rect.width() * 0.08 * (1.0 - self.fs.blend_swap),
                    0.0,
                ))
            } else {
                cover_rect
            };
            let alpha = mix * if has_prev { self.fs.blend_swap } else { 1.0 };
            paint_feather_mesh(
                ui.painter(),
                incoming,
                &tex,
                feather_from,
                vfeather,
                alpha * cover_dim,
            );
        }
        self.fs.cover_ms = lerp(self.fs.cover_ms, elapsed_ms(t_cover), 0.1);

        let t = Instant::now();
        let scrim_alpha = lerp(0.0, if self.fs.light { 225.0 } else { 190.0 }, mix);
        soft_corner_scrim(ui.painter(), full, scrim_alpha, mix);
        self.fs.scrim_ms = lerp(self.fs.scrim_ms, elapsed_ms(t), 0.1);

        let t = Instant::now();
        let (im_title, im_artist, im_album, im_meta_alpha, im_slide_y) =
            if self.player.mix_vis.active {
                let p = self.player.mix_vis.progress;
                if p < 0.50 {
                    let fade = 1.0 - widgets::smoothstep(0.40, 0.50, p);
                    (
                        self.player.mix_vis.from_title.clone(),
                        self.player.mix_vis.from_artist.clone(),
                        self.player.mix_vis.from_album.clone(),
                        fade,
                        -6.0 * (1.0 - fade),
                    )
                } else {
                    let fade = widgets::smoothstep(0.50, 0.62, p);
                    (
                        self.player.mix_vis.to_title.clone(),
                        self.player.mix_vis.to_artist.clone(),
                        self.player.mix_vis.to_album.clone(),
                        fade,
                        6.0 * (1.0 - fade),
                    )
                }
            } else {
                (title, artist, album, 1.0, 0.0)
            };
        self.render_im_meta(
            ui,
            meta_rect.translate(vec2(0.0, im_slide_y)),
            mix,
            &im_title,
            &im_artist,
            &im_album,
            im_meta_alpha,
        );
        self.fs.meta_ms = lerp(self.fs.meta_ms, elapsed_ms(t), 0.1);

        let t = Instant::now();
        if show_lyrics {
            let lyrics_alpha = if self.player.mix_vis.active {
                let p = self.player.mix_vis.progress;
                if p < 0.50 {
                    1.0 - widgets::smoothstep(0.05, 0.42, p)
                } else {
                    widgets::smoothstep(0.58, 0.92, p)
                }
            } else {
                1.0
            };
            if lyrics_alpha > 0.02 {
                ui.scope(|ui| {
                    ui.set_opacity(lyrics_alpha);
                    self.fs_lyrics(ui, lyrics_rect, pos_ms, mix < 0.5 && (!split || vertical));
                });
            }
        }
        self.fs.lyrics_ms = lerp(self.fs.lyrics_ms, elapsed_ms(t), 0.1);

        let t = Instant::now();
        self.fs_bar(ui, bar_rect, pos_ms, dur_ms, mix < 0.5);
        self.fs_close(ui, full);
        self.fs.bar_ms = lerp(self.fs.bar_ms, elapsed_ms(t), 0.1);
        if animating {
            ui.ctx().request_repaint();
        }
    }

    // -- shared pieces -------------------------------------------------------

    fn fs_close(&mut self, ui: &mut egui::Ui, full: Rect) {
        let rect = Rect::from_min_size(
            pos2(full.right() - 62.0, full.top() + 18.0),
            vec2(40.0, 40.0),
        );
        let resp = ui.interact(rect, ui.make_persistent_id("fs_close"), Sense::click());
        ui.painter()
            .rect_filled(rect, CornerRadius::from(20.0), c::PANEL2);
        icons::close(ui.painter(), rect, c::TEXT);
        let resp = resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Exit fullscreen (Esc)");
        if resp.clicked() {
            let ctx = ui.ctx().clone();
            self.exit_fullscreen(&ctx);
        }
    }

    /// Cover + title/artist/album head for the classic overlay.
    #[allow(clippy::too_many_arguments)]
    fn fs_head(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        title: &str,
        artist: &str,
        album: &str,
        cover: Option<&TextureHandle>,
        horizontal: bool,
    ) {
        let align = if horizontal {
            egui::Align::Min
        } else {
            egui::Align::Center
        };
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(align)),
        );
        let ui = &mut child;

        let side = if cover.is_some() {
            let cap = if horizontal { 360.0 } else { 340.0 };
            (rect.height() - 120.0)
                .min(rect.width() * 0.92)
                .clamp(72.0, cap)
        } else {
            0.0
        };
        let stack = side + if side > 0.0 { 118.0 } else { 90.0 };
        ui.add_space(((rect.height() - stack) * 0.5).max(0.0));
        if let Some(tex) = cover {
            let (r, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
            crate::widgets::paint_cover(ui.painter(), r, tex, 18.0);
            ui.add_space(22.0);
        }

        ui.add(egui::Label::new(
            RichText::new(title)
                .font(fonts::strong_font(30.0))
                .color(c::TEXT),
        ));
        ui.add_space(4.0);
        if !artist.is_empty() {
            let resp = ui
                .add(
                    egui::Label::new(RichText::new(artist).size(17.0).color(c::ACCENT2))
                        .sense(Sense::click()),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Open artist");
            if resp.hovered() {
                ui.painter().line_segment(
                    [resp.rect.left_bottom(), resp.rect.right_bottom()],
                    Stroke::new(1.0, c::ACCENT2),
                );
            }
            if resp.clicked() {
                let ctx = ui.ctx().clone();
                self.open_artist_by_name(&ctx, artist);
            }
            ui.add_space(8.0);
        }
        if !album.is_empty() {
            let resp = ui
                .add(
                    egui::Label::new(RichText::new(album).size(14.0).color(c::DIM))
                        .sense(Sense::click()),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Open album");
            if resp.hovered() {
                ui.painter().line_segment(
                    [resp.rect.left_bottom(), resp.rect.right_bottom()],
                    Stroke::new(1.0, c::ACCENT2),
                );
            }
            if resp.clicked() {
                let ctx = ui.ctx().clone();
                self.open_album_by_name(&ctx, artist, album);
            }
        }
    }

    /// The overlay lyrics pane is open for timed lines, plain text, a
    /// loading fetch, or a session error. A normal miss stays closed so
    /// the cover and titles recenter. An idle engine with no target
    /// stays hidden.
    fn fs_lyrics_open(&self) -> bool {
        if !self.settings.fs_lyrics {
            return false;
        }
        match self.lyrics.state() {
            LyricState::Lines | LyricState::Text => true,
            LyricState::Error(ref e) => {
                crate::views::lyric_notice(e) == crate::views::LyricNotice::Session
            }
            LyricState::Loading => self.lyrics.engine.track_id().is_some(),
        }
    }

    /// Karaoke lyrics pane for the overlay (centered or left-aligned).
    fn fs_lyrics(&mut self, ui: &mut egui::Ui, rect: Rect, pos_ms: u64, center: bool) {
        let align = if center {
            egui::Align::Center
        } else {
            egui::Align::Min
        };
        let state = self.lyrics.state();
        let focused = self.settings.lyrics_focus;
        let scroll_to = self.lyrics.take_pending_scroll();
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(align)),
        );
        let col_w = rect.width();
        let pad = rect.height() * 0.42;
        let mut lyrics_scroll = egui::ScrollArea::vertical()
            .id_salt("fs-lyrics")
            .max_height(rect.height());
        if focused {
            lyrics_scroll = lyrics_scroll
                .scroll_source(egui::scroll_area::ScrollSource::NONE)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
        }
        let seeks = lyrics_scroll
            .show(&mut child, |ui| match &state {
                LyricState::Loading => {
                    ui.add_space(pad);
                    crate::widgets::lyric_line_skeleton(ui);
                    Vec::new()
                }
                LyricState::Error(e) => {
                    crate::views::show_lyric_notice(ui, e);
                    Vec::new()
                }
                LyricState::Text => {
                    for para in self.lyrics.engine.text().split('\n') {
                        ui.label(
                            RichText::new(para)
                                .font(crate::fonts::strong_font(24.0))
                                .color(Color32::WHITE),
                        );
                    }
                    Vec::new()
                }
                LyricState::Lines => {
                    ui.add_space(pad);
                    let seeks = crate::views::lyric_lines(
                        ui,
                        &self.lyrics.engine,
                        focused,
                        pos_ms,
                        col_w,
                        scroll_to,
                        true,
                    );
                    ui.add_space(pad);
                    seeks
                }
            })
            .inner;
        let ctx = child.ctx().clone();
        let dur = self.fs_pos_dur().1;
        for ms in seeks {
            self.on_seek(&ctx, ms.min(dur));
        }
    }

    /// Metadata renderer shared by both layouts. Font sizes and alignment
    /// ease between the regular head and the blended bottom-left column.
    /// Rasterise the metadata font sizes the blended transition ramps
    /// through, one size per settled frame.
    ///
    /// egui rasterises glyphs into its atlas per *exact* pixel size, so each
    /// new size costs a one-frame stall (several ms in a debug build) right
    /// while the layout is moving. Warming the ramp while nothing animates
    /// keeps the transition itself at the display rate.
    fn fs_warm_meta(&mut self, ui: &egui::Ui, title: &str, artist: &str, album: &str, mix: f32) {
        const STEPS: u8 = 8; // 36→22 px in 2 px quantized steps
                             // Never compete with the animation, and never bloat the permanent font
                             // atlas with 36..24 px glyphs while already settled in blended mode.
        if mix > 0.001 {
            return;
        }
        let key = (title.to_owned(), artist.to_owned(), album.to_owned());
        if self.fs.meta_warm_key.as_ref() != Some(&key) {
            self.fs.meta_warm_key = Some(key);
            self.fs.meta_warm = 0;
        }
        let step = self.fs.meta_warm;
        if step >= STEPS {
            return;
        }
        self.fs.meta_warm = step + 1;
        let t = step as f32 / (STEPS - 1) as f32;
        let family = ui
            .style()
            .text_styles
            .get(&egui::TextStyle::Body)
            .map(|f| f.family.clone())
            .unwrap_or(egui::FontFamily::Proportional);
        let jobs = [
            (title, fonts::strong_font(qfont(lerp(36.0, 22.0, t)))),
            (
                artist,
                egui::FontId::new(qfont(lerp(18.0, 14.0, t)), family.clone()),
            ),
            (album, egui::FontId::new(qfont(lerp(14.0, 13.0, t)), family)),
        ];
        let ctx = ui.ctx().clone();
        ctx.fonts_mut(|f| {
            for (text, font) in &jobs {
                if !text.is_empty() {
                    let _ = f.layout_no_wrap((*text).to_owned(), font.clone(), c::TEXT);
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_im_meta(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        mix: f32,
        title: &str,
        artist: &str,
        album: &str,
        alpha: f32,
    ) {
        let alpha = alpha.clamp(0.0, 1.0);
        if alpha <= 0.01 {
            return;
        }
        let align = if mix < 0.5 {
            egui::Align::Center
        } else {
            egui::Align::Min
        };
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(align)),
        );
        let ui = &mut child;
        ui.add(egui::Label::new(
            RichText::new(title)
                .font(fonts::strong_font(qfont(lerp(36.0, 22.0, mix))))
                .color(c::TEXT.gamma_multiply(alpha)),
        ));
        if !artist.is_empty() {
            let resp = ui.add(
                egui::Label::new(
                    RichText::new(artist)
                        .size(qfont(lerp(18.0, 14.0, mix)))
                        .color(Color32::from_white_alpha(220).gamma_multiply(alpha)),
                )
                .sense(Sense::click()),
            );
            if resp.hovered() {
                ui.painter().line_segment(
                    [resp.rect.left_bottom(), resp.rect.right_bottom()],
                    Stroke::new(1.0, Color32::from_white_alpha(220).gamma_multiply(alpha)),
                );
            }
            if resp.clicked() {
                let ctx = ui.ctx().clone();
                self.open_artist_by_name(&ctx, artist);
            }
        }
        if !album.is_empty() {
            let resp = ui.add(
                egui::Label::new(
                    RichText::new(album)
                        .size(qfont(lerp(14.0, 13.0, mix)))
                        .color(
                            Color32::from_white_alpha(if mix > 0.5 { 190 } else { 153 })
                                .gamma_multiply(alpha),
                        ),
                )
                .sense(Sense::click()),
            );
            if resp.hovered() {
                ui.painter().line_segment(
                    [resp.rect.left_bottom(), resp.rect.right_bottom()],
                    Stroke::new(
                        1.0,
                        Color32::from_white_alpha(if mix > 0.5 { 190 } else { 153 })
                            .gamma_multiply(alpha),
                    ),
                );
            }
            if resp.clicked() {
                let ctx = ui.ctx().clone();
                self.open_album_by_name(&ctx, artist, album);
            }
        }
    }

    /// Overlay transport bar: prev / play-pause / next / mode / seek / vol.
    fn fs_bar(&mut self, ui: &mut egui::Ui, rect: Rect, pos_ms: u64, dur_ms: u64, glass: bool) {
        if glass {
            ui.painter().rect_filled(
                rect,
                CornerRadius::from(16.0),
                Color32::from_rgba_premultiplied(18, 18, 24, 140),
            );
            ui.painter().rect_stroke(
                rect,
                CornerRadius::from(16.0),
                egui::Stroke::new(1.0, Color32::from_white_alpha(26)),
                egui::StrokeKind::Inside,
            );
        }
        let inner = rect.shrink2(vec2(18.0, 8.0));
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let ui = &mut child;

        let have = self.player.report.is_some() || !self.player.queue.is_empty();
        let playing = self
            .player
            .report
            .as_ref()
            .map(|r| r.playing)
            .unwrap_or(false);
        let badge = if self.settings.loop_one {
            Some("1")
        } else if self.settings.infinite {
            Some("∞")
        } else {
            None
        };
        let mode_on = badge.is_some() || self.settings.loop_queue || self.settings.shuffle;

        ui.add_enabled_ui(have, |ui| {
            if icons::button(ui, vec2(40.0, 40.0), icons::previous, "Previous").clicked() {
                let ctx = ui.ctx().clone();
                self.on_prev(&ctx);
            }
            let play = if playing { icons::pause } else { icons::play };
            let tip = if playing { "Pause" } else { "Play" };
            if icons::button(ui, vec2(46.0, 46.0), play, tip).clicked() {
                let ctx = ui.ctx().clone();
                self.on_play_pause(&ctx);
            }
            if icons::button(ui, vec2(40.0, 40.0), icons::next, "Next").clicked() {
                let ctx = ui.ctx().clone();
                self.on_next(&ctx);
            }
            // Playback mode (off → loop-one → loop queue → infinite → shuffle).
            let (mrect, mresp) = ui.allocate_exact_size(vec2(36.0, 36.0), Sense::click());
            if mresp.hovered() {
                ui.painter()
                    .rect_filled(mrect, CornerRadius::from(18.0), c::PANEL2);
            }
            let mode_color = if mode_on { c::ACCENT2 } else { c::TEXT };
            if self.settings.shuffle {
                icons::shuffle(ui.painter(), mrect, mode_color);
            } else {
                icons::loop_icon(ui.painter(), mrect, mode_color, badge);
            }
            let tip = if self.settings.loop_one {
                "Playback mode: loop one (click for loop queue)"
            } else if self.settings.loop_queue {
                "Playback mode: loop queue (click for infinite queue)"
            } else if self.settings.infinite {
                "Playback mode: infinite queue (click for shuffle)"
            } else if self.settings.shuffle {
                "Playback mode: shuffle (click for off)"
            } else {
                "Playback mode: off (click for loop one)"
            };
            if mresp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip)
                .clicked()
            {
                self.cycle_mode();
            }
        });

        // Position / seek / duration (or animated Apple Music "Mixing" bar).
        ui.add_space(12.0);
        if self.player.mix_vis.active {
            ui.label(
                RichText::new("Mixing")
                    .size(12.0)
                    .strong()
                    .color(c::ACCENT2),
            );
            let seek_w = (ui.available_width() - 200.0).max(120.0);
            let (bar_rect, _) = ui.allocate_exact_size(vec2(seek_w, 16.0), Sense::hover());
            let t = ui.input(|i| i.time);
            widgets::paint_mixing_bar(ui.painter(), bar_rect, self.player.mix_vis.progress, t);
            ui.label(
                RichText::new(widgets::fmt_time(dur_ms))
                    .size(12.0)
                    .color(c::DIM)
                    .monospace(),
            );
        } else {
            ui.label(
                RichText::new(widgets::fmt_time(pos_ms))
                    .size(12.0)
                    .color(c::DIM)
                    .monospace(),
            );
            let seek_w = (ui.available_width() - 200.0).max(120.0);
            if !self.player.seeking {
                self.seek = if dur_ms > 0 {
                    (pos_ms as f32 / dur_ms as f32 * 1000.0).clamp(0.0, 1000.0)
                } else {
                    0.0
                };
            }
            ui.scope(|ui| {
                ui.spacing_mut().slider_width = seek_w;
                let resp = ui.add_enabled(
                    dur_ms > 0,
                    egui::Slider::new(&mut self.seek, 0.0..=1000.0).show_value(false),
                );
                // Named for screen readers (see the player bar's seek slider).
                let resp = resp.on_hover_text("Seek");
                if resp.drag_started() {
                    self.player.seeking = true;
                }
                if resp.drag_stopped() && self.player.seeking {
                    self.player.seeking = false;
                    let ms = (self.seek / 1000.0 * dur_ms as f32) as u64;
                    let ctx = ui.ctx().clone();
                    self.on_seek(&ctx, ms);
                }
            });
            ui.label(
                RichText::new(widgets::fmt_time(dur_ms))
                    .size(12.0)
                    .color(c::DIM)
                    .monospace(),
            );
        }

        // Volume.
        ui.add_space(6.0);
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = 90.0;
            ui.add(egui::Slider::new(&mut self.settings.volume, 0.0..=100.0).show_value(false))
                .on_hover_text("Volume");
        });
    }

    /// Immersive scrim: vertical black readability gradient + (non-dynamic)
    /// a diagonal palette wash through im1/im2 (old `#imScrim`).
    fn fs_scrim(&self, ui: &egui::Ui, full: Rect, dim: f32, dynamic: bool) {
        let top = Color32::from_black_alpha((dim * 0.55 * 255.0) as u8);
        let mid = Color32::from_black_alpha((dim * 0.25 * 255.0) as u8);
        let bot = Color32::from_black_alpha((dim * 0.72 * 255.0) as u8);
        linear_gradient(
            ui.painter(),
            full,
            std::f32::consts::FRAC_PI_2,
            &[(0.0, top), (0.35, mid), (1.0, bot)],
        );
        if dynamic {
            // Dynamic mode paints no palette wash (the canvas is the art).
            return;
        }
        let w1 = self.fs.palette_color(0).gamma_multiply(0.55);
        let w2 = self.fs.palette_color(1).gamma_multiply(0.65);
        linear_gradient(
            ui.painter(),
            full,
            -std::f32::consts::FRAC_PI_4,
            &[(0.0, w1), (1.0, w2)],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bilinear interpolation over the transition grid must land within one
    /// 8-bit step of the exact smoothstep ramp, or the stage edge would show
    /// banding. Guards the grid resolution picked in `paint_feather_mesh`.
    #[test]
    fn feather_mesh_grid_is_alpha_accurate() {
        let (from, vfeather) = (0.55, 0.18);
        let xs = h_ramp(from, 40);
        let ys = v_ramp(vfeather, 14);

        // Bilinear lookup of the grid value at `t`.
        let sample = |ramp: &[(f32, f32)], t: f32| -> f32 {
            let last = ramp.len() - 1;
            for (i, next) in ramp.iter().enumerate().skip(1) {
                if t <= next.0 || i == last {
                    let prev = ramp[i - 1];
                    let span = next.0 - prev.0;
                    let k = if span > 0.0 {
                        ((t - prev.0) / span).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    return prev.1 + (next.1 - prev.1) * k;
                }
            }
            1.0
        };

        let mut worst = 0.0f32;
        for i in 0..=400 {
            let tx = i as f32 / 400.0;
            for j in 0..=400 {
                let ty = j as f32 / 400.0;
                // Exact ramp: opaque left of the feather, smoothstep inside.
                let ax = if tx <= from {
                    1.0
                } else {
                    1.0 - smooth01((tx - from) / (1.0 - from))
                };
                let ay = if ty < vfeather {
                    smooth01(ty / vfeather)
                } else if ty > 1.0 - vfeather {
                    smooth01((1.0 - ty) / vfeather)
                } else {
                    1.0
                };
                let err = (sample(&xs, tx) * sample(&ys, ty) - ax * ay).abs();
                worst = worst.max(err);
            }
        }
        assert!(worst * 255.0 < 1.1, "alpha error {:.2}/255", worst * 255.0);
    }

    #[test]
    fn blend_layout_pins_stage_left_and_keeps_lyrics_right() {
        let full = Rect::from_min_size(Pos2::ZERO, vec2(1600.0, 900.0));
        let layout = blend_layout(full);
        assert_eq!(layout.stage.left(), full.left());
        assert_eq!(layout.stage.top(), full.top());
        assert_eq!(layout.stage.bottom(), full.bottom());
        assert!((layout.stage.width() - 864.0).abs() < 0.01);
        assert!((layout.feather_w - 388.8).abs() < 0.01);
        assert!(layout.lyrics.left() > layout.stage.left());
        assert!(layout.lyrics.right() <= full.right());
        assert!(layout.meta.bottom() <= full.bottom());
        assert!(layout.meta.left() >= full.left());
    }

    #[test]
    fn blend_layout_clamps_padding_on_narrow_windows() {
        let full = Rect::from_min_size(Pos2::ZERO, vec2(620.0, 480.0));
        let layout = blend_layout(full);
        assert!(layout.stage.width() > 0.0);
        assert!(layout.lyrics.right() <= full.right());
        assert!(layout.meta.right() <= full.right());
    }

    #[test]
    fn ease_in_out_quad_matches_old_tween() {
        assert!((ease_in_out_quad(0.0) - 0.0).abs() < 1e-6);
        assert!((ease_in_out_quad(0.5) - 0.5).abs() < 1e-6);
        assert!((ease_in_out_quad(1.0) - 1.0).abs() < 1e-6);
        // Symmetric + monotonic ramp.
        assert!(ease_in_out_quad(0.25) < 0.5);
        assert!(ease_in_out_quad(0.75) > 0.5);
        assert!((ease_in_out_quad(0.25) + ease_in_out_quad(0.75) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn sample_ramp_interpolates_between_stops() {
        let stops = [(0.0, Color32::BLACK), (1.0, Color32::WHITE)];
        assert_eq!(sample_ramp(&stops, 0.0), Color32::BLACK);
        assert_eq!(sample_ramp(&stops, 1.0), Color32::WHITE);
        let mid = sample_ramp(&stops, 0.5);
        let [r, g, b, _] = mid.to_array();
        assert!((r as i32 - 128).abs() < 3, "mid r={r}");
        assert_eq!(r, g);
        assert_eq!(g, b);
    }

    #[test]
    fn palette_tween_reaches_target_and_stops() {
        let mut fs = ImmersiveUi::default();
        let pal = CoverPalette {
            colors: vec![[10.0, 20.0, 30.0]],
            avg_rgb: [0.1, 0.1, 0.1],
            avg_lum: 0.1,
            light: false,
        };
        fs.note_art(Some("art://a"), Some(&pal));
        assert!(fs.tween.is_some());
        // The tween is wall-clock driven; backdate the start so a single
        // tick lands past the duration and snaps to the target.
        if let Some(t) = fs.tween.as_mut() {
            t.2 = Instant::now() - std::time::Duration::from_millis(2000);
        }
        assert!(!fs.tick());
        // Every slot cycled to the single extracted color.
        for slot in &fs.render {
            assert_eq!(*slot, [10.0, 20.0, 30.0]);
        }
        // Once done, the tween is cleared and further ticks are no-ops.
        assert!(fs.tween.is_none());
        assert!(!fs.tick());
        // Re-note of the same art is a no-op.
        fs.note_art(Some("art://a"), Some(&pal));
        assert!(fs.tween.is_none());
    }

    #[test]
    fn light_bg_boosts_dim_except_dynamic() {
        let mut fs = ImmersiveUi::default();
        let pal = CoverPalette {
            colors: vec![[240.0, 240.0, 240.0]],
            avg_rgb: [0.9, 0.9, 0.9],
            avg_lum: 0.8,
            light: true,
        };
        fs.note_art(Some("art://pale"), Some(&pal));
        assert!((fs.dim(0.55, false) - 0.77).abs() < 1e-4);
        assert!((fs.dim(0.55, true) - 0.55).abs() < 1e-4);
    }

    #[test]
    fn near_white_cover_dims_only_the_background() {
        assert_eq!(background_gain([1.0, 1.0, 1.0], 1.0), 0.55);
        assert_eq!(background_gain([0.86, 0.86, 0.86], 0.7), 0.55);
        // Warm sunset: readable already, left alone.
        assert_eq!(background_gain([0.77, 0.64, 0.45], 0.5), 1.0);
        assert_eq!(background_gain([0.8, 0.12, 0.1], 0.3), 1.0);
        assert_eq!(background_gain([0.1, 0.1, 0.1], 0.08), 1.0);
    }

    #[test]
    fn white_cover_gain_eases_with_the_palette() {
        let mut fs = ImmersiveUi::default();
        let pal = CoverPalette {
            colors: vec![[250.0, 250.0, 250.0]],
            avg_rgb: [0.98, 0.98, 0.98],
            avg_lum: 0.95,
            light: true,
        };
        fs.note_art(Some("art://white"), Some(&pal));
        assert!((fs.bg_gain - 1.0).abs() < 1e-5);
        if let Some(t) = fs.tween.as_mut() {
            t.2 = Instant::now() - std::time::Duration::from_millis(2000);
        }
        assert!(!fs.tick());
        assert!((fs.bg_gain - 0.55).abs() < 1e-5);
    }

    #[test]
    fn flow_seeds_blobs_per_track() {
        let mut fs = ImmersiveUi::default();
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
        fs.seed_flow(Some("track-1"), rect);
        let n = fs.blobs().len();
        assert!((8..=12).contains(&n), "blob count {n}");
        // Same track keeps the same composition (base positions stable).
        let first_base = fs.blobs()[0].base;
        fs.tick_flow(Some("track-1"), rect);
        assert_eq!(fs.blobs()[0].base, first_base);
        // A new track reseeds (count varies 8–12 but stays in range).
        fs.tick_flow(Some("track-2"), rect);
        let n2 = fs.blobs().len();
        assert!((8..=12).contains(&n2), "reseeded blob count {n2}");
    }
}
