//! Painter-drawn glyphs and small graphics helpers.
//!
//! egui ships no icon set, and relying on symbol glyphs (`⏮`, `♪`, …)
//! being present in whatever system font happens to be loaded is fragile —
//! so every chrome/transport icon is drawn from geometric primitives.

use egui::epaint::{Mesh, Vertex};
use egui::{pos2, Align2, Color32, CornerRadius, Painter, Pos2, Rect, Sense, Stroke, Ui, Vec2};

use crate::fonts;
use crate::theme::c;

/// A small clickable icon button with a circular hover background.
pub fn button(
    ui: &mut Ui,
    size: Vec2,
    draw: impl FnOnce(&Painter, Rect, Color32),
    tooltip: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let interactive = resp.enabled();
    if interactive && resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::from(size.y.min(size.x) / 2.0),
            c::PANEL2,
        );
    }
    let color = if interactive { c::TEXT } else { c::DIM };
    draw(ui.painter(), rect, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

// ---------------------------------------------------------------------------
// Transport & chrome glyphs (Font Awesome Free solid)
// ---------------------------------------------------------------------------

fn fa(painter: &Painter, rect: Rect, color: Color32, cp: u32, scale: f32) {
    let Some(ch) = char::from_u32(cp) else {
        return;
    };
    let size = rect.height().min(rect.width()) * scale;
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        ch.to_string(),
        fonts::icon_font(size),
        color,
    );
}

pub fn play(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0x25B6, 0.52);
}

pub fn pause(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0x23F8, 0.52);
}

pub fn previous(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF048, 0.48);
}

pub fn next(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF051, 0.48);
}

/// Playback-mode loop arrows with an optional `1` / `∞` badge in the middle.
pub fn loop_icon(painter: &Painter, rect: Rect, color: Color32, badge: Option<&str>) {
    fa(painter, rect, color, 0xF363, 0.50);
    if let Some(b) = badge {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            b,
            fonts::strong_font((rect.height() * 0.32).max(9.0)),
            color,
        );
    }
}

/// Shuffle: two crossing track arrows (fa-shuffle).
pub fn shuffle(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF074, 0.50);
}

/// Queue list with a play triangle (was the SVG in the player bar).
pub fn queue_list(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF0CA, 0.50);
}

/// Several people — the jam button.
pub fn users(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF0C0, 0.50);
}

pub fn copy(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF0C5, 0.50);
}

pub fn check(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF00C, 0.50);
}

pub fn link(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF0C1, 0.48);
}

pub fn fullscreen(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF424, 0.48);
}

pub fn volume(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF028, 0.50);
}

pub fn search(painter: &Painter, rect: Rect, color: Color32) {
    let r = rect.shrink(3.0);
    let center = pos2(r.left() + r.width() * 0.40, r.top() + r.height() * 0.40);
    painter.circle_stroke(center, r.width() * 0.28, Stroke::new(1.8, color));
    painter.line_segment(
        [
            pos2(center.x + r.width() * 0.22, center.y + r.height() * 0.22),
            pos2(r.right(), r.bottom()),
        ],
        Stroke::new(2.0, color),
    );
}

pub fn close(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF00D, 0.48);
}

/// Music note for the idle player-bar cover placeholder.
pub fn music_note(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF001, 0.46);
}

/// Sidebar glyphs (Font Awesome Free solid, private-use codepoints).
pub fn house(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF015, 0.58);
}

pub fn playlist(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF022, 0.56);
}

pub fn download(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF019, 0.56);
}

pub fn folder(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF07B, 0.58);
}

pub fn microphone(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF130, 0.56);
}

pub fn gear(painter: &Painter, rect: Rect, color: Color32) {
    fa(painter, rect, color, 0xF013, 0.56);
}

/// Two intersecting fade curves (smooth track transitions).
pub fn transitions(painter: &Painter, rect: Rect, color: Color32) {
    let r = rect.shrink(9.0);
    let w = r.width();
    let h = r.height();
    let stroke = Stroke::new(1.7, color);
    // Outgoing fade-down curve (top-left → bottom-right)
    let down = [
        pos2(r.left(), r.top() + h * 0.12),
        pos2(r.left() + w * 0.35, r.top() + h * 0.18),
        pos2(r.left() + w * 0.65, r.bottom() - h * 0.18),
        pos2(r.right(), r.bottom() - h * 0.12),
    ];
    // Incoming fade-up curve (bottom-left → top-right)
    let up = [
        pos2(r.left(), r.bottom() - h * 0.12),
        pos2(r.left() + w * 0.35, r.bottom() - h * 0.18),
        pos2(r.left() + w * 0.65, r.top() + h * 0.18),
        pos2(r.right(), r.top() + h * 0.12),
    ];
    painter.add(egui::Shape::line(down.to_vec(), stroke));
    painter.add(egui::Shape::line(up.to_vec(), stroke));
}

