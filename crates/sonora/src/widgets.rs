//! Shared building blocks: headings, track rows, cards, truncation.

use egui::epaint::{Mesh, Vertex};
use egui::text::LayoutJob;
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, FontId, Margin, Painter, Pos2, Rect, RichText,
    Sense, Stroke, TextureHandle, Ui,
};

use crate::fonts;
use crate::icons;
use crate::theme::c;

/// `m:ss` time formatting (matches the old `fmtTime`).
pub fn fmt_time(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Section heading (old `.view h2`).
pub fn h2(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(fonts::strong_font(20.0))
            .color(c::TEXT),
    );
}

/// Sub-section heading (old `.view h3`: uppercase, dim, small).
pub fn h3(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .font(fonts::strong_font(13.0))
            .color(c::DIM),
    );
}

/// Dim secondary text.
pub fn hint(ui: &mut Ui, text: &str) -> egui::Response {
    ui.label(RichText::new(text).size(13.0).color(c::DIM))
}

/// Layout one line of text, elided with `…` when wider than `max_width`.
pub fn paint_truncated(
    painter: &egui::Painter,
    text: &str,
    font_id: FontId,
    pos: Pos2,
    max_width: f32,
    color: Color32,
) {
    let mut job = LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat {
            font_id,
            color,
            ..Default::default()
        },
    );
    truncate_job(&mut job, max_width);
    let galley = painter.layout_job(job);
    painter.galley(pos, galley, color);
}

/// Restrict a job to a single elided row.
pub fn truncate_job(job: &mut LayoutJob, max_width: f32) {
    job.wrap.max_width = max_width.max(1.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
}

/// Column geometry of the old `.track` grid:
/// `40px num | 44px art | 1fr title | auto duration`, gap 10, padding 7/8.
const NUM_COL: f32 = 40.0;
const ART: f32 = 44.0;
const ROW_GAP: f32 = 10.0;
const ROW_H: f32 = 58.0;

/// One row of a track list (browse, search, album, playlist, queue).
#[derive(Clone, Default)]
pub struct TrackRow {
    pub num: Option<u32>,
    pub letter: Option<char>,
    /// Cover texture once `Covers` resolved it; `None` keeps the tile.
    pub cover: Option<TextureHandle>,
    pub title: String,
    /// Combined subtitle when artist and album are not separate links.
    pub sub: String,
    /// Clickable artist. Empty keeps [`Self::sub`].
    pub artist: String,
    /// Clickable album. Empty keeps [`Self::sub`] when artist is empty too.
    pub album: String,
    pub duration: Option<String>,
    pub unavailable: bool,
    pub current: bool,
    pub saved: bool,
    pub pending: bool,
    pub failed: bool,
    pub radio: bool,
    /// "Added by …" suffix on a shared jam row. Empty hides it.
    pub added_by: String,
}

impl TrackRow {
    /// Simple numbered row: `1 · Title — Artist`, `3:41`.
    pub fn simple(num: u32, title: &str, sub: &str, secs: u64) -> Self {
        Self {
            num: Some(num),
            letter: title.trim().chars().next(),
            title: title.to_owned(),
            sub: sub.to_owned(),
            duration: Some(fmt_time(secs * 1000)),
            ..Default::default()
        }
    }
}

/// Which part of a track row was clicked. The row itself still plays;
/// the artist and album names open their pages and do not.
pub struct TrackRowHit {
    pub response: egui::Response,
    /// Specific artist name clicked when the row has multiple artists.
    pub artist_clicked: Option<String>,
    pub album_clicked: bool,
}

/// Split Apple Music's combined artist field (`A & B`) into separate
/// clickable names, trimming blank pieces.
pub fn artist_names(artist: &str) -> Vec<&str> {
    let artist = artist.trim();
    if artist.is_empty() {
        return Vec::new();
    }
    let names: Vec<&str> = artist
        .split(" & ")
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        vec![artist]
    } else {
        names
    }
}

/// Lay out artist names as separate links starting at `pos`, scaling or
/// truncating to fit `max_width`. Returns the name of the clicked artist.
pub fn paint_artist_links(
    ui: &Ui,
    id: egui::Id,
    pos: Pos2,
    max_width: f32,
    artist: &str,
    font: FontId,
    color: Color32,
) -> Option<String> {
    let names = artist_names(artist);
    if names.is_empty() || max_width <= 0.0 {
        return None;
    }
    let sep = " & ";
    let painter = ui.painter();
    let sep_w = text_width(painter, sep, font.clone());
    let widths: Vec<f32> = names
        .iter()
        .map(|name| text_width(painter, name, font.clone()))
        .collect();
    let natural_total: f32 =
        widths.iter().sum::<f32>() + sep_w * names.len().saturating_sub(1) as f32;
    let h = painter
        .layout_no_wrap("Ag".to_owned(), font.clone(), color)
        .size()
        .y;
    let scale = if natural_total > max_width && natural_total > 0.0 {
        max_width / natural_total
    } else {
        1.0
    };
    let mut x = pos.x;
    let mut clicked = None;
    for (i, name) in names.iter().enumerate() {
        let w = widths[i] * scale;
        if w > 0.0 {
            let rect = Rect::from_min_size(pos2(x, pos.y), vec2(w, h));
            if text_link(
                ui,
                id.with(i),
                rect,
                name,
                font.clone(),
                color,
                "Open artist",
            ) {
                clicked = Some((*name).to_owned());
            }
            x += w;
        }
        if i + 1 < names.len() {
            let sw = sep_w * scale;
            ui.painter()
                .text(pos2(x, pos.y), Align2::LEFT_TOP, sep, font.clone(), color);
            x += sw;
        }
    }
    clicked
}

/// One row of clickable artist links sized to its text (or capped to the
/// available width). Returns the clicked artist name.
pub fn artist_links(ui: &mut Ui, artist: &str, font: FontId, color: Color32) -> Option<String> {
    let names = artist_names(artist);
    if names.is_empty() {
        return None;
    }
    let painter = ui.painter();
    let sep = " & ";
    let sep_w = text_width(painter, sep, font.clone());
    let natural_total: f32 = names
        .iter()
        .map(|name| text_width(painter, name, font.clone()))
        .sum::<f32>()
        + sep_w * names.len().saturating_sub(1) as f32;
    let h = painter
        .layout_no_wrap("Ag".to_owned(), font.clone(), color)
        .size()
        .y;
    let width = natural_total.min(ui.available_width().max(1.0));
    let (rect, _) = ui.allocate_exact_size(vec2(width, h), Sense::hover());
    let id = ui.scope_id().with(("artist-links", ui.next_auto_id()));
    paint_artist_links(ui, id, rect.left_top(), width, artist, font, color)
}