/// Icon button that stays filled while `active` (the queue toggle).
pub fn button_active(
    ui: &mut Ui,
    size: Vec2,
    draw: impl FnOnce(&Painter, Rect, Color32),
    tooltip: &str,
    active: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let interactive = resp.enabled();
    if interactive && (active || resp.hovered()) {
        ui.painter().rect_filled(
            rect,
            CornerRadius::from(size.y.min(size.x) / 2.0),
            c::PANEL2,
        );
    }
    let color = if !interactive {
        c::DIM
    } else if active {
        c::ACCENT2
    } else {
        c::TEXT
    };
    draw(ui.painter(), rect, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .accessible_name(tooltip)
}

// ---------------------------------------------------------------------------
// Gradients & tiles
// ---------------------------------------------------------------------------

fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

/// A rounded rect filled with a top-left → bottom-right gradient
/// (matches the CSS `linear-gradient(135deg, …)` fallback tiles).
///
/// Per-corner radii `[tl, tr, br, bl]` let the art area of a card sit flush
/// against the card body while staying rounded on top.
pub fn gradient_rounded_rect(
    painter: &Painter,
    rect: Rect,
    radii: [f32; 4],
    from: Color32,
    to: Color32,
) {
    const SEG: usize = 6;
    let (w, h) = (rect.width(), rect.height());
    if w <= 0.5 || h <= 0.5 {
        return;
    }
    let (l, t, r, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let max_r = (w / 2.0).min(h / 2.0);
    let radii: [f32; 4] = radii.map(|x| x.min(max_r));

    // Corner arc centers, in ring order (TL, TR, BR, BL), clockwise on
    // screen. Angles are sampled in screen space (y grows downwards).
    let centers = [
        pos2(l + radii[0], t + radii[0]),
        pos2(r - radii[1], t + radii[1]),
        pos2(r - radii[2], b - radii[2]),
        pos2(l + radii[3], b - radii[3]),
    ];
    let arcs = [
        (std::f32::consts::PI, std::f32::consts::FRAC_PI_2),
        (
            std::f32::consts::FRAC_PI_2 * 3.0,
            std::f32::consts::FRAC_PI_2,
        ),
        (0.0, std::f32::consts::FRAC_PI_2),
        (std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2),
    ];

    let mut ring: Vec<(Pos2, Color32)> = Vec::with_capacity(4 * (SEG + 1));
    let diag = |p: Pos2| (((p.x - l) / w) + ((p.y - t) / h)) / 2.0;
    for (i, center) in centers.iter().enumerate() {
        let radius = radii[i];
        if radius < 0.5 {
            // Degenerate corner: push the two tangent points so the ring
            // still traces the rectangle.
            let corners = [pos2(l, t), pos2(r, t), pos2(r, b), pos2(l, b)];
            ring.push((corners[i], lerp(from, to, diag(corners[i]))));
            continue;
        }
        let (a0, sweep) = arcs[i];
        for s in 0..=SEG {
            let a = a0 + sweep * s as f32 / SEG as f32;
            let p = pos2(center.x + radius * a.cos(), center.y + radius * a.sin());
            ring.push((p, lerp(from, to, diag(p))));
        }
    }

    let center_pos = rect.center();
    let mut mesh = Mesh::default();
    // The default mesh texture is the font atlas. Solid color lives only
    // at WHITE_UV; any other coordinate samples a glyph and shows up as
    // colored dots on the tile.
    let uv = egui::epaint::WHITE_UV;
    mesh.vertices.push(Vertex {
        pos: center_pos,
        uv,
        color: lerp(from, to, diag(center_pos)),
    });
    for (p, color) in &ring {
        mesh.vertices.push(Vertex {
            pos: *p,
            uv,
            color: *color,
        });
    }
    let n = ring.len() as u32;
    for i in 0..n {
        let a = 1 + i;
        let bidx = 1 + ((i + 1) % n);
        mesh.indices.extend_from_slice(&[0, a, bidx]);
    }
    painter.add(mesh);
}

/// Gradient fallback tile with a big initial (album/playlist art placeholder).
pub fn letter_tile(painter: &Painter, rect: Rect, radii: [f32; 4], letter: char) {
    gradient_rounded_rect(painter, rect, radii, c::ACCENT, c::ACCENT2);
    let size = (rect.height() * 0.40).clamp(8.0, 400.0);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        letter.to_ascii_uppercase().to_string(),
        fonts::strong_font(size),
        c::WHITE,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Context};

    #[test]
    fn gradient_tile_samples_only_the_white_pixel() {
        let ctx = Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 200.0),
            )),
            ..Default::default()
        };
        let mut found = false;
        let mut out = ctx.run_ui(input, |ui| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(48.0, 48.0));
            gradient_rounded_rect(ui.painter(), rect, [8.0; 4], Color32::RED, Color32::BLUE);
        });
        for clipped in &out.shapes {
            let egui::Shape::Mesh(mesh) = &clipped.shape else {
                continue;
            };
            found = true;
            for vertex in &mesh.vertices {
                assert_eq!(vertex.uv, egui::epaint::WHITE_UV);
            }
        }
        out.textures_delta.clear();
        assert!(found, "the gradient tile did not paint a mesh");
    }
}