pub fn track_row(ui: &mut Ui, row: &TrackRow) -> TrackRowHit {
    let (rect, resp) =
        ui.allocate_exact_size(vec2(ui.available_width().max(1.0), ROW_H), Sense::click());
    let painter = ui.painter();
    let cy = rect.center().y;

    if resp.hovered() || row.current {
        painter.rect_filled(
            Rect::from_min_size(
                pos2(rect.left(), rect.top() + 2.0),
                vec2(rect.width(), ROW_H - 4.0),
            ),
            CornerRadius::from(8.0),
            c::PANEL2,
        );
    }
    if row.current {
        painter.rect_filled(
            Rect::from_min_size(pos2(rect.left(), rect.top() + 8.0), vec2(3.0, ROW_H - 16.0)),
            2.0,
            c::ACCENT2,
        );
    }

    let (title_c, sub_c) = if row.unavailable {
        (c::DIM, c::DIM)
    } else {
        (c::TEXT, c::DIM)
    };

    // Number, or a play glyph for the current row.
    if row.current {
        icons::play(
            painter,
            Rect::from_center_size(pos2(rect.left() + 16.0, cy), vec2(20.0, 20.0)),
            c::ACCENT2,
        );
    } else if let Some(n) = row.num {
        painter.text(
            pos2(rect.left() + NUM_COL - 6.0, cy),
            Align2::RIGHT_CENTER,
            n.to_string(),
            fonts::body_font(13.0),
            c::DIM,
        );
    }

    // Artwork: cover texture when it landed, letter tile until then.
    let art_x = rect.left() + NUM_COL + ROW_GAP;
    let art_rect = Rect::from_min_size(pos2(art_x, cy - ART / 2.0), vec2(ART, ART));
    if let Some(tex) = &row.cover {
        paint_cover(painter, art_rect, tex, 6.0);
    } else if let Some(letter) = row.letter {
        icons::letter_tile(painter, art_rect, [6.0; 4], letter);
    } else {
        painter.rect_filled(art_rect, 6.0, c::PANEL2);
    }
    if row.unavailable {
        painter.rect_filled(
            art_rect,
            6.0,
            Color32::from_rgba_premultiplied(0x14, 0x14, 0x19, 150),
        );
    }

    // Title (+ optional " · radio" suffix) and sub line.
    let title_x = art_rect.right() + ROW_GAP;
    let right_x = rect.right() - 8.0;
    let dur_w = if row.duration.is_some() { 46.0 } else { 0.0 };
    let mark = if row.saved {
        Some("↓")
    } else if row.pending {
        Some("…")
    } else if row.failed {
        Some("×")
    } else {
        None
    };
    let saved_w = if mark.is_some() { 18.0 } else { 0.0 };
    let text_w = (right_x - dur_w - saved_w - title_x - 8.0).max(20.0);

    let mut job = LayoutJob::default();
    job.append(
        &row.title,
        0.0,
        egui::TextFormat {
            font_id: fonts::body_font(14.0),
            color: title_c,
            ..Default::default()
        },
    );
    if row.radio {
        job.append(
            " · radio",
            0.0,
            egui::TextFormat {
                font_id: fonts::body_font(11.0),
                color: c::DIM,
                ..Default::default()
            },
        );
    }
    if !row.added_by.is_empty() {
        job.append(
            &format!(" · {}", row.added_by),
            0.0,
            egui::TextFormat {
                font_id: fonts::body_font(11.0),
                color: c::ACCENT2,
                ..Default::default()
            },
        );
    }
    truncate_job(&mut job, text_w);
    let galley = painter.layout_job(job);
    painter.galley(pos2(title_x, cy - 15.0), galley, title_c);

    let (artist_clicked, album_clicked) =
        paint_sub_line(ui, resp.id, pos2(title_x, cy + 3.0), text_w, row, sub_c);

    if let Some(mark) = mark {
        painter.text(
            pos2(right_x - dur_w - 4.0, cy),
            Align2::RIGHT_CENTER,
            mark,
            fonts::body_font(13.0),
            c::ACCENT2,
        );
    }
    if let Some(d) = &row.duration {
        painter.text(
            pos2(right_x, cy),
            Align2::RIGHT_CENTER,
            d,
            fonts::body_font(12.0),
            c::DIM,
        );
    }

    TrackRowHit {
        response: resp.on_hover_cursor(egui::CursorIcon::PointingHand),
        artist_clicked,
        album_clicked,
    }
}

/// Share `max_width` between an artist and an album, keeping the separator.
fn sub_widths(artist: f32, sep: f32, album: f32, max_width: f32) -> (f32, f32) {
    let max_width = max_width.max(0.0);
    if artist <= 0.0 {
        return (0.0, album.min(max_width));
    }
    if album <= 0.0 {
        return (artist.min(max_width), 0.0);
    }
    let budget = (max_width - sep.min(max_width)).max(0.0);
    if artist + album <= budget {
        return (artist, album);
    }
    let half = budget / 2.0;
    if artist <= half {
        return (artist, (budget - artist).max(0.0));
    }
    if album <= half {
        return ((budget - album).max(0.0), album);
    }
    (half, (budget - half).max(0.0))
}

fn text_width(painter: &Painter, text: &str, font: FontId) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    painter
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER)
        .size()
        .x
}

/// Artist names and album as separate links (`Artist1 & Artist2 · Album`).
/// A row that only has `sub` stays one plain line.
fn paint_sub_line(
    ui: &Ui,
    row_id: egui::Id,
    pos: Pos2,
    max_width: f32,
    row: &TrackRow,
    color: Color32,
) -> (Option<String>, bool) {
    let artists = artist_names(&row.artist);
    let album = row.album.trim();
    let font = fonts::body_font(12.0);
    if artists.is_empty() && album.is_empty() {
        paint_truncated(ui.painter(), &row.sub, font, pos, max_width, color);
        return (None, false);
    }
    let painter = ui.painter();
    let artist_sep_w = text_width(painter, " & ", font.clone());
    let artist_w: f32 = artists
        .iter()
        .map(|name| text_width(painter, name, font.clone()))
        .sum::<f32>()
        + artist_sep_w * artists.len().saturating_sub(1) as f32;
    let sep = if artists.is_empty() || album.is_empty() {
        ""
    } else {
        " · "
    };
    let sep_w = text_width(painter, sep, font.clone());
    let (artist_w, album_w) = sub_widths(
        artist_w,
        sep_w,
        text_width(painter, album, font.clone()),
        max_width,
    );
    let h = 16.0;
    let mut x = pos.x;
    let artist_clicked = if artist_w > 0.0 {
        let clicked = paint_artist_links(
            ui,
            row_id.with("artist"),
            pos2(x, pos.y),
            artist_w,
            &row.artist,
            font.clone(),
            color,
        );
        x += artist_w;
        clicked
    } else {
        None
    };
    if !sep.is_empty() && artist_w > 0.0 && album_w > 0.0 {
        painter.text(pos2(x, pos.y), Align2::LEFT_TOP, sep, font.clone(), color);
        x += sep_w;
    }
    let album_clicked = if album_w > 0.0 {
        let rect = Rect::from_min_size(pos2(x, pos.y), vec2(album_w, h));
        text_link(
            ui,
            row_id.with("album"),
            rect,
            album,
            font,
            color,
            "Open album",
        )
    } else {
        false
    };
    (artist_clicked, album_clicked)
}

fn text_link(
    ui: &Ui,
    id: egui::Id,
    rect: Rect,
    text: &str,
    font: FontId,
    color: Color32,
    tip: &str,
) -> bool {
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip);
    let color = if resp.hovered() { c::ACCENT2 } else { color };
    paint_truncated(
        ui.painter(),
        text,
        font,
        rect.left_top(),
        rect.width(),
        color,
    );
    if resp.hovered() {
        ui.painter().line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            Stroke::new(1.0, color),
        );
    }
    resp.clicked()
}

/// A short name that opens its page. Hover turns accent and underlines.
pub fn name_link(ui: &mut Ui, text: &str, font: FontId, color: Color32, tip: &str) -> bool {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), color);
    let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
    text_link(
        ui,
        ui.scope_id().with((tip, text)),
        rect,
        text,
        font,
        color,
        tip,
    )
}

/// A card in one of the grids (album/playlist/chart tiles).
#[derive(Clone)]
pub struct Card {
    pub title: String,
    pub sub: String,
    pub letter: char,
    /// Cover texture once `Covers` resolved it; `None` keeps the tile.
    pub cover: Option<TextureHandle>,
}

impl Card {
    pub fn new(title: &str, sub: &str) -> Self {
        let letter = title
            .trim()
            .chars()
            .find(|ch| ch.is_alphanumeric())
            .unwrap_or('♪');
        Self {
            title: title.to_owned(),
            sub: sub.to_owned(),
            letter,
            cover: None,
        }
    }
}

pub fn card(ui: &mut Ui, width: f32, card: &Card) -> egui::Response {
    let height = width + 56.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let painter = ui.painter();

    painter.rect_filled(rect, CornerRadius::from(12.0), c::PANEL);
    if resp.hovered() {
        painter.rect_stroke(
            rect,
            CornerRadius::from(12.0),
            Stroke::new(1.0, c::LINE),
            egui::StrokeKind::Outside,
        );
    }

    let art_rect = Rect::from_min_size(rect.min, vec2(width, width));
    if let Some(tex) = &card.cover {
        paint_cover(painter, art_rect, tex, 12.0);
    } else {
        icons::letter_tile(painter, art_rect, [12.0, 12.0, 0.0, 0.0], card.letter);
    }

    let inner = width - 20.0;
    paint_truncated(
        painter,
        &card.title,
        fonts::strong_font(13.0),
        pos2(rect.left() + 10.0, art_rect.bottom() + 8.0),
        inner,
        c::TEXT,
    );
    paint_truncated(
        painter,
        &card.sub,
        fonts::body_font(12.0),
        pos2(rect.left() + 10.0, art_rect.bottom() + 26.0),
        inner,
        c::DIM,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn paint_centered(painter: &Painter, text: &str, font_id: FontId, rect: Rect, color: Color32) {
    let mut job = LayoutJob::single_section(
        text.to_owned(),
        egui::TextFormat {
            font_id,
            color,
            ..Default::default()
        },
    );
    job.wrap.max_width = rect.width().max(1.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('\u{2026}');
    job.halign = egui::Align::Center;
    let galley = painter.layout_job(job);
    painter.galley(
        pos2(rect.left(), rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
}

/// Circular portrait (artist). Name under the circle, genre on the next line.
pub fn round_card(ui: &mut Ui, diameter: f32, card: &Card) -> egui::Response {
    let lines = if card.sub.is_empty() { 1.0 } else { 2.0 };
    let text_h = 16.0 * lines + 4.0;
    let (rect, resp) =
        ui.allocate_exact_size(vec2(diameter, diameter + 8.0 + text_h), Sense::click());
    let painter = ui.painter();
    let art = Rect::from_min_size(rect.min, vec2(diameter, diameter));
    if resp.hovered() {
        painter.circle_stroke(
            art.center(),
            diameter / 2.0 + 3.0,
            Stroke::new(2.0, c::ACCENT2),
        );
    }
    if let Some(tex) = &card.cover {
        paint_cover(painter, art, tex, diameter / 2.0);
    } else {
        icons::letter_tile(painter, art, [diameter / 2.0; 4], card.letter);
    }
    let name_rect =
        Rect::from_min_size(pos2(rect.left(), art.bottom() + 6.0), vec2(diameter, 16.0));
    paint_centered(
        painter,
        &card.title,
        fonts::strong_font(12.5),
        name_rect,
        c::TEXT,
    );
    if !card.sub.is_empty() {
        let sub_rect = Rect::from_min_size(
            pos2(rect.left(), name_rect.bottom() + 1.0),
            vec2(diameter, 15.0),
        );
        paint_centered(painter, &card.sub, fonts::body_font(11.0), sub_rect, c::DIM);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// How many `min_card`-wide cards fit per row and how wide they end up
/// (the CSS `grid-template-columns: repeat(auto-fill, minmax(150px, 1fr))`).
/// Object-fit cover into `rect`, cropped to the destination aspect and
/// clipped to a rounded rect. Stretching a portrait frame into a square
/// is what made stills and motion covers look wrong.
pub fn paint_cover(painter: &Painter, rect: Rect, tex: &TextureHandle, radius: f32) {
    paint_cover_alpha(painter, rect, tex, radius, 1.0);
}

/// Paint a rounded cover texture with `alpha` opacity (`0.0..=1.0`) for smooth
/// AutoMix cover cross-dissolves without allocating intermediate textures.
pub fn paint_cover_alpha(
    painter: &Painter,
    rect: Rect,
    tex: &TextureHandle,
    radius: f32,
    alpha: f32,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.004 {
        return;
    }
    let tint = Color32::WHITE.gamma_multiply(alpha);
    let [tw, th] = tex.size();
    if tw == 0 || th == 0 || rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let ta = tw as f32 / th as f32;
    let ra = rect.width() / rect.height();
    let uv = if ta > ra {
        let w = ra / ta;
        Rect::from_x_y_ranges((0.5 - w * 0.5)..=(0.5 + w * 0.5), 0.0..=1.0)
    } else {
        let h = ta / ra;
        Rect::from_x_y_ranges(0.0..=1.0, (0.5 - h * 0.5)..=(0.5 + h * 0.5))
    };
    let mut mesh = Mesh::with_texture(tex.id());
    let (l, t, r, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let max_r = (rect.width() / 2.0).min(rect.height() / 2.0);
    let rad = radius.min(max_r);
    let uv_at = |p: Pos2| {
        let x = ((p.x - l) / rect.width()).clamp(0.0, 1.0);
        let y = ((p.y - t) / rect.height()).clamp(0.0, 1.0);
        pos2(uv.left() + x * uv.width(), uv.top() + y * uv.height())
    };
    if rad < 0.5 {
        for p in [
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom(),
            rect.left_bottom(),
        ] {
            mesh.vertices.push(Vertex {
                pos: p,
                uv: uv_at(p),
                color: tint,
            });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        painter.add(mesh);
        return;
    }
    const SEG: usize = 6;
    let centers = [
        pos2(l + rad, t + rad),
        pos2(r - rad, t + rad),
        pos2(r - rad, b - rad),
        pos2(l + rad, b - rad),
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
    let center = rect.center();
    mesh.vertices.push(Vertex {
        pos: center,
        uv: uv_at(center),
        color: tint,
    });
    for (i, c) in centers.iter().enumerate() {
        let (a0, sweep) = arcs[i];
        for s in 0..=SEG {
            let a = a0 + sweep * s as f32 / SEG as f32;
            let p = pos2(c.x + rad * a.cos(), c.y + rad * a.sin());
            mesh.vertices.push(Vertex {
                pos: p,
                uv: uv_at(p),
                color: tint,
            });
        }
    }
    let n = (mesh.vertices.len() - 1) as u32;
    for i in 0..n {
        mesh.add_triangle(0, 1 + i, 1 + ((i + 1) % n));
    }
    painter.add(mesh);
}

/// Smoothstep easing in `0.0..=1.0`.
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-5)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Incoming artwork opacity during a mix. Outgoing is `1 - mix_art_in`.
/// Straight dissolve: the old cover is still mostly up when the title flips.
pub fn mix_art_in(p: f32) -> f32 {
    smoothstep(0.18, 0.78, p)
}

/// Outgoing title opacity. Incoming opacity is `mix_title_in`.
pub fn mix_title_out(p: f32) -> f32 {
    1.0 - smoothstep(0.14, 0.24, p)
}

pub fn mix_title_in(p: f32) -> f32 {
    // Starts before MIX_META_SWITCH so the new title leads at the flip
    // while mix_art_in is still under 0.2. A 0.22 start leaves the old title ahead.
    smoothstep(0.18, 0.30, p)
}

/// Lyrics fade out with the outgoing title and back in with the incoming one.
pub fn mix_lyrics_alpha(p: f32) -> f32 {
    if p < shell::MIX_META_SWITCH {
        1.0 - smoothstep(0.14, shell::MIX_META_SWITCH, p)
    } else {
        smoothstep(shell::MIX_META_SWITCH, 0.34, p)
    }
}

/// Full-width "Mixing" track. The bead travels; width does not encode mix progress.
pub fn paint_mixing_bar(painter: &Painter, rect: Rect, time_s: f64) {
    let track_h = 5.0;
    let cy = rect.center().y;
    let bar = Rect::from_min_max(
        pos2(rect.left(), cy - track_h * 0.5),
        pos2(rect.right(), cy + track_h * 0.5),
    );
    let r = CornerRadius::from(track_h * 0.5);
    let pulse = (((time_s * 3.6).sin() * 0.12) + 0.88) as f32;
    painter.rect_filled(bar, r, Color32::from_white_alpha((28.0 * pulse) as u8));

    let wave = ((time_s * 0.95) % 1.0) as f32;
    let bead_w = (bar.width() * 0.22).clamp(24.0, 72.0);
    let bead_x = bar.left() + (bar.width() - bead_w) * wave;
    let bead = Rect::from_min_size(pos2(bead_x, bar.top()), egui::vec2(bead_w, track_h));
    painter.rect_filled(bead, r, Color32::from_white_alpha(95));
}

pub fn cards_layout(ui: &Ui, min_card: f32) -> (usize, f32) {
    let avail = ui.available_width();
    let gap = 16.0;
    let n = (((avail + gap) / (min_card + gap)).floor() as usize).max(1);
    let w = (avail - gap * (n as f32 - 1.0)) / n as f32;
    (n, w.max(40.0))
}

/// A bordered settings card, capped so a wide window does not stretch every row.
pub fn settings_card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let width = 640.0_f32.min(ui.available_width());
    ui.allocate_ui_with_layout(
        vec2(width, 0.0),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            egui::Frame::new()
                .fill(c::PANEL)
                .stroke(Stroke::new(1.0, c::LINE))
                .corner_radius(CornerRadius::from(12.0))
                .inner_margin(Margin::symmetric(16, 14))
                .show(ui, add);
        },
    );
}

/// Which screen is waiting on a catalog fetch.
#[derive(Clone, Copy)]
pub enum PageSkeleton {
    Browse,
    Search,
    Playlists,
    Album,
    Artist,
    Playlist,
    Lyrics,
}

/// Placeholder layout for a page that is still fetching. The blocks pulse
/// until the caller stops showing this.
pub fn page_skeleton(ui: &mut Ui, kind: PageSkeleton) {
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(32));
    let color = skeleton_color(ui.input(|i| i.time));
    match kind {
        PageSkeleton::Browse => {
            bone_bar(ui, 120.0, 22.0, color);
            ui.add_space(16.0);
            bone_bar(ui, 140.0, 18.0, color);
            ui.add_space(8.0);
            bone_cards(ui, 1, color);
            ui.add_space(18.0);
            bone_bar(ui, 130.0, 18.0, color);
            ui.add_space(8.0);
            bone_rows(ui, 4, color);
        }
        PageSkeleton::Search => {
            bone_bar(ui, 70.0, 14.0, color);
            ui.add_space(8.0);
            bone_rows(ui, 5, color);
            ui.add_space(16.0);
            bone_bar(ui, 80.0, 14.0, color);
            ui.add_space(8.0);
            bone_cards(ui, 1, color);
        }
        PageSkeleton::Playlists => {
            bone_bar(ui, 140.0, 22.0, color);
            ui.add_space(14.0);
            bone_cards(ui, 2, color);
        }
        PageSkeleton::Album | PageSkeleton::Playlist => {
            bone_detail(ui, color);
            ui.add_space(12.0);
            bone_rows(ui, 8, color);
        }
        PageSkeleton::Artist => {
            let w = ui.available_width();
            let h = (w * 0.5).clamp(280.0, 420.0);
            let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
            ui.painter().rect_filled(rect, 0.0, color);
            ui.add_space(18.0);
            bone_bar(ui, 110.0, 18.0, color);
            ui.add_space(8.0);
            bone_rows(ui, 5, color);
            ui.add_space(16.0);
            bone_cards(ui, 1, color);
        }
        PageSkeleton::Lyrics => {
            ui.vertical_centered(|ui| {
                bone_bar(ui, 200.0, 18.0, color);
                ui.add_space(8.0);
                bone_bar(ui, 120.0, 14.0, color);
                ui.add_space(22.0);
                for width in [280.0, 220.0, 250.0, 160.0, 200.0] {
                    bone_bar(ui, width, 16.0, color);
                    ui.add_space(12.0);
                }
            });
        }
    }
}

/// Line placeholders for a lyrics column. Bars follow the caller's layout,
/// so a centered pane centers them and a left pane keeps them on the left.
pub fn lyric_line_skeleton(ui: &mut Ui) {
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(32));
    let color = skeleton_color(ui.input(|i| i.time));
    // Widths are fractions of the column. A fixed pixel width becomes a
    // full-bleed block in the narrow overlay pane, unlike a lyric line.
    for frac in [0.62, 0.44, 0.72, 0.36, 0.54] {
        let width = (ui.available_width() * frac).max(40.0);
        bone_bar(ui, width, 18.0, color);
        ui.add_space(20.0);
    }
}

fn skeleton_color(time: f64) -> Color32 {
    let wave = (time * 2.4).sin() as f32 * 0.5 + 0.5;
    lerp_color(c::LINE, Color32::from_rgb(0x3e, 0x3e, 0x4a), wave)
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let [ar, ag, ab, aa] = a.to_srgba_unmultiplied();
    let [br, bg, bb, ba] = b.to_srgba_unmultiplied();
    let mix = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t) as u8;
    Color32::from_rgba_unmultiplied(mix(ar, br), mix(ag, bg), mix(ab, bb), mix(aa, ba))
}

fn bone_bar(ui: &mut Ui, width: f32, height: f32, color: Color32) {
    let width = width.min(ui.available_width()).max(1.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::from(6.0), color);
}

fn bone_rows(ui: &mut Ui, count: usize, color: Color32) {
    for i in 0..count {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::hover());
        let painter = ui.painter();
        let cy = rect.center().y;
        let art = Rect::from_min_size(pos2(rect.left() + 50.0, cy - ART / 2.0), vec2(ART, ART));
        painter.rect_filled(art, CornerRadius::from(6.0), color);
        let title_w = (rect.width() * (0.22 + (i % 3) as f32 * 0.07)).min(280.0);
        painter.rect_filled(
            Rect::from_min_size(pos2(art.right() + 12.0, cy - 14.0), vec2(title_w, 12.0)),
            CornerRadius::from(4.0),
            color,
        );
        let sub_w = (rect.width() * (0.12 + (i % 2) as f32 * 0.05)).min(180.0);
        painter.rect_filled(
            Rect::from_min_size(pos2(art.right() + 12.0, cy + 4.0), vec2(sub_w, 10.0)),
            CornerRadius::from(4.0),
            color,
        );
        painter.rect_filled(
            Rect::from_min_size(pos2(rect.right() - 44.0, cy - 5.0), vec2(32.0, 10.0)),
            CornerRadius::from(4.0),
            color,
        );
    }
}

fn bone_cards(ui: &mut Ui, rows: usize, color: Color32) {
    let (per_row, width) = cards_layout(ui, 150.0);
    let count = per_row.saturating_mul(rows).max(per_row);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
        ui.horizontal_wrapped(|ui| {
            for i in 0..count {
                let (rect, _) = ui.allocate_exact_size(vec2(width, width + 56.0), Sense::hover());
                let art = Rect::from_min_size(rect.min, vec2(width, width));
                ui.painter()
                    .rect_filled(art, CornerRadius::from(12.0), color);
                let title_w = (width - 20.0) * (0.55 + (i % 3) as f32 * 0.12);
                ui.painter().rect_filled(
                    Rect::from_min_size(
                        pos2(rect.left() + 10.0, art.bottom() + 10.0),
                        vec2(title_w, 12.0),
                    ),
                    CornerRadius::from(4.0),
                    color,
                );
                ui.painter().rect_filled(
                    Rect::from_min_size(
                        pos2(rect.left() + 10.0, art.bottom() + 28.0),
                        vec2(title_w * 0.6, 10.0),
                    ),
                    CornerRadius::from(4.0),
                    color,
                );
            }
        });
    });
}

fn bone_detail(ui: &mut Ui, color: Color32) {
    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
        let side = (ui.available_width() * 0.30).clamp(180.0, 260.0);
        let (art, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
        ui.painter()
            .rect_filled(art, CornerRadius::from(12.0), color);
        ui.add_space(28.0);
        ui.vertical(|ui| {
            bone_bar(ui, 72.0, 12.0, color);
            ui.add_space(8.0);
            bone_bar(ui, 240.0, 28.0, color);
            ui.add_space(8.0);
            bone_bar(ui, 140.0, 14.0, color);
            ui.add_space(6.0);
            bone_bar(ui, 180.0, 12.0, color);
            ui.add_space(16.0);
            let (play, _) = ui.allocate_exact_size(vec2(52.0, 52.0), Sense::hover());
            ui.painter().circle_filled(play.center(), 26.0, color);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::{artist_names, sub_widths};

    #[test]
    fn artist_names_split_collaborations() {
        assert_eq!(
            artist_names("Artist1 & Artist2"),
            vec!["Artist1", "Artist2"]
        );
        assert_eq!(artist_names("  A & B & C  "), vec!["A", "B", "C"]);
        assert_eq!(artist_names("Solo"), vec!["Solo"]);
        assert!(artist_names("   ").is_empty());
    }

    #[test]
    fn sub_widths_keep_both_names_when_they_fit() {
        assert_eq!(sub_widths(40.0, 10.0, 30.0, 100.0), (40.0, 30.0));
    }

    #[test]
    fn sub_widths_split_the_remainder_when_both_are_long() {
        assert_eq!(sub_widths(80.0, 10.0, 80.0, 50.0), (20.0, 20.0));
    }

    #[test]
    fn sub_widths_give_the_short_name_its_full_width() {
        assert_eq!(sub_widths(10.0, 10.0, 80.0, 40.0), (10.0, 20.0));
        assert_eq!(sub_widths(0.0, 10.0, 80.0, 40.0), (0.0, 40.0));
    }

    #[test]
    fn mix_choreography() {
        let art = super::mix_art_in;
        let tout = super::mix_title_out;
        let tin = super::mix_title_in;
        let ly = super::mix_lyrics_alpha;
        assert!(art(0.10) < 0.05);
        assert!(tout(0.10) > 0.9);
        assert!(tin(0.10) < 0.05);
        assert!(art(0.22) < 0.20);
        assert!(
            tin(0.22) > tout(0.22),
            "title flips while the old cover is still up"
        );
        let mid = art(0.50);
        assert!((0.35..=0.65).contains(&mid), "art at halfway={mid}");
        assert!(art(0.90) > 0.95);
        assert!(tin(0.90) > 0.95);
        assert!(ly(0.10) > 0.9);
        assert!(ly(0.22) < 0.15);
        assert!(ly(0.34) > 0.9);
    }
}
