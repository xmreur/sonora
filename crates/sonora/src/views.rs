//! View rendering — one method per screen, driven by live backend data.
//!
//! Data slots (`SonoraApp::catalog`) auto-start on first render, poll once
//! per frame, and expose value/error for the loading and retry UIs. Detail
//! pages take the slot's value out while rendering and put it back after
//! (take/restore), so rows are built from real data while row actions
//! still take `&mut self`.

use std::time::{Duration, Instant};

use apple_music_core::models::{
    duplicate_track_removals, release_kind, Album, AlbumDetail, Artist, ArtistDetail, Playlist,
    PlaylistDetail, ReleaseKind, SearchResults, Track,
};
use apple_music_core::playback::QueueItem;
use apple_music_core::storefronts;
use egui::{pos2, vec2, Align2, Color32, CornerRadius, Margin, Rect, RichText, Sense, Stroke, Ui};
use shell::jam::{JamRole, PathKind};

use crate::app::{
    Action, Dialog, FilesOpen, FsLayout, ImBg, ImCover, ImLayout, Shelf, SonoraApp, View,
};
use crate::fonts;
use crate::icons;
use crate::lyrics::{LineClass, LyricEngine, LyricState, Side};
use crate::player::MirrorEntry;
use crate::theme::c;
use crate::widgets::{self, Card, TrackRow};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `N songs` subtitle for playlist cards — empty when the API omits the
/// count (the old UI never rendered a zero).
fn count_sub(n: Option<u32>) -> String {
    n.filter(|&n| n > 0)
        .map(|n| format!("{n} songs"))
        .unwrap_or_default()
}

#[derive(Clone, Copy)]
struct PlaylistActs<'a> {
    editable: bool,
    show_unshare: bool,
    show_dup: bool,
    unshare_label: &'a str,
    dup_label: &'a str,
}

fn album_card(a: &Album) -> Card {
    Card::new(&a.title, &a.artist)
}

fn playlist_card(p: &Playlist) -> Card {
    Card::new(&p.name, &count_sub(p.track_count))
}

fn artist_card(a: &Artist) -> Card {
    Card::new(&a.name, &genre_line(&a.genres))
}

/// Genres for a subtitle. Apple appends a generic "Music" to almost every
/// artist; drop it when a real genre is present.
fn genre_line(genres: &[String]) -> String {
    let specific: Vec<&str> = genres
        .iter()
        .filter(|g| !g.eq_ignore_ascii_case("music"))
        .map(String::as_str)
        .collect();
    let shown: Vec<&str> = if specific.is_empty() {
        genres.iter().map(String::as_str).collect()
    } else {
        specific
    };
    shown.join(" \u{00b7} ")
}

fn release_year(album: &Album) -> Option<&str> {
    album
        .release_date
        .as_deref()
        .and_then(|d| d.get(..4))
        .filter(|y| y.len() == 4)
}

fn release_kind_label(album: &Album) -> &'static str {
    match release_kind(album.is_single, album.track_count, &album.title) {
        ReleaseKind::Single => "Single",
        ReleaseKind::Ep => "EP",
        ReleaseKind::Album => "Album",
    }
}

fn release_meta(album: &Album) -> String {
    match release_year(album) {
        Some(year) => format!("{year} \u{00b7} {}", release_kind_label(album)),
        None => release_kind_label(album).to_owned(),
    }
}

fn release_detail(album: &Album) -> String {
    let mut sub = release_kind_label(album).to_owned();
    if let Some(n) = album.track_count.filter(|n| *n > 0) {
        let word = if n == 1 { "song" } else { "songs" };
        sub.push_str(&format!(" \u{00b7} {n} {word}"));
    }
    sub
}

fn release_counts(albums: &[Album]) -> String {
    let mut albums_n = 0usize;
    let mut eps = 0usize;
    let mut singles = 0usize;
    for album in albums {
        match release_kind(album.is_single, album.track_count, &album.title) {
            ReleaseKind::Album => albums_n += 1,
            ReleaseKind::Ep => eps += 1,
            ReleaseKind::Single => singles += 1,
        }
    }
    [
        count_phrase(albums_n, "album", "albums"),
        count_phrase(eps, "EP", "EPs"),
        count_phrase(singles, "single", "singles"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" \u{00b7} ")
}

fn count_phrase(n: usize, one: &str, many: &str) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    }
}

fn runtime_label(tracks: &[Track]) -> Option<String> {
    let ms: u64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
    if ms == 0 {
        return None;
    }
    let mins = (ms / 60_000).max(1);
    if mins < 60 {
        return Some(format!("{mins} min"));
    }
    let hours = mins / 60;
    let rem = mins % 60;
    if rem == 0 {
        return Some(format!("{hours} hr"));
    }
    Some(format!("{hours} hr {rem} min"))
}

fn album_meta(album: &Album, tracks: &[Track]) -> String {
    let mut parts = Vec::new();
    if let Some(genre) = tracks.iter().find_map(|t| {
        let line = genre_line(&t.genres);
        (!line.is_empty()).then_some(line)
    }) {
        parts.push(genre);
    }
    if let Some(year) = release_year(album) {
        parts.push(year.to_owned());
    }
    let n = if tracks.is_empty() {
        album.track_count.unwrap_or(0) as usize
    } else {
        tracks.len()
    };
    if let Some(line) = count_phrase(n, "song", "songs") {
        parts.push(line);
    }
    if let Some(runtime) = runtime_label(tracks) {
        parts.push(runtime);
    }
    parts.join(" \u{00b7} ")
}

fn playlist_meta(playlist: &Playlist, tracks: &[Track]) -> String {
    let mut parts = Vec::new();
    let n = if tracks.is_empty() {
        playlist.track_count.unwrap_or(0) as usize
    } else {
        tracks.len()
    };
    if let Some(line) = count_phrase(n, "song", "songs") {
        parts.push(line);
    }
    if let Some(runtime) = runtime_label(tracks) {
        parts.push(runtime);
    }
    if playlist.is_public == Some(true) {
        parts.push("public".to_owned());
    }
    parts.join(" \u{00b7} ")
}

fn editorial_preview(text: &str, open: bool) -> String {
    const MAX: usize = 280;
    if open || text.chars().count() <= MAX {
        return text.to_owned();
    }
    let truncated: String = text.chars().take(MAX).collect();
    let cut = truncated
        .rfind(' ')
        .filter(|i| *i > 180)
        .unwrap_or(truncated.len());
    format!("{}\u{2026}", truncated[..cut].trim_end())
}

fn round_grid(ui: &mut Ui, cards: &[Card]) -> Option<usize> {
    let mut clicked = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(18.0, 14.0);
        ui.horizontal_wrapped(|ui| {
            for (i, card) in cards.iter().enumerate() {
                if widgets::round_card(ui, 112.0, card).clicked() {
                    clicked = Some(i);
                }
            }
        });
    });
    clicked
}

/// Square cover on the left, text block beside it. The text column sizes to
/// its contents, so a long description is not clipped to the art.
fn detail_head(
    ui: &mut Ui,
    tex: Option<&egui::TextureHandle>,
    letter: char,
    contents: impl FnOnce(&mut Ui),
) {
    let narrow = ui.available_width() < 680.0;
    let side = if narrow {
        (ui.available_width() * 0.55).clamp(168.0, 240.0)
    } else {
        (ui.available_width() * 0.30).clamp(220.0, 300.0)
    };
    if narrow {
        paint_square_art(ui, side, tex, letter);
        ui.add_space(14.0);
        contents(ui);
        return;
    }
    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
        paint_square_art(ui, side, tex, letter);
        ui.add_space(28.0);
        ui.vertical(|ui| {
            ui.set_max_width(480.0);
            contents(ui);
        });
    });
}

fn paint_square_art(ui: &mut Ui, side: f32, tex: Option<&egui::TextureHandle>, letter: char) {
    let (art, _) = ui.allocate_exact_size(vec2(side, side), egui::Sense::hover());
    if let Some(tex) = tex {
        widgets::paint_cover(ui.painter(), art, tex, 12.0);
    } else {
        ui.painter()
            .rect_filled(art, egui::CornerRadius::from(12.0), c::PANEL);
        icons::letter_tile(ui.painter(), art, [12.0; 4], letter);
    }
}

fn more_menu(ui: &mut Ui, tip: &str, menu: impl FnOnce(&mut Ui)) {
    let more = egui::Button::new("")
        .fill(c::PANEL2)
        .corner_radius(egui::CornerRadius::from(20.0))
        .min_size(vec2(40.0, 40.0));
    let (resp, _) = egui::menu::MenuButton::from_button(more).ui(ui, menu);
    let center = resp.rect.center();
    for dx in [-5.0, 0.0, 5.0] {
        ui.painter()
            .circle_filled(pos2(center.x + dx, center.y), 1.6, c::TEXT);
    }
    resp.on_hover_text(tip)
        .on_hover_cursor(egui::CursorIcon::PointingHand);
}

/// Vertical overscan (points) kept live above/below the scroll viewport so
/// fast scrolling stays seamless while off-screen rows/cards skip cover
/// fetches, texture pins, and text layout.
const ROW_CULL_MARGIN: f32 = 240.0;
const TRACK_ROW_H: f32 = 58.0;

/// Row-culled card grid: only rows intersecting the scroll viewport (plus
/// overscan) build cards and fetch cover textures.
fn card_grid_culled(
    ui: &mut Ui,
    count: usize,
    mut build_card: impl FnMut(&Ui, usize) -> Card,
) -> Option<usize> {
    let (cols, width) = widgets::cards_layout(ui, 150.0);
    let cols = cols.max(1);
    let card_h = width + 56.0;
    let visible = ui.clip_rect().expand(ROW_CULL_MARGIN);
    let mut clicked = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
        for row_start in (0..count).step_by(cols) {
            let row_end = (row_start + cols).min(count);
            let row_rect =
                Rect::from_min_size(ui.cursor().min, vec2(ui.available_width().max(1.0), card_h));
            if !visible.intersects(row_rect) {
                ui.allocate_exact_size(vec2(ui.available_width().max(1.0), card_h), Sense::hover());
                continue;
            }
            ui.horizontal(|ui| {
                for i in row_start..row_end {
                    let card = build_card(ui, i);
                    if widgets::card(ui, width, &card).clicked() {
                        clicked = Some(i);
                    }
                }
            });
        }
    });
    clicked
}

/// Shared by the scroll and the size/color emphasis, so the active line
/// travels instead of popping.
const LYRIC_MOVE_SECS: f32 = 0.35;

/// A failed lyrics fetch. A 401 is the session; anything else means this
/// song has no lyrics. The provider chain stays in the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LyricNotice {
    Missing,
    Session,
}

pub(crate) fn lyric_notice(err: &str) -> LyricNotice {
    if shell::commands::is_auth_error(err) {
        LyricNotice::Session
    } else {
        LyricNotice::Missing
    }
}

/// Session rejection, or a quiet "no lyrics" with the music-note icon.
/// The raw fetch error is never shown.
pub(crate) fn show_lyric_notice(ui: &mut Ui, err: &str) {
    match lyric_notice(err) {
        LyricNotice::Session => {
            ui.label(
                RichText::new(
                    "No lyrics — Apple rejected the session (401). Sign in again to refresh it.",
                )
                .size(15.0)
                .color(c::ACCENT2),
            );
        }
        LyricNotice::Missing => {
            ui.add_space(24.0);
            let (rect, _) = ui.allocate_exact_size(vec2(48.0, 48.0), egui::Sense::hover());
            icons::music_note(ui.painter(), rect, c::DIM);
            ui.add_space(8.0);
            ui.label(
                RichText::new("No lyrics available")
                    .size(15.0)
                    .color(c::DIM),
            );
        }
    }
}

/// Paint one synced lyric list (old buildLyricList + applyLyricClasses +
/// applyWordFill): per-segment word strips with per-word karaoke fill,
/// line wrapping, duet alignment, focus classes and click-to-seek.
/// Returns the seek targets of clicked rows (word timing when a word
/// was hit, else the line's).
///
/// Styling mirrors the old CSS: 24px semibold body at dim/52%, active
/// 1.22em (unsung words keep the inactive color and fill to white),
/// backing lines 0.92em at dim/72% (active backing #c9c9d1), near lines
/// 0.92em at dim/62%, parentheticals on their own line at 0.65em and a
/// little darker, duet rows inset 22% on the far side. Glyphs are
/// supersampled in `lyric_text`. Focused mode keeps only the center line
/// and two on either side; each of those keeps its slot, and the
/// emphasis eases between the resting size and the active size.
pub(crate) fn lyric_lines(
    ui: &mut Ui,
    engine: &LyricEngine,
    focused: bool,
    pos: u64,
    col_w: f32,
    scroll_to: Option<usize>,
    center_text: bool,
) -> Vec<u64> {
    let center = engine.focus_center(pos);
    let duet = engine.duet();
    let has_karaoke = engine.has_karaoke();
    let mut seeks: Vec<u64> = Vec::new();
    let painter = ui.painter().clone();

    for i in 0..engine.line_count() {
        let class = engine.line_class(i, focused, center);
        if class == LineClass::Far {
            // Focused ±2: lines outside the window are collapsed.
            continue;
        }
        let bg = engine.is_bg(i);
        let active = class == LineClass::Active;
        let line = &engine.lines()[i];
        let side = if duet { engine.agent_side(i) } else { None };

        let base = 24.0;
        // Layout always uses the active size, so a line leaving the active
        // set cannot shift the lines under it. The paint scale eases between
        // the resting size and that slot.
        let slot_size = if bg { base * 0.92 } else { base * 1.22 };
        let rest_size = if bg || class == LineClass::Near {
            base * 0.92
        } else {
            base
        };
        let rest_color = if bg {
            c::DIM.gamma_multiply(0.72)
        } else if focused {
            c::DIM.gamma_multiply(0.62)
        } else {
            c::DIM.gamma_multiply(0.52)
        };
        let idle = if focused {
            c::DIM.gamma_multiply(0.62)
        } else {
            c::DIM.gamma_multiply(0.52)
        };
        let active_color = if bg {
            Color32::from_rgb(0xc9, 0xc9, 0xd1).gamma_multiply(0.9)
        } else if line.words.is_empty() {
            c::WHITE
        } else {
            idle
        };
        let sung_color = if bg || line.words.is_empty() {
            active_color
        } else {
            c::WHITE
        };
        // Same duration as the scroll, so the emphasis travels with the view
        // instead of popping onto the next line while the list catches up.
        let emphasis = ui.ctx().animate_bool_with_time_and_easing(
            ui.make_persistent_id(("lyric-emph", i)),
            active,
            LYRIC_MOVE_SECS,
            egui::emath::ease_in_ease_out,
        );
        let scale = rest_size / slot_size + (1.0 - rest_size / slot_size) * emphasis;

        let segs = engine.line_segments(i);
        let agent_pad = if side.is_some() { col_w * 0.22 } else { 0.0 };
        let x0 = 12.0
            + if side == Some(Side::Right) {
                agent_pad
            } else {
                0.0
            };
        let cw = (col_w - 24.0 - agent_pad).max(40.0);

        // Measure the segments. Width comes from the same rasterizer that
        // paints them, so wrapping matches the drawn glyphs.
        let measured: Vec<(f32, egui::Vec2)> = segs
            .iter()
            .map(|s| {
                let px = if s.bracket {
                    slot_size * 0.65
                } else {
                    slot_size
                };
                (px, crate::lyric_text::measure(&painter, &s.text, px))
            })
            .collect();

        // Pack segments into wrapped rows. Spans stay in order and flush;
        // a space character in the span is what separates words.
        let mut rows: Vec<Vec<(usize, f32)>> = Vec::new();
        let mut row: Vec<(usize, f32)> = Vec::new();
        let mut x = 0.0;
        for (gi, (_, vis)) in measured.iter().enumerate() {
            let w = vis.x;
            // "(like this)" drops to its own line, and the lyric resumes
            // on the next line after the closing paren. Syllables of one
            // word stay flush: the space between words is already in the
            // span text (`Need ` + `o` + `ther`).
            let bracket_break = !row.is_empty() && (segs[gi].bracket != segs[gi - 1].bracket);
            if bracket_break || (!row.is_empty() && x + w > cw) {
                rows.push(std::mem::take(&mut row));
                row.push((gi, 0.0));
                x = w;
            } else {
                row.push((gi, x));
                x += w;
            }
        }
        if !row.is_empty() {
            rows.push(row);
        }

        let row_h = |row: &[(usize, f32)]| -> f32 {
            row.iter()
                .map(|&(gi, _)| measured[gi].1.y)
                .fold(0.0, f32::max)
                * 1.45
        };
        let total_h: f32 = rows.iter().map(|r| row_h(r)).sum::<f32>() + 12.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(col_w, total_h), egui::Sense::click());
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        let rest_color = if !active && resp.hovered() {
            // Old .lyr-line:hover: brighten toward the text color.
            c::TEXT.gamma_multiply(0.85)
        } else {
            rest_color
        };
        let mut y = rect.min.y + 6.0;
        let mut hits: Vec<(egui::Rect, Option<u64>)> = Vec::new();
        // Off-screen lines keep their slot so the list doesn't reflow, but
        // they are not rasterized. The ease only retints and scales images
        // that were already drawn at the slot size.
        let on_screen = ui.clip_rect().expand(180.0).intersects(rect);
        if on_screen {
            for row in &rows {
                let h = row_h(row);
                let row_w = row
                    .iter()
                    .map(|&(gi, gx)| gx + measured[gi].1.x)
                    .fold(0.0, f32::max);
                // Center only lines with no duet side. A left-hand part stays
                // on the left; a right-hand part stays on the right.
                let row_left = match side {
                    Some(Side::Right) => rect.min.x + x0 + (cw - row_w).max(0.0),
                    Some(Side::Left) => rect.min.x + x0,
                    None => {
                        if center_text {
                            rect.center().x - row_w * 0.5
                        } else {
                            rect.min.x + x0
                        }
                    }
                };
                // Shrink toward the alignment edge so a resting line doesn't
                // drift into the middle of its slot.
                let paint_w = row_w * scale;
                let glyph_h = h / 1.45;
                let paint_h = glyph_h * scale;
                let origin_x = match side {
                    Some(Side::Right) => row_left + (row_w - paint_w),
                    Some(Side::Left) => row_left,
                    None => {
                        if center_text {
                            row_left + (row_w - paint_w) * 0.5
                        } else {
                            row_left
                        }
                    }
                };
                let paint_top = y + (h - paint_h) * 0.5;
                let fade = (emphasis * 255.0).round() as u8;
                for &(gi, gx) in row {
                    let (px, vis) = measured[gi];
                    let pt = egui::pos2(
                        origin_x + gx * scale,
                        paint_top + (paint_h - vis.y * scale) * 0.5,
                    );
                    let mut rest = rest_color;
                    let mut lit = active_color;
                    let mut sung = sung_color;
                    if segs[gi].bracket {
                        rest = rest.gamma_multiply(0.8);
                        lit = lit.gamma_multiply(0.8);
                        sung = sung.gamma_multiply(0.8);
                    }
                    let Some(mask) = crate::lyric_text::coverage(&painter, &segs[gi].text, px)
                    else {
                        continue;
                    };
                    mask.draw(&painter, pt, scale, rest);
                    if fade > 0 {
                        let fill = if active && !bg && has_karaoke {
                            let fill = engine.word_fill(i, gi, pos) / 100.0;
                            let prev_lit = gi > 0
                                && row.iter().any(|&(idx, _)| idx + 1 == gi)
                                && engine.word_fill(i, gi - 1, pos) >= 98.0;
                            (fill > 0.0 || prev_lit).then_some(fill)
                        } else {
                            None
                        };
                        if let Some(amount) = fill {
                            mask.draw(&painter, pt, scale, with_alpha(lit, fade));
                            mask.draw_sung(&painter, pt, scale, amount, with_alpha(sung, fade));
                        } else {
                            mask.draw(&painter, pt, scale, with_alpha(lit, fade));
                        }
                    }
                    hits.push((
                        egui::Rect::from_min_size(pt, vis * scale),
                        line.words.get(gi).map(|w| w.ms),
                    ));
                }
                y += h;
            }
        }

        // Click → the word's timing under the pointer, else the line's
        // (old lyrics click handler).
        if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let mut ms = line.ms;
                for (r, word_ms) in &hits {
                    if r.contains(p) {
                        if let Some(w) = word_ms {
                            ms = *w;
                        }
                        break;
                    }
                }
                seeks.push(ms);
            }
        }
        // Ease onto the new primary in step with the emphasis animation.
        if scroll_to == Some(i) {
            resp.scroll_to_me_animation(
                Some(egui::Align::Center),
                egui::style::ScrollAnimation::duration(LYRIC_MOVE_SECS),
            );
        }
    }
    seeks
}

fn title_contains(title: &str, query: &str) -> bool {
    let q = query.trim();
    q.is_empty() || title.to_lowercase().contains(&q.to_lowercase())
}

fn title_filter_box(ui: &mut Ui, query: &mut String, hint: &str) {
    ui.add(
        egui::TextEdit::singleline(query)
            .hint_text(hint)
            .desired_width(ui.available_width().min(420.0)),
    );
    ui.add_space(8.0);
}

fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let a = (u16::from(a) * u16::from(alpha) / 255) as u8;
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// How often a library playlist screen refetches while it stays open.
/// Long enough to stay quiet, short enough that a phone or a
/// collaborator shows up without leaving the page.
const PLAYLIST_POLL: Duration = Duration::from_secs(15);
/// "Add to playlist" should notice a playlist made on another device
/// even when the list screen itself is not open.
pub(crate) const PLAYLIST_MENU_MAX_AGE: Duration = Duration::from_secs(3);

/// Loading / error + retry line for a data slot; `true` → render the data.
fn slot_ready(
    ui: &mut Ui,
    label: &str,
    loading: bool,
    skeleton: widgets::PageSkeleton,
    error: Option<&str>,
    on_retry: impl FnOnce(),
) -> bool {
    if loading {
        widgets::page_skeleton(ui, skeleton);
        return false;
    }
    if let Some(err) = error {
        // Apple rejected the credentials: say what to do about it; the
        // raw status line stays on hover (and in the activity log) for
        // debugging instead of being the whole message.
        let text = if shell::commands::is_auth_error(err) {
            format!(
                "Couldn't load {label}: Apple rejected the request (401) — session or \
                 access token expired. Retry; if it persists, sign in again in Settings → Account."
            )
        } else {
            format!("Couldn't load {label}: {err}")
        };
        ui.label(RichText::new(text).size(13.0).color(c::ACCENT2))
            .on_hover_text(err);
        if ui.button("Retry").clicked() {
            on_retry();
        }
        return false;
    }
    true
}

/// Back button for detail pages; `true` → go back.
fn back_button(ui: &mut Ui) -> bool {
    ui.button("← Back")
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Account,
    Library,
    Screen,
    Motion,
    General,
    Keyboard,
    Connect,
}

impl SettingsSection {
    const ALL: [Self; 7] = [
        Self::Account,
        Self::Library,
        Self::Screen,
        Self::Motion,
        Self::General,
        Self::Keyboard,
        Self::Connect,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Account => "Account",
            Self::Library => "Library",
            Self::Screen => "Screen",
            Self::Motion => "Motion",
            Self::General => "General",
            Self::Keyboard => "Keyboard",
            Self::Connect => "Connect",
        }
    }
}

fn settings_section(ui: &Ui) -> SettingsSection {
    ui.ctx()
        .data(|d| d.get_temp(egui::Id::unique("sonora-settings-section")))
        .unwrap_or(SettingsSection::Account)
}

fn set_settings_section(ui: &Ui, section: SettingsSection) {
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::unique("sonora-settings-section"), section));
}

fn settings_section_button(ui: &mut Ui, label: &str, selected: bool) -> egui::Response {
    let fill = if selected {
        c::PANEL2
    } else {
        Color32::TRANSPARENT
    };
    let color = if selected { c::TEXT } else { c::DIM };
    let text = if selected {
        RichText::new(label)
            .font(fonts::strong_font(14.0))
            .color(color)
    } else {
        RichText::new(label).size(14.0).color(color)
    };
    let resp = ui
        .add(
            egui::Button::new(text)
                .fill(fill)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::from(8.0))
                .min_size(vec2(ui.available_width(), 36.0)),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if selected {
        let bar = Rect::from_min_size(
            resp.rect.left_top() + vec2(0.0, 8.0),
            vec2(3.0, (resp.rect.height() - 16.0).max(0.0)),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::from(2.0), c::ACCENT);
    }
    resp
}

fn settings_title(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(fonts::strong_font(18.0))
            .color(c::TEXT),
    );
    ui.add_space(12.0);
}

fn settings_sub(ui: &mut Ui, text: &str) {
    ui.add_space(8.0);
    ui.label(
        RichText::new(text)
            .font(fonts::strong_font(15.0))
            .color(c::TEXT),
    );
    ui.add_space(8.0);
}

/// One settings row: explanation on the left, the control on the right, rule underneath.
fn settings_row(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let width = ui.available_width();
    let row = ui
        .horizontal_top(|ui| {
            ui.set_min_width(width);
            ui.spacing_mut().item_spacing.x = 18.0;
            add(ui);
        })
        .response;
    ui.add_space(10.0);
    ui.painter().hline(
        row.rect.x_range(),
        ui.cursor().top(),
        Stroke::new(1.0, c::LINE),
    );
    ui.add_space(12.0);
}

fn settings_columns(ui: &mut Ui, left: impl FnOnce(&mut Ui), right: impl FnOnce(&mut Ui)) {
    let gap = 20.0;
    let available = ui.available_width();
    let right_w = ((available - gap) * 0.5)
        .clamp(200.0, 380.0)
        .min((available - gap - 100.0).max(160.0));
    let left_w = (available - gap - right_w).max(80.0);
    ui.vertical(|ui| {
        ui.set_width(left_w);
        ui.spacing_mut().item_spacing.y = 2.0;
        left(ui);
    });
    ui.vertical(|ui| {
        ui.set_width(right_w);
        right(ui);
    });
}

fn dim_note(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(c::DIM));
}

fn settings_toggle(ui: &mut Ui, on: &mut bool, title: &str, note: &str) {
    settings_row(ui, |ui| {
        settings_columns(
            ui,
            |ui| dim_note(ui, note),
            |ui| {
                settings_check(ui, on, title);
            },
        );
    });
}

fn settings_choice_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    id: &'static str,
    current: &mut T,
    label: &str,
    options: &[(T, &str)],
    note: &str,
) {
    settings_row(ui, |ui| {
        settings_columns(
            ui,
            |ui| dim_note(ui, note),
            |ui| settings_choice(ui, id, current, label, options),
        );
    });
}

fn settings_check(ui: &mut Ui, on: &mut bool, title: &str) -> egui::Response {
    ui.checkbox(on, RichText::new(title).size(14.0).color(c::TEXT))
}

fn quiet_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).size(13.0).color(c::TEXT))
        .fill(c::PANEL2)
        .stroke(Stroke::new(1.0, c::LINE))
        .corner_radius(CornerRadius::from(8.0))
        .min_size(vec2(0.0, 30.0))
}

fn accent_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(
        RichText::new(text)
            .color(c::WHITE)
            .font(fonts::strong_font(13.0)),
    )
    .fill(c::ACCENT)
    .corner_radius(CornerRadius::from(8.0))
    .min_size(vec2(0.0, 32.0))
}

fn press(ui: &mut Ui, button: egui::Button<'_>) -> egui::Response {
    ui.add(button)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn settings_choice<T: Copy + PartialEq>(
    ui: &mut Ui,
    id: &'static str,
    current: &mut T,
    label: &str,
    options: &[(T, &str)],
) {
    let selected = options
        .iter()
        .find(|(v, _)| v == current)
        .map(|(_, name)| *name)
        .unwrap_or("…");
    egui::ComboBox::new(id, label)
        .selected_text(selected)
        .width(200.0)
        .show_ui(ui, |ui| {
            for (value, name) in options {
                ui.selectable_value(current, *value, *name);
            }
        });
}

fn settings_slider(
    ui: &mut Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
) {
    ui.horizontal(|ui| {
        let name = ui.label(RichText::new(label).size(14.0).color(c::TEXT));
        ui.spacing_mut().slider_width = 160.0;
        ui.add(egui::Slider::new(value, range).fixed_decimals(0))
            .labelled_by(name.id);
    });
}

fn storefront_button_label(value: &str) -> String {
    let country = if value.trim().is_empty() {
        "Automatic"
    } else {
        storefronts::label(value)
    };
    format!("Charts · {country}")
}

fn storefront_matches(code: &str, name: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    name.to_lowercase().contains(query) || (query.len() >= 2 && code.contains(query))
}

fn set_storefront(value: &mut String, code: &str) {
    if code.is_empty() {
        value.clear();
    } else {
        *value = code.to_string();
    }
}

/// Country picker for homepage charts. `""` follows the signed-in account.
/// Browse and Settings edit the same value. A searchable list, not a dump
/// of every storefront in a combo box.
fn storefront_picker(ui: &mut Ui, id: &'static str, value: &mut String) {
    let query_id = ui.make_persistent_id((id, "query"));
    let button = egui::Button::new(
        RichText::new(storefront_button_label(value))
            .size(13.0)
            .color(c::TEXT),
    )
    .fill(c::PANEL2)
    .stroke(Stroke::new(1.0, c::LINE))
    .corner_radius(CornerRadius::from(16.0))
    .min_size(vec2(148.0, 32.0));
    let resp = ui
        .add(button)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(
            "Country for the charts on Home. Search and your library stay on your account.",
        );
    if resp.clicked() {
        ui.ctx()
            .data_mut(|d| d.insert_temp(query_id, String::new()));
    }

    egui::Popup::from_toggle_button_response(&resp)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .layout(egui::Layout::top_down_justified(egui::Align::Min))
        .gap(6.0)
        .width(300.0)
        .frame(
            egui::Frame::popup(ui.style())
                .fill(c::PANEL)
                .stroke(Stroke::new(1.0, c::LINE))
                .corner_radius(CornerRadius::from(12.0))
                .inner_margin(Margin::symmetric(8, 8)),
        )
        .show(|ui| {
            let mut query = ui
                .ctx()
                .data(|d| d.get_temp::<String>(query_id))
                .unwrap_or_default();
            let search = ui.add(
                egui::TextEdit::singleline(&mut query)
                    .id(query_id.with("field"))
                    .hint_text("Search countries")
                    .desired_width(ui.available_width()),
            );
            if resp.clicked() {
                search.request_focus();
            }
            let q = query.trim().to_lowercase();
            ui.ctx().data_mut(|d| d.insert_temp(query_id, query));
            ui.add_space(6.0);

            let mut hits: Vec<(&str, &str)> = Vec::new();
            if "automatic".starts_with(&q) {
                hits.push(("", "Automatic — your account"));
            }
            for (code, name) in storefronts::STOREFRONTS {
                if storefront_matches(code, name, &q) {
                    hits.push((*code, *name));
                }
            }

            // Enter picks a country when the query narrowed the list, and
            // Automatic when the field is still empty.
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                let pick = if q.is_empty() {
                    hits.first().map(|(code, _)| *code)
                } else {
                    hits.iter()
                        .find(|(code, _)| !code.is_empty())
                        .map(|(code, _)| *code)
                };
                if let Some(code) = pick {
                    set_storefront(value, code);
                    ui.close();
                }
            }

            egui::ScrollArea::vertical()
                .max_height(280.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if hits.is_empty() {
                        ui.label(RichText::new("No countries").size(13.0).color(c::DIM));
                        return;
                    }
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (code, name) in hits {
                        let selected = if code.is_empty() {
                            value.trim().is_empty()
                        } else {
                            value == code
                        };
                        if ui.selectable_label(selected, name).clicked() {
                            set_storefront(value, code);
                            ui.close();
                        }
                    }
                });
        });
}

/// What a track-row click puts in the queue.
#[derive(Clone, Copy)]
enum RowQueue {
    /// Album or playlist: this track, then the rest of the list.
    List,
    /// Search hits and charts: only the clicked song. Infinite mode can
    /// still extend from it.
    Picked,
}

/// Row actions collected while rendering, executed after the row loop so
/// the list borrow of `self` is released.
enum RowAct {
    Play(usize),
    PlayNext(usize),
    Append(usize),
    Fav(usize),
    Download(usize),
    RemoveDownload(usize),
    AddTo(String, usize),
    Remove(String, usize),
    /// Track-menu "+ New playlist…": create one, then append this track.
    NewPlaylistWith(usize),
}

/// Playlist-grid context-menu actions (old `openPlaylistMenu`).
enum GridAct {
    Open(usize),
    Play(usize),
    Rename(usize),
    Share(usize),
    Unshare(usize),
    Delete(usize),
}

/// Queue-row actions (old `openTrackMenu` with `inQueue: true`).
enum QueueAct {
    /// Click / "Play": jump the queue to this row (old jumpToQueueIndex).
    Jump(usize),
    PlayNext(usize),
    Fav(usize),
    Remove(usize),
    Download(usize),
    RemoveDownload(usize),
    /// Add this queued song to an existing playlist.
    AddTo(String, usize),
    /// Queue-row "+ New playlist…": create one, then append this song.
    NewPlaylistWith(usize),
}

/// Shared track-menu navigation actions (old openTrackMenu tail: Lyrics /
/// "Artist → name" / "Album → name"), collected while rendering the menu
/// and run after the row loop releases `self`.
enum NavAct {
    Lyrics {
        id: String,
        title: String,
        artist: String,
    },
    Artist {
        name: String,
    },
    Album {
        artist: String,
        album: String,
    },
}

/// Tail of both track-row context menus (old openTrackMenu: "Lyrics",
/// "Artist → …" when the row has an artist, "Album → …" when it has an
/// album). Owned data only, so it works for `Track` rows and queue
/// mirror entries alike.
fn track_nav_menu(
    ui: &mut Ui,
    id: &str,
    title: &str,
    artist: &str,
    album: &str,
    out: &mut Vec<NavAct>,
) {
    if ui.button("Lyrics").clicked() {
        out.push(NavAct::Lyrics {
            id: id.to_owned(),
            title: title.to_owned(),
            artist: artist.to_owned(),
        });
        ui.close();
    }
    if !artist.is_empty() && ui.button(format!("Artist → {artist}")).clicked() {
        out.push(NavAct::Artist {
            name: artist.to_owned(),
        });
        ui.close();
    }
    if !album.is_empty() && ui.button(format!("Album → {album}")).clicked() {
        out.push(NavAct::Album {
            artist: artist.to_owned(),
            album: album.to_owned(),
        });
        ui.close();
    }
}

// ---------------------------------------------------------------------------

impl SonoraApp {
    /// Land shared track-menu navigation (post-loop so the row borrow of
    /// `self` is released): open the lyrics view for one track, or
    /// resolve an artist/album by name and open its detail page.
    fn run_nav(&mut self, ctx: &egui::Context, nav: Vec<NavAct>) {
        for act in nav {
            match act {
                NavAct::Lyrics { id, title, artist } => {
                    self.open_lyrics_for(ctx, &id, &title, &artist);
                }
                NavAct::Artist { name } => self.open_artist_by_name(ctx, &name),
                NavAct::Album { artist, album } => {
                    self.open_album_by_name(ctx, &artist, &album);
                }
            }
        }
    }

    // -- shared: cards ---------------------------------------------------------

    /// One album card with cover texture requested at `size` (called lazily
    /// only for visible rows inside `card_grid_culled`).
    fn album_card_with_cover(&mut self, ui: &Ui, a: &Album, size: u32) -> Card {
        let mut card = album_card(a);
        card.cover = a
            .artwork
            .as_ref()
            .and_then(|art| self.covers.get(ui.ctx(), &self.backend, &art.url, size));
        card
    }

    /// One playlist card with cover texture at `size`.
    fn playlist_card_with_cover(&mut self, ui: &Ui, p: &Playlist, size: u32) -> Card {
        let mut card = playlist_card(p);
        card.cover = p.artwork.as_ref().and_then(|art| {
            let ask = art
                .width
                .filter(|w| *w > 0)
                .map(|w| size.min(w))
                .unwrap_or(size)
                .max(16);
            self.covers.get(ui.ctx(), &self.backend, &art.url, ask)
        });
        card
    }

    /// One artist portrait card at `size`.
    fn artist_card_with_cover(&mut self, ui: &Ui, a: &Artist, size: u32) -> Card {
        let mut card = artist_card(a);
        card.cover = a
            .artwork
            .as_ref()
            .filter(|art| !art.url.is_empty())
            .and_then(|art| {
                let ask = art
                    .width
                    .filter(|w| *w > 0)
                    .map(|w| size.min(w))
                    .unwrap_or(size)
                    .max(16);
                self.covers.get(ui.ctx(), &self.backend, &art.url, ask)
            });
        card
    }

    /// Artist portraits at `size` (for `round_grid`, typically ≤ 10 items).
    fn artist_cards(&mut self, ui: &Ui, artists: &[Artist], size: u32) -> Vec<Card> {
        artists
            .iter()
            .map(|a| self.artist_card_with_cover(ui, a, size))
            .collect()
    }

    pub fn render_view(&mut self, ui: &mut Ui) {
        match self.view.clone() {
            View::Browse => self.render_browse(ui),
            View::Search => self.render_search(ui),
            View::Playlists => self.render_playlists(ui),
            View::Downloads => self.render_downloads(ui),
            View::Files => self.render_files(ui),
            View::Lyrics => self.render_lyrics(ui),
            View::Settings => self.render_settings(ui),
            View::Album(_) => self.render_album(ui),
            View::Artist(_) => self.render_artist(ui),
            View::Playlist(_) => self.render_playlist(ui),
        }
        let ctx = ui.ctx().clone();
        self.render_dialog(&ctx);
    }

    // -- shared: track list --------------------------------------------------

    /// Track rows with click-to-play-from-index and the old context menu
    /// (play / play next / add to queue / add to playlist / remove).
    /// `tracks` must be a local snapshot, not a borrow of `self`.
    fn track_list(
        &mut self,
        ui: &mut Ui,
        tracks: &[Track],
        playlist: Option<&str>,
        queue: RowQueue,
        title_query: &str,
        first_num: u32,
    ) {
        if tracks.is_empty() {
            widgets::hint(ui, "No tracks.");
            return;
        }
        if !tracks.iter().any(|t| title_contains(&t.title, title_query)) {
            widgets::hint(ui, "No tracks match.");
            return;
        }
        let current_id = self.now_playing_id();
        let visible = ui.clip_rect().expand(ROW_CULL_MARGIN);
        let mut acts: Vec<RowAct> = Vec::new();
        let mut nav: Vec<NavAct> = Vec::new();

        for (i, t) in tracks.iter().enumerate() {
            if !title_contains(&t.title, title_query) {
                continue;
            }
            let row_rect = Rect::from_min_size(
                ui.cursor().min,
                vec2(ui.available_width().max(1.0), TRACK_ROW_H),
            );
            if !visible.intersects(row_rect) {
                ui.allocate_exact_size(
                    vec2(ui.available_width().max(1.0), TRACK_ROW_H),
                    Sense::hover(),
                );
                continue;
            }
            let cover = t
                .artwork
                .as_ref()
                .and_then(|a| self.covers.get(ui.ctx(), &self.backend, &a.url, 60));
            let row = TrackRow {
                num: Some(first_num + i as u32),
                letter: t.title.trim().chars().next(),
                cover,
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: t.album.clone(),
                duration: t.duration_ms.map(widgets::fmt_time),
                unavailable: t.unavailable || self.player.dead.contains(&t.id),
                current: current_id.as_deref() == Some(t.id.as_str()),
                saved: self.is_saved(&t.id),
                pending: self.library.pending_ids.contains(&t.id),
                failed: self.library.failed.contains_key(&t.id),
                ..Default::default()
            };
            let hit = widgets::track_row(ui, &row);
            if let Some(err) = self.library.failed.get(&t.id) {
                hit.response.clone().on_hover_text(err);
            }
            if hit.artist_clicked {
                nav.push(NavAct::Artist {
                    name: t.artist.clone(),
                });
            } else if hit.album_clicked {
                nav.push(NavAct::Album {
                    artist: t.artist.clone(),
                    album: t.album.clone(),
                });
            } else if hit.response.clicked() {
                acts.push(RowAct::Play(i));
            }
            hit.response.context_menu(|ui| {
                if ui.button("Play").clicked() {
                    acts.push(RowAct::Play(i));
                    ui.close();
                }
                if ui.button("Play next").clicked() {
                    acts.push(RowAct::PlayNext(i));
                    ui.close();
                }
                if ui.button("Add to queue").clicked() {
                    acts.push(RowAct::Append(i));
                    ui.close();
                }
                if ui.button("♥ Add to favorites").clicked() {
                    acts.push(RowAct::Fav(i));
                    ui.close();
                }
                if self.is_saved(&t.id) {
                    if ui.button("Remove download").clicked() {
                        acts.push(RowAct::RemoveDownload(i));
                        ui.close();
                    }
                } else if ui.button("Download").clicked() {
                    acts.push(RowAct::Download(i));
                    ui.close();
                }
                ui.separator();
                track_nav_menu(ui, &t.id, &t.title, &t.artist, &t.album, &mut nav);
                ui.menu_button("Add to playlist", |ui| {
                    self.sync_library_playlists(ui.ctx(), PLAYLIST_MENU_MAX_AGE, false);
                    self.playlist_menu_list(ui, |id| acts.push(RowAct::AddTo(id, i)));
                });
                if let Some(pid) = playlist {
                    ui.separator();
                    if ui.button("Remove from playlist").clicked() {
                        acts.push(RowAct::Remove(pid.to_owned(), i));
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("+ New playlist…").clicked() {
                    acts.push(RowAct::NewPlaylistWith(i));
                    ui.close();
                }
            });
        }

        let entries = if acts.is_empty() {
            Vec::new()
        } else {
            self.track_entries(tracks)
        };
        for act in acts {
            match act {
                RowAct::Play(i) => {
                    let t = &tracks[i];
                    if t.unavailable || self.player.dead.contains(&t.id) {
                        self.set_status(format!(
                            "“{}” is unavailable and can't be played",
                            t.title
                        ));
                    } else {
                        // Start index lands on this track after the
                        // dead/unavailable filter (old playTrack's
                        // findIndex on the filtered list). Loose lists
                        // (search, charts) queue only the picked song.
                        let picked = matches!(queue, RowQueue::Picked);
                        let (queue, start) = match queue {
                            RowQueue::List => {
                                let start =
                                    entries.iter().position(|e| e.item.id == t.id).unwrap_or(0);
                                (entries.clone(), start)
                            }
                            RowQueue::Picked => {
                                let one = entries.iter().find(|e| e.item.id == t.id).cloned();
                                (one.into_iter().collect(), 0)
                            }
                        };
                        self.play_queue(ui.ctx(), queue, start);
                        if picked {
                            self.remember_search_play(t);
                        }
                    }
                }
                RowAct::PlayNext(i) => {
                    let t = &tracks[i];
                    if t.unavailable || self.player.dead.contains(&t.id) {
                        self.set_status(format!(
                            "“{}” is unavailable and can't be played",
                            t.title
                        ));
                    } else {
                        let ctx = ui.ctx().clone();
                        if let Some(e) = self.track_entries(&tracks[i..=i]).into_iter().next() {
                            self.queue_play_next(&ctx, vec![e]);
                            self.set_status("Playing next.");
                        }
                    }
                }
                RowAct::Append(i) => {
                    let t = &tracks[i];
                    if t.unavailable || self.player.dead.contains(&t.id) {
                        self.set_status(format!(
                            "“{}” is unavailable and can't be played",
                            t.title
                        ));
                    } else {
                        let ctx = ui.ctx().clone();
                        if let Some(e) = self.track_entries(&tracks[i..=i]).into_iter().next() {
                            self.queue_append(&ctx, vec![e]);
                            self.set_status("Added to queue.");
                        }
                    }
                }
                RowAct::Fav(i) => {
                    let state = self.backend.state.clone();
                    let ctx = ui.ctx().clone();
                    let song = tracks[i].id.clone();
                    self.backend.fire_msg(&ctx, "favorites", async move {
                        shell::commands::add_to_favorites(&state, vec![song]).await
                    });
                }
                RowAct::Download(i) => {
                    let t = &tracks[i];
                    let ctx = ui.ctx().clone();
                    self.enqueue_download(&ctx, vec![t.id.clone()], format!("Track · {}", t.title));
                }
                RowAct::RemoveDownload(i) => {
                    let ctx = ui.ctx().clone();
                    self.remove_download(&ctx, tracks[i].id.clone());
                }
                RowAct::NewPlaylistWith(i) => {
                    self.catalog.dialog = Some(Dialog::NewPlaylist {
                        name: String::new(),
                        add_song: Some(tracks[i].id.clone()),
                    });
                }
                RowAct::AddTo(playlist_id, i) => {
                    let state = self.backend.state.clone();
                    let ctx = ui.ctx().clone();
                    let song = tracks[i].id.clone();
                    self.backend
                        .fire_playlist_edit(&ctx, "add to playlist", async move {
                            shell::commands::add_to_playlist(&state, playlist_id, vec![song]).await
                        });
                }
                RowAct::Remove(playlist_id, i) => {
                    let state = self.backend.state.clone();
                    let ctx = ui.ctx().clone();
                    let song = tracks[i].id.clone();
                    self.backend
                        .fire_playlist_edit(&ctx, "remove from playlist", async move {
                            shell::commands::remove_from_playlist(&state, playlist_id, vec![song])
                                .await
                        });
                }
            }
        }
        // Shared tail actions (Lyrics / Artist→ / Album→).
        let ctx = ui.ctx().clone();
        self.run_nav(&ctx, nav);
    }

    // -- browse ---------------------------------------------------------------

    fn render_browse(&mut self, ui: &mut Ui) {
        // The picker lives here and in Settings; either can change the
        // stored value, so drop the cached charts whenever it differs from
        // the one used for the last fetch.
        let storefront = self.settings.home_storefront.clone();
        if self.catalog.charts_storefront_for != storefront {
            self.catalog.charts_storefront_for = storefront.clone();
            self.catalog.charts.clear();
        }

        ui.horizontal(|ui| {
            widgets::h2(ui, "Home");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                storefront_picker(ui, "browse-storefront", &mut self.settings.home_storefront);
            });
        });
        ui.add_space(16.0);

        self.catalog.charts.poll();
        if self.catalog.charts.value.is_none()
            && !self.catalog.charts.busy()
            && self.catalog.charts.error.is_none()
        {
            let state = self.backend.state.clone();
            let ctx = ui.ctx().clone();
            let rx = self.backend.call(&ctx, async move {
                let override_sf = if storefront.trim().is_empty() {
                    None
                } else {
                    Some(storefront.as_str())
                };
                shell::commands::browse_charts(&state, override_sf).await
            });
            self.catalog.charts.start(rx);
        }
        let err = self.catalog.charts.error.clone();
        if !slot_ready(
            ui,
            "charts",
            self.catalog.charts.loading,
            widgets::PageSkeleton::Browse,
            err.as_deref(),
            || self.catalog.charts.clear(),
        ) {
            return;
        }
        let value = self.catalog.charts.value.take();
        if let Some(data) = &value {
            self.render_charts(ui, data);
        }
        self.catalog.charts.value = value;
    }

    fn render_charts(&mut self, ui: &mut Ui, data: &SearchResults) {
        if data.tracks.is_empty() && data.albums.is_empty() && data.playlists.is_empty() {
            widgets::hint(ui, "No charts for this storefront.");
            return;
        }
        if !data.albums.is_empty() {
            widgets::h2(ui, "Top Albums");
            ui.add_space(8.0);
            if let Some(i) = card_grid_culled(ui, data.albums.len(), |ui, i| {
                self.album_card_with_cover(ui, &data.albums[i], 300)
            }) {
                let id = data.albums[i].id.clone();
                self.open_album(&id);
            }
            ui.add_space(28.0);
        }
        if !data.playlists.is_empty() {
            widgets::h2(ui, "Top Playlists");
            ui.add_space(8.0);
            if let Some(i) = card_grid_culled(ui, data.playlists.len(), |ui, i| {
                self.playlist_card_with_cover(ui, &data.playlists[i], 300)
            }) {
                let id = data.playlists[i].id.clone();
                self.open_playlist(&id);
            }
            ui.add_space(28.0);
        }
        if !data.tracks.is_empty() {
            widgets::h2(ui, "Top Songs");
            ui.add_space(8.0);
            self.track_list(ui, &data.tracks, None, RowQueue::Picked, "", 1);
        }
    }

    // -- search ----------------------------------------------------------------

    fn render_search(&mut self, ui: &mut Ui) {
        widgets::h2(ui, &format!("Results for '{}'", self.search_term));
        let term = self.search_term.clone();
        self.catalog.search.poll();
        if !term.is_empty()
            && self.catalog.search.value.is_none()
            && !self.catalog.search.busy()
            && self.catalog.search.error.is_none()
        {
            let state = self.backend.state.clone();
            let ctx = ui.ctx().clone();
            let rx = self.backend.call(&ctx, async move {
                shell::commands::search_catalog(&state, term).await
            });
            self.catalog.search.start(rx);
        }
        let err = self.catalog.search.error.clone();
        if !slot_ready(
            ui,
            "results",
            self.catalog.search.loading,
            widgets::PageSkeleton::Search,
            err.as_deref(),
            || self.catalog.search.clear(),
        ) {
            return;
        }
        let value = self.catalog.search.value.take();
        if let Some(data) = &value {
            self.render_search_results(ui, data);
        }
        self.catalog.search.value = value;
    }

    fn render_search_results(&mut self, ui: &mut Ui, data: &SearchResults) {
        if data.tracks.is_empty()
            && data.albums.is_empty()
            && data.playlists.is_empty()
            && data.artists.is_empty()
        {
            widgets::hint(ui, "No results.");
            return;
        }

        if !data.tracks.is_empty() {
            widgets::h3(ui, "Songs");
            ui.add_space(4.0);
            self.track_list(ui, &data.tracks, None, RowQueue::Picked, "", 1);
        }

        if !data.albums.is_empty() {
            ui.add_space(14.0);
            widgets::h3(ui, "Albums");
            ui.add_space(6.0);
            if let Some(i) = card_grid_culled(ui, data.albums.len(), |ui, i| {
                self.album_card_with_cover(ui, &data.albums[i], 300)
            }) {
                let id = data.albums[i].id.clone();
                self.open_album(&id);
            }
        }

        if !data.playlists.is_empty() {
            ui.add_space(14.0);
            widgets::h3(ui, "Playlists");
            ui.add_space(6.0);
            if let Some(i) = card_grid_culled(ui, data.playlists.len(), |ui, i| {
                self.playlist_card_with_cover(ui, &data.playlists[i], 300)
            }) {
                let id = data.playlists[i].id.clone();
                self.open_playlist(&id);
            }
        }

        if !data.artists.is_empty() {
            ui.add_space(14.0);
            widgets::h3(ui, "Artists");
            ui.add_space(6.0);
            if let Some(i) = card_grid_culled(ui, data.artists.len(), |ui, i| {
                self.artist_card_with_cover(ui, &data.artists[i], 300)
            }) {
                let id = data.artists[i].id.clone();
                self.open_artist(&id);
            }
        }
    }

    // -- playlists -------------------------------------------------------------

    /// Refetch the library playlist list when it is missing, older than
    /// `max_age`, or `restart` (screen just opened, or a local edit
    /// finished). A reload keeps the current list up until the new one
    /// arrives.
    pub(crate) fn sync_library_playlists(
        &mut self,
        ctx: &egui::Context,
        max_age: Duration,
        restart: bool,
    ) {
        self.catalog.playlists.poll();
        if !self.catalog.playlists.wants_fetch(max_age, restart) {
            return;
        }
        let state = self.backend.state.clone();
        let rx = self.backend.call(ctx, async move {
            shell::commands::library_playlists(&state).await
        });
        if self.catalog.playlists.value.is_none() {
            self.catalog.playlists.start(rx);
        } else {
            self.catalog.playlists.reload(rx);
        }
    }

    /// Same as [`Self::sync_library_playlists`] for one library playlist's
    /// tracks. Catalog playlists are not passed here — they are not
    /// edited from a phone or by collaborators.
    fn sync_playlist_detail(
        &mut self,
        ctx: &egui::Context,
        id: &str,
        max_age: Duration,
        restart: bool,
    ) {
        self.catalog.playlist.poll();
        if !self.catalog.playlist.wants_fetch(max_age, restart) {
            return;
        }
        let state = self.backend.state.clone();
        let id = id.to_owned();
        let rx = self.backend.call(ctx, async move {
            shell::commands::get_playlist(&state, id).await
        });
        if self.catalog.playlist.value.is_none() {
            self.catalog.playlist.start(rx);
        } else {
            self.catalog.playlist.reload(rx);
        }
    }

    pub(crate) fn playlist_menu_list(&mut self, ui: &mut Ui, mut on_pick: impl FnMut(String)) {
        match self.catalog.playlists.value.as_ref() {
            Some(list) if list.is_empty() => {
                ui.label("No playlists yet.");
            }
            Some(list) => {
                for p in list {
                    if ui.button(&p.name).clicked() {
                        on_pick(p.id.clone());
                        ui.close();
                    }
                }
            }
            None => {
                if let Some(err) = self.catalog.playlists.error.as_deref() {
                    ui.label(crate::backend::friendly_error(err));
                } else {
                    ui.label("Loading…");
                }
            }
        }
    }

    // -- playlists view --------------------------------------------------------

    /// Old `sharePlaylist`: library playlists publish on first share
    /// (backend returns the link); catalog items open their addressable URL.
    fn share_playlist_now(&mut self, ctx: &egui::Context, playlist: &Playlist) {
        if playlist.id.starts_with("p.") {
            let state = self.backend.state.clone();
            let pid = playlist.id.clone();
            self.backend
                .fire_playlist_edit(ctx, "share playlist", async move {
                    shell::commands::share_playlist(&state, pid).await
                });
        } else if let Some(url) = playlist.share_url.clone() {
            let _ = shell::open_url(url);
            self.set_status("Playlist link opened.");
        } else {
            self.set_status("No shareable link for this playlist yet.");
        }
    }

    /// Old `unsharePlaylistFlow` — privatize (no-op server-side when
    /// already private), then refresh the open detail.
    fn unshare_playlist_now(&mut self, ctx: &egui::Context, playlist: &Playlist) {
        let state = self.backend.state.clone();
        let pid = playlist.id.clone();
        self.backend
            .fire_playlist_edit(ctx, "unshare playlist", async move {
                shell::commands::unshare_playlist(&state, pid).await
            });
    }

    fn render_playlists(&mut self, ui: &mut Ui) {
        // Finish a grid-menu "Play" (fetch tracks → replace the queue).
        self.catalog.card_play.poll();
        if let Some(err) = self.catalog.card_play.error.take() {
            self.set_status(crate::backend::friendly_error(&err));
        }
        if let Some(detail) = self.catalog.card_play.value.take() {
            let entries = self.track_entries(&detail.tracks);
            let playable = !entries.is_empty();
            let ctx = ui.ctx().clone();
            self.play_queue(&ctx, entries, 0);
            if playable {
                self.note_recent_playlist(&detail.playlist.id, &detail.playlist.name);
            }
        }

        ui.horizontal(|ui| {
            widgets::h2(ui, "Playlists");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let new = egui::Button::new(
                    RichText::new("New playlist")
                        .color(c::WHITE)
                        .font(fonts::strong_font(13.0)),
                )
                .fill(c::ACCENT)
                .corner_radius(egui::CornerRadius::from(10.0))
                .min_size(vec2(124.0, 32.0));
                if ui
                    .add(new)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.catalog.dialog = Some(Dialog::NewPlaylist {
                        name: String::new(),
                        add_song: None,
                    });
                }
            });
        });
        ui.add_space(10.0);

        let restart = std::mem::take(&mut self.catalog.playlists_refresh);
        self.sync_library_playlists(ui.ctx(), PLAYLIST_POLL, restart);
        let err = self.catalog.playlists.error.clone();
        if !slot_ready(
            ui,
            "playlists",
            self.catalog.playlists.loading,
            widgets::PageSkeleton::Playlists,
            err.as_deref(),
            || self.catalog.playlists.clear(),
        ) {
            return;
        }
        let value = self.catalog.playlists.value.take();
        if let Some(list) = &value {
            if list.is_empty() {
                widgets::hint(ui, "No playlists yet — create one.");
            } else {
                if let Some(line) = count_phrase(list.len(), "playlist", "playlists") {
                    ui.label(RichText::new(line).size(13.0).color(c::DIM));
                    ui.add_space(8.0);
                }
                title_filter_box(ui, &mut self.catalog.playlist_list_query, "Filter by title");
                let query = self.catalog.playlist_list_query.clone();
                let shown: Vec<Playlist> = list
                    .iter()
                    .filter(|p| title_contains(&p.name, &query))
                    .cloned()
                    .collect();
                if shown.is_empty() {
                    widgets::hint(ui, "No playlists match.");
                } else {
                    // Row-culled cards with the right-click menu (open / rename /
                    // share / make private / play / delete).
                    let mut clicked: Option<usize> = None;
                    let mut acts: Vec<GridAct> = Vec::new();
                    let (cols, width) = widgets::cards_layout(ui, 150.0);
                    let cols = cols.max(1);
                    let card_h = width + 56.0;
                    let visible = ui.clip_rect().expand(ROW_CULL_MARGIN);
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
                        for row_start in (0..shown.len()).step_by(cols) {
                            let row_end = (row_start + cols).min(shown.len());
                            let row_rect = Rect::from_min_size(
                                ui.cursor().min,
                                vec2(ui.available_width().max(1.0), card_h),
                            );
                            if !visible.intersects(row_rect) {
                                ui.allocate_exact_size(
                                    vec2(ui.available_width().max(1.0), card_h),
                                    Sense::hover(),
                                );
                                continue;
                            }
                            ui.horizontal(|ui| {
                                for (i, p) in shown
                                    .iter()
                                    .enumerate()
                                    .skip(row_start)
                                    .take(row_end - row_start)
                                {
                                    let card = self.playlist_card_with_cover(ui, p, 300);
                                    let resp = widgets::card(ui, width, &card);
                                    if resp.clicked() {
                                        clicked = Some(i);
                                    }
                                    let editable =
                                        p.id.starts_with("p.") && p.can_edit != Some(false);
                                    resp.context_menu(|ui| {
                                        if ui.button("Open").clicked() {
                                            acts.push(GridAct::Open(i));
                                            ui.close();
                                        }
                                        if editable && ui.button("Rename…").clicked() {
                                            acts.push(GridAct::Rename(i));
                                            ui.close();
                                        }
                                        if ui.button("Share…").clicked() {
                                            acts.push(GridAct::Share(i));
                                            ui.close();
                                        }
                                        // Keep the make-private entry visible while
                                        // visibility is unknown (library list omits
                                        // it) — the backend no-ops when already private.
                                        let private = if p.is_public == Some(true) {
                                            "Make private ✓ public"
                                        } else {
                                            "Make private…"
                                        };
                                        if p.id.starts_with("p.")
                                            && p.is_public != Some(false)
                                            && ui.button(private).clicked()
                                        {
                                            acts.push(GridAct::Unshare(i));
                                            ui.close();
                                        }
                                        if ui.button("Play").clicked() {
                                            acts.push(GridAct::Play(i));
                                            ui.close();
                                        }
                                        if editable && ui.button("Delete…").clicked() {
                                            acts.push(GridAct::Delete(i));
                                            ui.close();
                                        }
                                    });
                                }
                            });
                        }
                    });

                    if let Some(i) = clicked {
                        let id = shown[i].id.clone();
                        self.open_playlist(&id);
                    }
                    let ctx = ui.ctx().clone();
                    for act in acts {
                        match act {
                            GridAct::Open(i) => {
                                let id = shown[i].id.clone();
                                self.open_playlist(&id);
                            }
                            GridAct::Play(i) => {
                                let state = self.backend.state.clone();
                                let pid = shown[i].id.clone();
                                let rx = self.backend.call(&ctx, async move {
                                    shell::commands::get_playlist(&state, pid).await
                                });
                                self.catalog.card_play.start(rx);
                            }
                            GridAct::Rename(i) => {
                                self.catalog.dialog = Some(Dialog::RenamePlaylist {
                                    id: shown[i].id.clone(),
                                    name: shown[i].name.clone(),
                                });
                            }
                            GridAct::Share(i) => {
                                let p = shown[i].clone();
                                self.share_playlist_now(&ctx, &p);
                            }
                            GridAct::Unshare(i) => {
                                let p = shown[i].clone();
                                self.unshare_playlist_now(&ctx, &p);
                            }
                            GridAct::Delete(i) => {
                                self.catalog.dialog = Some(Dialog::DeletePlaylist {
                                    id: shown[i].id.clone(),
                                    name: shown[i].name.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
        self.catalog.playlists.value = value;
    }

    // -- queue -------------------------------------------------------------------

    /// Right-hand drawer shared between the playback queue and P2P Jam.
    pub(crate) fn render_queue_pane(&mut self, ui: &mut egui::Ui) {
        if !self.settings.queue_open && !self.settings.jam_open {
            return;
        }
        // Keep `show_jam` aligned if only one flag was restored from settings.
        if self.settings.jam_open && !self.settings.queue_open {
            self.jam.show_jam = true;
        } else if self.settings.queue_open && !self.settings.jam_open {
            self.jam.show_jam = false;
        }

        let screen_w = ui.ctx().content_rect().width();
        let width = if screen_w < 1100.0 {
            (screen_w * 0.30).clamp(248.0, 290.0)
        } else {
            (screen_w * 0.23).clamp(280.0, 344.0)
        };
        egui::Panel::right("queue")
            .exact_size(width)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(c::PANEL).inner_margin(12.0))
            .show(ui, |ui| {
                let outer = ui.max_rect().expand(12.0);
                ui.painter().line_segment(
                    [outer.left_top(), outer.left_bottom()],
                    Stroke::new(1.0, c::LINE),
                );
                self.render_drawer_tabs(ui);
                ui.add_space(10.0);
                if self.jam.show_jam {
                    self.render_jam(ui);
                } else {
                    self.render_queue(ui);
                }
            });
    }

    fn render_drawer_tabs(&mut self, ui: &mut Ui) {
        let live = self.jam.live();
        let busy = self.jam.busy();
        let count = self.jam.participants.len().max(1);
        let live_dot = jam_path_color(self.jam.path, live && count > 1);

        ui.horizontal(|ui| {
            let close_w = 26.0;
            let gap = ui.spacing().item_spacing.x;
            let seg_w = (ui.available_width() - close_w - gap).max(120.0);
            let seg_h = 30.0;
            let (track, _) = ui.allocate_exact_size(vec2(seg_w, seg_h), Sense::hover());

            ui.painter().rect(
                track,
                CornerRadius::from(9.0),
                c::PANEL2,
                Stroke::new(1.0, c::LINE),
                egui::StrokeKind::Inside,
            );

            let pad = 3.0;
            let half_w = (track.width() - pad * 2.0) / 2.0;
            let left_r = Rect::from_min_size(
                egui::pos2(track.left() + pad, track.top() + pad),
                vec2(half_w, track.height() - pad * 2.0),
            );
            let right_r = Rect::from_min_size(
                egui::pos2(left_r.right(), track.top() + pad),
                vec2(half_w, track.height() - pad * 2.0),
            );

            let q_sel = !self.jam.show_jam;
            let j_sel = self.jam.show_jam;
            let pill_bg = Color32::from_rgb(0x28, 0x28, 0x34);

            // Queue tab segment
            let q_resp = ui
                .interact(
                    left_r,
                    ui.scope_id().with("drawer_tab_queue"),
                    Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            q_resp
                .widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, q_sel, "Queue"));
            if q_sel {
                ui.painter()
                    .rect_filled(left_r, CornerRadius::from(6.0), pill_bg);
            } else if q_resp.hovered() {
                ui.painter().rect_filled(
                    left_r,
                    CornerRadius::from(6.0),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 10),
                );
            }
            ui.painter().text(
                left_r.center(),
                Align2::CENTER_CENTER,
                "Queue",
                fonts::strong_font(12.5),
                if q_sel { c::TEXT } else { c::DIM },
            );
            if q_resp.clicked() {
                self.jam.show_jam = false;
                self.settings.queue_open = true;
                self.settings.jam_open = false;
            }

            // Jam tab segment
            let jam_label = if live {
                format!("Jam · {count}")
            } else {
                "Jam".to_string()
            };
            let j_resp = ui
                .interact(
                    right_r,
                    ui.scope_id().with("drawer_tab_jam"),
                    Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            j_resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Tab, true, j_sel, &jam_label)
            });
            if j_sel {
                ui.painter()
                    .rect_filled(right_r, CornerRadius::from(6.0), pill_bg);
            } else if j_resp.hovered() {
                ui.painter().rect_filled(
                    right_r,
                    CornerRadius::from(6.0),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 10),
                );
            }
            let text_c = if j_sel { c::TEXT } else { c::DIM };
            if live || busy {
                let galley =
                    ui.painter()
                        .layout_no_wrap(jam_label, fonts::strong_font(12.5), text_c);
                let dot_r = 3.2;
                let total_w = dot_r * 2.0 + 5.0 + galley.size().x;
                let start_x = right_r.center().x - total_w / 2.0;
                let dot_c = if busy && !live {
                    let t = ui.ctx().input(|i| i.time);
                    let a = ((t * 4.0).sin() * 0.35 + 0.65).clamp(0.25, 1.0) as f32;
                    ui.ctx().request_repaint_after(Duration::from_millis(60));
                    c::ACCENT.gamma_multiply(a)
                } else {
                    live_dot
                };
                ui.painter().circle_filled(
                    egui::pos2(start_x + dot_r, right_r.center().y),
                    dot_r,
                    dot_c,
                );
                ui.painter().galley(
                    egui::pos2(
                        start_x + dot_r * 2.0 + 5.0,
                        right_r.center().y - galley.size().y / 2.0,
                    ),
                    galley,
                    text_c,
                );
            } else {
                ui.painter().text(
                    right_r.center(),
                    Align2::CENTER_CENTER,
                    jam_label,
                    fonts::strong_font(12.5),
                    text_c,
                );
            }
            if j_resp.clicked() {
                self.jam.show_jam = true;
                self.settings.jam_open = true;
                self.settings.queue_open = false;
            }

            if icons::button(ui, vec2(close_w, close_w), icons::close, "Close panel").clicked() {
                self.settings.queue_open = false;
                self.settings.jam_open = false;
            }
        });
    }

    fn render_jam(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical()
            .id_salt("jam-pane")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if let Some(notice) = self.jam.notice.clone() {
                    let mut dismiss = false;
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 22))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 80),
                        ))
                        .corner_radius(CornerRadius::from(10.0))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&notice).size(12.0).color(c::ACCENT2),
                                    )
                                    .wrap(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if icons::button(
                                            ui,
                                            vec2(20.0, 20.0),
                                            icons::close,
                                            "Dismiss notice",
                                        )
                                        .clicked()
                                        {
                                            dismiss = true;
                                        }
                                    },
                                );
                            });
                        });
                    if dismiss {
                        self.jam.notice = None;
                    }
                    ui.add_space(8.0);
                }

                if self.jam.live() {
                    self.render_jam_live(ui);
                } else if self.jam.busy() {
                    self.render_jam_connecting(ui);
                } else {
                    self.render_jam_idle(ui);
                }
            });
    }

    fn render_jam_connecting(&mut self, ui: &mut Ui) {
        let hosting = self.jam.connecting == Some(JamRole::Host);
        let t = ui.ctx().input(|i| i.time);
        let pulse = ((t * 3.5).sin() * 0.25 + 0.75).clamp(0.4, 1.0) as f32;
        ui.ctx().request_repaint_after(Duration::from_millis(60));

        jam_card(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(10.0);
                let (badge, _) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
                // Subtle outer breathing halo
                ui.painter().circle_filled(
                    badge.center(),
                    24.0 + (1.0 - pulse) * 6.0,
                    c::ACCENT.gamma_multiply(0.18 * pulse),
                );
                icons::gradient_rounded_rect(ui.painter(), badge, [24.0; 4], c::ACCENT, c::ACCENT2);
                icons::users(ui.painter(), badge.shrink(6.0), c::WHITE);
                ui.add_space(12.0);
                ui.label(
                    RichText::new(if hosting {
                        "Starting your Jam…"
                    } else {
                        "Joining Jam…"
                    })
                    .font(fonts::strong_font(15.0))
                    .color(c::TEXT),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if hosting {
                        "Setting up an encrypted peer-to-peer room"
                    } else {
                        "Connecting to the host and syncing playback"
                    })
                    .size(12.0)
                    .color(c::DIM),
                );
                ui.add_space(14.0);
            });
            if jam_button(ui, "Cancel", JamBtnStyle::Secondary, None, true).clicked() {
                let ctx = ui.ctx().clone();
                self.jam_end(&ctx);
            }
        });
    }

    fn render_jam_idle(&mut self, ui: &mut Ui) {
        // Hero card
        jam_card(ui, |ui| {
            ui.horizontal(|ui| {
                let (emblem, _) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                icons::gradient_rounded_rect(
                    ui.painter(),
                    emblem,
                    [10.0; 4],
                    c::ACCENT,
                    c::ACCENT2,
                );
                icons::users(ui.painter(), emblem.shrink(4.0), c::WHITE);
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Listen together")
                            .font(fonts::strong_font(15.0))
                            .color(c::TEXT),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Real-time synced Apple Music. Direct P2P, no server needed.",
                            )
                            .size(12.0)
                            .color(c::DIM),
                        )
                        .wrap(),
                    );
                });
            });
        });

        ui.add_space(8.0);

        // Display name card
        jam_card(ui, |ui| {
            let name_lbl = ui.label(
                RichText::new("DISPLAY NAME")
                    .font(fonts::strong_font(10.5))
                    .color(c::DIM),
            );
            ui.add_space(4.0);
            let preview = if self.settings.jam_name.trim().is_empty() {
                "Listener".to_string()
            } else {
                self.settings.jam_name.trim().to_string()
            };
            ui.horizontal(|ui| {
                let (av, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                paint_jam_avatar(ui.painter(), av, &preview, true, &preview);
                ui.add(
                    egui::TextEdit::singleline(&mut self.settings.jam_name)
                        .hint_text("Listener")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(ui.available_width()),
                )
                .labelled_by(name_lbl.id);
            });
        });

        ui.add_space(8.0);

        // Host card
        jam_card(ui, |ui| {
            if jam_button(
                ui,
                "Start a Jam",
                JamBtnStyle::Primary,
                Some(icons::users),
                true,
            )
            .clicked()
            {
                let ctx = ui.ctx().clone();
                self.jam_start(&ctx);
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Guests can control")
                            .font(fonts::strong_font(12.5))
                            .color(c::TEXT),
                    );
                    ui.label(
                        RichText::new("Play, pause, skip & seek")
                            .size(11.0)
                            .color(c::DIM),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    jam_toggle(
                        ui,
                        &mut self.settings.jam_guests_can_control,
                        "Guests can control playback",
                    );
                });
            });
        });

        ui.add_space(10.0);

        // Divider
        ui.horizontal(|ui| {
            let label = "or join with a code";
            let galley =
                ui.painter()
                    .layout_no_wrap(label.to_string(), fonts::body_font(11.5), c::DIM);
            let total_w = ui.available_width();
            let line_w = ((total_w - galley.size().x - 16.0) / 2.0).max(8.0);
            let (rect, _) = ui.allocate_exact_size(vec2(total_w, 16.0), Sense::hover());
            let y = rect.center().y;
            ui.painter().line_segment(
                [
                    egui::pos2(rect.left(), y),
                    egui::pos2(rect.left() + line_w, y),
                ],
                Stroke::new(1.0, c::LINE),
            );
            ui.painter().galley(
                egui::pos2(
                    rect.center().x - galley.size().x / 2.0,
                    y - galley.size().y / 2.0,
                ),
                galley,
                c::DIM,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(rect.right() - line_w, y),
                    egui::pos2(rect.right(), y),
                ],
                Stroke::new(1.0, c::LINE),
            );
        });

        ui.add_space(10.0);

        // Join card
        jam_card(ui, |ui| {
            let code_lbl = ui.label(
                RichText::new("INVITE CODE")
                    .font(fonts::strong_font(10.5))
                    .color(c::DIM),
            );
            ui.add_space(4.0);
            let resp = ui
                .add(
                    egui::TextEdit::singleline(&mut self.jam.invite_input)
                        .hint_text("sonora-jam:1:…")
                        .font(egui::FontId::monospace(12.0))
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(ui.available_width()),
                )
                .labelled_by(code_lbl.id);
            let submitted = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let has_code = !self.jam.invite_input.trim().is_empty();
            ui.add_space(8.0);
            let clicked = jam_button(
                ui,
                "Join Jam",
                JamBtnStyle::Secondary,
                Some(icons::link),
                has_code,
            )
            .clicked();
            if (clicked || submitted) && has_code {
                let ctx = ui.ctx().clone();
                self.jam_join(&ctx);
            }
        });
    }

    fn render_jam_live(&mut self, ui: &mut Ui) {
        let participants = self.jam.participants.clone();
        let host = self.jam.is_host();
        let ticket = self.jam.ticket.clone();
        let count = participants.len().max(1);
        let has_peers = count > 1 || !host;

        // Live status header
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Live Jam")
                        .font(fonts::strong_font(17.0))
                        .color(c::TEXT),
                );
                ui.label(
                    RichText::new(if host {
                        "Hosting session"
                    } else {
                        "Listening along"
                    })
                    .size(11.5)
                    .color(c::DIM),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let dot = jam_path_color(self.jam.path, has_peers);
                let pill_text = if host && !has_peers {
                    "Waiting".to_string()
                } else {
                    match self.jam.rtt_ms {
                        Some(ms) => format!("{} · {ms} ms", self.jam.path.label()),
                        None => self.jam.path.label().to_string(),
                    }
                };
                paint_status_pill(ui, &pill_text, dot);
            });
        });

        ui.add_space(10.0);

        // Host invite card
        if host {
            let copied = self
                .jam
                .copied_at
                .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
            if copied {
                ui.ctx().request_repaint_after(Duration::from_millis(120));
            }
            jam_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("INVITE FRIENDS")
                            .font(fonts::strong_font(10.5))
                            .color(c::DIM),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("E2E P2P").size(10.5).color(c::DIM));
                    });
                });
                ui.add_space(6.0);

                // Clickable truncated code preview pill
                let preview = short_ticket(&ticket);
                let (code_rect, code_resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
                let code_resp = code_resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Click to copy invite code");
                let stroke_c = if code_resp.hovered() {
                    c::ACCENT2
                } else {
                    c::LINE
                };
                ui.painter().rect(
                    code_rect,
                    CornerRadius::from(8.0),
                    c::BG,
                    Stroke::new(1.0, stroke_c),
                    egui::StrokeKind::Inside,
                );
                let icon_box = Rect::from_center_size(
                    egui::pos2(code_rect.right() - 16.0, code_rect.center().y),
                    vec2(22.0, 22.0),
                );
                if copied {
                    icons::check(ui.painter(), icon_box, Color32::from_rgb(0x34, 0xd3, 0x99));
                } else {
                    icons::copy(
                        ui.painter(),
                        icon_box,
                        if code_resp.hovered() { c::TEXT } else { c::DIM },
                    );
                }
                let text_w = (code_rect.width() - 36.0).max(20.0);
                widgets::paint_truncated(
                    ui.painter(),
                    &preview,
                    egui::FontId::monospace(11.5),
                    egui::pos2(code_rect.left() + 10.0, code_rect.center().y - 7.0),
                    text_w,
                    c::TEXT,
                );

                ui.add_space(8.0);
                let (btn_label, btn_style, btn_icon): (
                    &str,
                    JamBtnStyle,
                    fn(&egui::Painter, Rect, Color32),
                ) = if copied {
                    ("Copied to clipboard", JamBtnStyle::Success, icons::check)
                } else {
                    ("Copy invite code", JamBtnStyle::Primary, icons::copy)
                };
                let btn_clicked =
                    jam_button(ui, btn_label, btn_style, Some(btn_icon), !ticket.is_empty())
                        .clicked();
                if (btn_clicked || code_resp.clicked()) && !ticket.is_empty() {
                    ui.ctx().copy_text(ticket.clone());
                    self.jam.copied_at = Some(Instant::now());
                    self.set_status("Invite code copied.");
                }
            });
            ui.add_space(8.0);
        }

        // Permissions card
        jam_card(ui, |ui| {
            if host {
                let mut control = self.settings.jam_guests_can_control;
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Guests can control")
                                .font(fonts::strong_font(12.5))
                                .color(c::TEXT),
                        );
                        ui.label(
                            RichText::new("Play, pause, skip & seek")
                                .size(11.0)
                                .color(c::DIM),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if jam_toggle(ui, &mut control, "Guests can control playback")
                            .on_hover_text(
                                "When off, guests can still add songs and remove ones they added",
                            )
                            .changed()
                        {
                            self.jam_set_control(control);
                        }
                    });
                });
            } else {
                let open = self.jam.guests_can_control;
                ui.horizontal(|ui| {
                    let (dot_r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                    ui.painter().circle_filled(
                        dot_r.center(),
                        4.0,
                        if open {
                            Color32::from_rgb(0x34, 0xd3, 0x99)
                        } else {
                            c::DIM
                        },
                    );
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(if open {
                                "Shared playback controls"
                            } else {
                                "Host controls playback"
                            })
                            .font(fonts::strong_font(12.5))
                            .color(c::TEXT),
                        );
                        ui.label(
                            RichText::new(if open {
                                "Anyone can play, pause, skip, seek & add songs"
                            } else {
                                "You can add songs to the shared queue"
                            })
                            .size(11.0)
                            .color(c::DIM),
                        );
                    });
                });
            }
        });

        ui.add_space(8.0);

        // Participants card
        let mut kick: Option<String> = None;
        jam_card(ui, |ui| {
            ui.label(
                RichText::new(format!("LISTENING · {count}"))
                    .font(fonts::strong_font(10.5))
                    .color(c::DIM),
            );
            ui.add_space(6.0);
            let self_id = self.jam.peer_id.as_str();
            for person in &participants {
                let is_self = !self_id.is_empty() && person.peer_id == self_id;
                let row_h = 34.0;
                let (row_r, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::hover());
                let av = Rect::from_min_size(
                    egui::pos2(row_r.left(), row_r.center().y - 13.0),
                    vec2(26.0, 26.0),
                );
                paint_jam_avatar(ui.painter(), av, &person.name, person.host, &person.peer_id);

                // Reserve right slot for HOST pill or Kick button
                let right_w = if person.host {
                    44.0
                } else if host {
                    26.0
                } else {
                    0.0
                };
                let name_x = av.right() + 9.0;
                let name_w = (row_r.right() - name_x - right_w - 4.0).max(20.0);
                let display = if is_self {
                    format!("{} (you)", person.name)
                } else {
                    person.name.clone()
                };
                widgets::paint_truncated(
                    ui.painter(),
                    &display,
                    if is_self {
                        fonts::strong_font(13.0)
                    } else {
                        fonts::body_font(13.0)
                    },
                    egui::pos2(name_x, row_r.center().y - 8.0),
                    name_w,
                    c::TEXT,
                );

                if person.host {
                    let pill = Rect::from_center_size(
                        egui::pos2(row_r.right() - 20.0, row_r.center().y),
                        vec2(40.0, 18.0),
                    );
                    ui.painter().rect_filled(
                        pill,
                        CornerRadius::from(9.0),
                        Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 34),
                    );
                    ui.painter().text(
                        pill.center(),
                        Align2::CENTER_CENTER,
                        "HOST",
                        fonts::strong_font(9.5),
                        c::ACCENT2,
                    );
                } else if host {
                    let btn_r = Rect::from_center_size(
                        egui::pos2(row_r.right() - 12.0, row_r.center().y),
                        vec2(24.0, 24.0),
                    );
                    let resp = ui
                        .interact(
                            btn_r,
                            ui.scope_id().with(("jam_kick", &person.peer_id)),
                            Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format!("Remove {} from jam", person.name));
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::Role::Button,
                            true,
                            format!("Remove {}", person.name),
                        )
                    });
                    if resp.hovered() {
                        ui.painter().rect_filled(
                            btn_r,
                            CornerRadius::from(12.0),
                            Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 40),
                        );
                    }
                    icons::close(
                        ui.painter(),
                        btn_r,
                        if resp.hovered() { c::ACCENT2 } else { c::DIM },
                    );
                    if resp.clicked() {
                        kick = Some(person.peer_id.clone());
                    }
                }
            }

            if host && participants.len() <= 1 {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("Share your invite code — friends appear here as they join.")
                            .size(11.5)
                            .color(c::DIM),
                    )
                    .wrap(),
                );
            }
        });
        if let Some(id) = kick {
            self.jam_kick(&id);
        }

        ui.add_space(8.0);

        // Shared queue mini-preview card
        let q_len = self.player.queue.len();
        let cur_idx = self.player.index.unwrap_or(0);
        let mut open_queue = false;
        jam_card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("SHARED QUEUE")
                        .font(fonts::strong_font(10.5))
                        .color(c::DIM),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let link_label = if q_len > 0 {
                        format!("View all ({q_len}) →")
                    } else {
                        "Open queue →".to_string()
                    };
                    let resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(&link_label)
                                    .font(fonts::strong_font(11.5))
                                    .color(c::ACCENT2),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.clicked() {
                        open_queue = true;
                    }
                });
            });
            ui.add_space(6.0);
            if q_len == 0 {
                ui.label(
                    RichText::new("Nothing queued yet — play or add any song.")
                        .size(12.0)
                        .color(c::DIM),
                );
            } else {
                let start = cur_idx.min(q_len.saturating_sub(1));
                let end = (start + 3).min(q_len);
                for i in start..end {
                    let e = &self.player.queue[i];
                    let is_now = self.player.index == Some(i);
                    let title = e.item.title.as_deref().unwrap_or("Track");
                    let artist = e.item.artist.as_deref().unwrap_or("");
                    let sub = if !e.added_by.is_empty() && !artist.is_empty() {
                        format!("{artist} · {}", e.added_by)
                    } else if !e.added_by.is_empty() {
                        format!("Added by {}", e.added_by)
                    } else {
                        artist.to_string()
                    };

                    let (row_r, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
                    let text_x = if is_now {
                        ui.painter().circle_filled(
                            egui::pos2(row_r.left() + 4.0, row_r.center().y),
                            3.0,
                            c::ACCENT,
                        );
                        row_r.left() + 14.0
                    } else {
                        row_r.left()
                    };
                    let text_w = (row_r.right() - text_x).max(20.0);
                    widgets::paint_truncated(
                        ui.painter(),
                        title,
                        if is_now {
                            fonts::strong_font(12.5)
                        } else {
                            fonts::body_font(12.5)
                        },
                        egui::pos2(text_x, row_r.top() + 2.0),
                        text_w,
                        if is_now { c::ACCENT2 } else { c::TEXT },
                    );
                    if !sub.is_empty() {
                        widgets::paint_truncated(
                            ui.painter(),
                            &sub,
                            fonts::body_font(11.0),
                            egui::pos2(text_x, row_r.top() + 18.0),
                            text_w,
                            c::DIM,
                        );
                    }
                }
            }
        });
        if open_queue {
            self.jam.show_jam = false;
            self.settings.queue_open = true;
            self.settings.jam_open = false;
        }

        ui.add_space(12.0);

        let leave = if host { "End Jam" } else { "Leave Jam" };
        if jam_button(ui, leave, JamBtnStyle::Danger, None, true).clicked() {
            let ctx = ui.ctx().clone();
            self.jam_end(&ctx);
        }
        ui.add_space(4.0);
    }

    fn render_queue(&mut self, ui: &mut Ui) {
        if self.jam.live() {
            let n = self.jam.participants.len().max(1);
            let dot = jam_path_color(self.jam.path, n > 1 || !self.jam.is_host());
            let mut jump = false;
            let frame_resp = egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 20))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 70),
                ))
                .corner_radius(CornerRadius::from(10.0))
                .inner_margin(Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (dot_r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 3.5, dot);
                        ui.label(
                            RichText::new(format!("Live Jam · {n} listening"))
                                .font(fonts::strong_font(12.0))
                                .color(c::TEXT),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new("Manage →")
                                    .font(fonts::strong_font(11.5))
                                    .color(c::ACCENT2),
                            );
                        });
                    });
                })
                .response
                .interact(Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Open Jam panel");
            if frame_resp.clicked() {
                jump = true;
            }
            if jump {
                self.jam.show_jam = true;
                self.settings.jam_open = true;
                self.settings.queue_open = false;
            }
            ui.add_space(8.0);
        }

        let guest_locked = self.jam.is_guest() && !self.jam.guests_can_control;
        ui.horizontal(|ui| {
            widgets::h2(
                ui,
                if self.jam.live() {
                    "Shared Queue"
                } else {
                    "Queue"
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let clear_btn = ui
                    .add_enabled(!guest_locked, egui::Button::new("Clear"))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(if guest_locked {
                        "Only the host can clear the queue"
                    } else {
                        "Clear queue"
                    });
                if clear_btn.clicked() {
                    let ctx = ui.ctx().clone();
                    self.queue_clear(&ctx);
                    self.set_status("Queue cleared.");
                }
            });
        });
        let count = self.player.queue.len();
        ui.horizontal(|ui| {
            let inf_disabled = self.jam.is_guest();
            if ui
                .add_enabled(
                    !inf_disabled,
                    egui::Checkbox::new(&mut self.settings.infinite, "Infinite"),
                )
                .on_hover_text(if inf_disabled {
                    "The host manages infinite radio during a jam"
                } else {
                    "Keep playing similar songs when the queue runs out"
                })
                .changed()
            {
                if self.settings.infinite {
                    // A loop would still repeat and ignore the queue fill
                    // this checkbox just turned on.
                    self.settings.loop_one = false;
                    self.settings.loop_queue = false;
                    self.player.cancel_radio_retry();
                    self.player.arm_radio();
                } else {
                    // Toggling off cancels the pending fill retry (old
                    // cancelRadioRetry on the toggle).
                    self.player.cancel_radio_retry();
                }
            }
            let tr_disabled = self.jam.is_guest();
            ui.add_enabled_ui(!tr_disabled, |ui| {
                let label = if self.settings.transition.mode.uses_duration() {
                    format!(
                        "{} {}s",
                        self.settings.transition.mode.label(),
                        self.settings.transition.clamped_duration_ms() / 1000
                    )
                } else {
                    self.settings.transition.mode.label().to_string()
                };
                egui::ComboBox::from_id_salt("queue_transition_mode")
                    .selected_text(label)
                    .width(108.0)
                    .show_ui(ui, |ui| {
                        for &mode in shell::TransitionMode::ALL {
                            ui.selectable_value(
                                &mut self.settings.transition.mode,
                                mode,
                                mode.label(),
                            )
                            .on_hover_text(mode.description());
                        }
                    });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(if count == 1 {
                        "1 song".to_string()
                    } else {
                        format!("{count} songs")
                    })
                    .size(12.0)
                    .color(c::DIM),
                );
            });
        });
        ui.add_space(6.0);

        let queue_len = self.player.queue.len();
        if queue_len == 0 {
            widgets::hint(ui, "Nothing queued.");
            return;
        }
        let current = self.player.index;
        let follow = self.queue_follow;
        let mut acts: Vec<QueueAct> = Vec::new();
        let mut nav: Vec<NavAct> = Vec::new();
        egui::ScrollArea::vertical()
            .id_salt("queue-pane")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let visible = ui.clip_rect().expand(ROW_CULL_MARGIN);
                for i in 0..queue_len {
                    let row_rect = Rect::from_min_size(
                        ui.cursor().min,
                        vec2(ui.available_width().max(1.0), TRACK_ROW_H),
                    );
                    let need_scroll = current == Some(i) && follow != current;
                    if !need_scroll && !visible.intersects(row_rect) {
                        ui.allocate_exact_size(
                            vec2(ui.available_width().max(1.0), TRACK_ROW_H),
                            Sense::hover(),
                        );
                        continue;
                    }
                    let e = self.player.queue[i].clone();
                    let title = e
                        .item
                        .title
                        .clone()
                        .unwrap_or_else(|| format!("Track {}", e.item.id));
                    let cover = e
                        .art
                        .as_ref()
                        .and_then(|a| self.covers.get(ui.ctx(), &self.backend, a, 60));
                    let row = TrackRow {
                        num: Some(i as u32 + 1),
                        letter: title.trim().chars().next(),
                        cover,
                        title,
                        artist: e.item.artist.clone().unwrap_or_default(),
                        album: e.album.clone().unwrap_or_default(),
                        duration: e.duration_ms.map(widgets::fmt_time),
                        unavailable: self.player.dead.contains(&e.item.id),
                        current: current == Some(i),
                        radio: e.radio,
                        added_by: e.added_by.clone(),
                        saved: e.item.kind != "file" && self.is_saved(&e.item.id),
                        pending: e.item.kind != "file"
                            && self.library.pending_ids.contains(&e.item.id),
                        failed: e.item.kind != "file"
                            && self.library.failed.contains_key(&e.item.id),
                        ..Default::default()
                    };
                    let hit = widgets::track_row(ui, &row);
                    if row.current && follow != current {
                        hit.response.scroll_to_me(Some(egui::Align::Center));
                    }
                    if let Some(err) = self.library.failed.get(&e.item.id) {
                        hit.response.clone().on_hover_text(err);
                    }
                    let artist = e.item.artist.clone().unwrap_or_default();
                    let album = e.album.clone().unwrap_or_default();
                    if hit.artist_clicked {
                        nav.push(NavAct::Artist { name: artist });
                    } else if hit.album_clicked {
                        nav.push(NavAct::Album { artist, album });
                    } else if hit.response.clicked() {
                        acts.push(QueueAct::Jump(i));
                    }
                    hit.response.context_menu(|ui| {
                        if ui.button("Play").clicked() {
                            acts.push(QueueAct::Jump(i));
                            ui.close();
                        }
                        if ui.button("Play next").clicked() {
                            acts.push(QueueAct::PlayNext(i));
                            ui.close();
                        }
                        if ui.button("♥ Add to favorites").clicked() {
                            acts.push(QueueAct::Fav(i));
                            ui.close();
                        }
                        if ui.button("Remove from queue").clicked() {
                            acts.push(QueueAct::Remove(i));
                            ui.close();
                        }
                        if e.item.kind != "file" {
                            if self.is_saved(&e.item.id) {
                                if ui.button("Remove download").clicked() {
                                    acts.push(QueueAct::RemoveDownload(i));
                                    ui.close();
                                }
                            } else if ui.button("Download").clicked() {
                                acts.push(QueueAct::Download(i));
                                ui.close();
                            }
                        }
                        ui.separator();
                        track_nav_menu(
                            ui,
                            &e.item.id,
                            e.item.title.as_deref().unwrap_or_default(),
                            e.item.artist.as_deref().unwrap_or_default(),
                            e.album.as_deref().unwrap_or_default(),
                            &mut nav,
                        );
                        ui.menu_button("Add to playlist", |ui| {
                            self.sync_library_playlists(ui.ctx(), PLAYLIST_MENU_MAX_AGE, false);
                            self.playlist_menu_list(ui, |id| acts.push(QueueAct::AddTo(id, i)));
                        });
                        if ui.button("+ New playlist…").clicked() {
                            acts.push(QueueAct::NewPlaylistWith(i));
                            ui.close();
                        }
                    });
                }
            });
        self.queue_follow = current;

        let entries = if acts.is_empty() {
            Vec::new()
        } else {
            self.player.queue.clone()
        };
        for act in acts {
            match act {
                QueueAct::Jump(i) => {
                    let ctx = ui.ctx().clone();
                    self.jump_to(&ctx, i);
                }
                QueueAct::PlayNext(i) => {
                    let ctx = ui.ctx().clone();
                    let mut e = entries[i].clone();
                    e.radio = false;
                    self.queue_play_next(&ctx, vec![e]);
                    self.set_status("Playing next.");
                }
                QueueAct::Fav(i) => {
                    let state = self.backend.state.clone();
                    let ctx = ui.ctx().clone();
                    let song = entries[i].item.id.clone();
                    self.backend.fire_msg(&ctx, "favorites", async move {
                        shell::commands::add_to_favorites(&state, vec![song]).await
                    });
                }
                QueueAct::Remove(i) => {
                    self.queue_remove(i);
                    self.set_status("Removed from queue.");
                }
                QueueAct::Download(i) => {
                    let title = entries[i]
                        .item
                        .title
                        .clone()
                        .unwrap_or_else(|| entries[i].item.id.clone());
                    let ctx = ui.ctx().clone();
                    self.enqueue_download(
                        &ctx,
                        vec![entries[i].item.id.clone()],
                        format!("Track · {title}"),
                    );
                }
                QueueAct::RemoveDownload(i) => {
                    let ctx = ui.ctx().clone();
                    self.remove_download(&ctx, entries[i].item.id.clone());
                }
                QueueAct::AddTo(playlist_id, i) => {
                    let state = self.backend.state.clone();
                    let ctx = ui.ctx().clone();
                    let song = entries[i].item.id.clone();
                    self.backend
                        .fire_playlist_edit(&ctx, "add to playlist", async move {
                            shell::commands::add_to_playlist(&state, playlist_id, vec![song]).await
                        });
                }
                QueueAct::NewPlaylistWith(i) => {
                    self.catalog.dialog = Some(Dialog::NewPlaylist {
                        name: String::new(),
                        add_song: Some(entries[i].item.id.clone()),
                    });
                }
            }
        }
        // Shared tail actions (Lyrics / Artist→ / Album→).
        let ctx = ui.ctx().clone();
        self.run_nav(&ctx, nav);
    }

    // -- lyrics ----------------------------------------------------------------

    /// The lyrics view: header (target title — artist + caption), then the
    /// synced karaoke list (old view-lyrics: buildLyricList +
    /// applyLyricClasses + applyWordFill + click-to-seek) or the plain /
    /// loading / error states. The engine advances against the smooth
    /// position clock every frame, so the fill and classes stay live.
    fn render_lyrics(&mut self, ui: &mut Ui) {
        let playing_id = self.now_playing_id();
        let pos = self.player.clock.est();
        // `tick_lyrics` already advanced the engine this frame. Scroll when
        // that advance moved the primary line.
        let scroll_to = self.lyrics.take_pending_scroll();
        let live = self.lyrics.live(playing_id.as_deref());
        let focused = self.settings.lyrics_focus;
        let state = self.lyrics.state();

        let col_w = ui.available_width().min(760.0);
        let mut seeks: Vec<u64> = Vec::new();
        let mut open_lyric_artist: Option<String> = None;
        ui.vertical_centered(|ui| {
            widgets::h2(ui, "Lyrics");
            let engine = &self.lyrics.engine;
            if engine.title().is_empty() {
                ui.add_space(4.0);
                widgets::hint(ui, "Pick a track → Lyrics.");
                return;
            }
            ui.label(
                RichText::new(engine.title())
                    .font(fonts::strong_font(17.0))
                    .color(c::TEXT),
            );
            let lyric_artist = engine.artist().to_owned();
            if !lyric_artist.is_empty()
                && widgets::name_link(
                    ui,
                    &lyric_artist,
                    fonts::body_font(14.0),
                    c::DIM,
                    "Open artist",
                )
            {
                open_lyric_artist = Some(lyric_artist);
            }
            // Caption (old lyricCaption) — synced lines only.
            if matches!(state, LyricState::Lines) {
                let caption = engine.caption(live, focused);
                if !caption.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new(caption).size(12.0).color(c::DIM));
                }
            }
            ui.add_space(8.0);
            match state {
                LyricState::Loading => {
                    widgets::page_skeleton(ui, widgets::PageSkeleton::Lyrics);
                }
                LyricState::Error(e) => show_lyric_notice(ui, &e),
                LyricState::Text => {
                    for para in engine.text().split('\n') {
                        ui.label(
                            RichText::new(para)
                                .font(fonts::strong_font(24.0))
                                .color(c::WHITE),
                        );
                    }
                }
                LyricState::Lines => {
                    seeks = lyric_lines(ui, engine, focused, pos, col_w, scroll_to, true);
                }
            }
            ui.add_space(48.0);
        });
        if let Some(name) = open_lyric_artist {
            let ctx = ui.ctx().clone();
            self.open_artist_by_name(&ctx, &name);
        }
        // Click a line/word → jump to its timing (old lyrics click handler
        // called markSeek + player_seek per container).
        for ms in seeks {
            let ctx = ui.ctx().clone();
            self.on_seek(&ctx, ms);
        }
    }

    // -- album detail -------------------------------------------------------------

    fn render_album(&mut self, ui: &mut Ui) {
        if back_button(ui) {
            self.back();
            return;
        }
        ui.add_space(6.0);
        self.catalog.albums.poll();
        let id = self.catalog.album_id.clone();
        if id.is_empty() {
            widgets::hint(ui, "No album selected.");
            return;
        }
        if self.catalog.albums.value.is_none()
            && !self.catalog.albums.busy()
            && self.catalog.albums.error.is_none()
        {
            let state = self.backend.state.clone();
            let ctx = ui.ctx().clone();
            let rx =
                self.backend.call(
                    &ctx,
                    async move { shell::commands::get_album(&state, id).await },
                );
            self.catalog.albums.start(rx);
        }
        let err = self.catalog.albums.error.clone();
        if !slot_ready(
            ui,
            "album",
            self.catalog.albums.loading,
            widgets::PageSkeleton::Album,
            err.as_deref(),
            || self.catalog.albums.clear(),
        ) {
            return;
        }
        let value = self.catalog.albums.value.take();
        if let Some(detail) = &value {
            self.render_album_inner(ui, detail);
        }
        self.catalog.albums.value = value;
    }

    fn render_album_inner(&mut self, ui: &mut Ui, detail: &AlbumDetail) {
        let album = &detail.album;
        // Animated album head (old `#detailMotionVideo`): keyed by album,
        // fetched once, free-running while the page is open — the still
        // paints until the first frame lands and after any failure.
        let motion_cover = if self.settings.motion_covers {
            let key = format!("a:{}", album.id);
            self.motion
                .ensure_art(ui.ctx(), &self.backend, &key, None, Some(album.id.clone()));
            let url = self.motion.url(&key, crate::motion::Slot::Detail);
            self.motion
                .demand(crate::motion::Slot::Detail, &key, url.as_deref());
            self.motion.tex(crate::motion::Slot::Detail, &key)
        } else {
            None
        };
        let cover = motion_cover.or_else(|| {
            album.artwork.as_ref().and_then(|a| {
                let ask = a
                    .width
                    .filter(|w| *w > 0)
                    .map(|w| 600.min(w))
                    .unwrap_or(600)
                    .max(16);
                self.covers.get(ui.ctx(), &self.backend, &a.url, ask)
            })
        });
        let letter = album
            .title
            .trim()
            .chars()
            .find(|ch| ch.is_alphanumeric())
            .unwrap_or('\u{266a}');
        detail_head(ui, cover.as_ref(), letter, |ui| {
            widgets::h3(ui, release_kind_label(album));
            ui.add_space(4.0);
            ui.label(
                RichText::new(&album.title)
                    .font(fonts::strong_font(32.0))
                    .color(c::TEXT),
            );
            let artist_name = album.artist.trim();
            if !artist_name.is_empty()
                && widgets::name_link(
                    ui,
                    artist_name,
                    fonts::body_font(15.0),
                    c::ACCENT2,
                    "Open artist",
                )
            {
                let ctx = ui.ctx().clone();
                self.open_artist_by_name(&ctx, artist_name);
            }
            let meta = album_meta(album, &detail.tracks);
            if !meta.is_empty() {
                ui.add_space(2.0);
                ui.label(RichText::new(meta).size(13.0).color(c::DIM));
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                self.draw_play_shuffle(ui, &detail.tracks);
                more_menu(ui, "Album actions", |ui| {
                    if ui
                        .add_enabled(!detail.tracks.is_empty(), egui::Button::new("Add to queue"))
                        .clicked()
                    {
                        let entries = self.track_entries(&detail.tracks);
                        let ctx = ui.ctx().clone();
                        self.queue_append(&ctx, entries);
                        self.set_status("Added to queue.");
                        ui.close();
                    }
                    if ui
                        .add_enabled(!detail.tracks.is_empty(), egui::Button::new("Download"))
                        .clicked()
                    {
                        let ids: Vec<String> = detail
                            .tracks
                            .iter()
                            .filter(|t| !t.unavailable)
                            .map(|t| t.id.clone())
                            .collect();
                        let ctx = ui.ctx().clone();
                        self.enqueue_download(&ctx, ids, format!("Album · {}", album.title));
                        ui.close();
                    }
                });
            });
            ui.add_space(28.0);
            if self.catalog.album_query_for != album.id {
                self.catalog.album_query_for = album.id.clone();
                self.catalog.album_track_query.clear();
            }
            title_filter_box(ui, &mut self.catalog.album_track_query, "Filter by title");
        });
        ui.add_space(22.0);
        let query = self.catalog.album_track_query.clone();
        self.track_list(ui, &detail.tracks, None, RowQueue::List, &query, 1);
    }

    // -- artist detail -------------------------------------------------------------

    fn render_artist(&mut self, ui: &mut Ui) {
        if back_button(ui) {
            self.back();
            return;
        }
        ui.add_space(6.0);
        self.catalog.artists.poll();
        let id = self.catalog.artist_id.clone();
        if id.is_empty() {
            widgets::hint(ui, "No artist selected.");
            return;
        }
        if self.catalog.artists.value.is_none()
            && !self.catalog.artists.busy()
            && self.catalog.artists.error.is_none()
        {
            let state = self.backend.state.clone();
            let ctx = ui.ctx().clone();
            let rx = self.backend.call(&ctx, async move {
                shell::commands::get_artist(&state, id).await
            });
            self.catalog.artists.start(rx);
        }
        let err = self.catalog.artists.error.clone();
        if !slot_ready(
            ui,
            "artist",
            self.catalog.artists.loading,
            widgets::PageSkeleton::Artist,
            err.as_deref(),
            || self.catalog.artists.clear(),
        ) {
            return;
        }
        let value = self.catalog.artists.value.take();
        if let Some(detail) = &value {
            self.render_artist_inner(ui, detail);
        }
        self.catalog.artists.value = value;
    }

    fn render_artist_inner(&mut self, ui: &mut Ui, detail: &ArtistDetail) {
        if self.catalog.artist_bio_for != detail.artist.id {
            self.catalog.artist_bio_for = detail.artist.id.clone();
            self.catalog.artist_bio_open = false;
        }
        if self.catalog.release_query_for != detail.artist.id {
            self.catalog.release_query_for = detail.artist.id.clone();
            self.catalog.release_query.clear();
        }

        self.artist_hero(ui, detail);

        if let Some(text) = detail.editorial.as_deref().filter(|t| !t.is_empty()) {
            ui.add_space(12.0);
            self.artist_editorial(ui, text);
        }

        if !detail.top_songs.is_empty() {
            ui.add_space(18.0);
            widgets::h2(ui, "Top Songs");
            ui.add_space(4.0);
            self.track_list(ui, &detail.top_songs, None, RowQueue::List, "", 1);
        }

        if let Some(latest) = detail.albums.first() {
            ui.add_space(18.0);
            widgets::h2(ui, "Latest Release");
            ui.add_space(8.0);
            if self.latest_release(ui, latest) {
                let id = latest.id.clone();
                self.open_album(&id);
            }
        }

        if detail.albums.is_empty() {
            if detail.top_songs.is_empty() {
                ui.add_space(14.0);
                widgets::hint(ui, "No albums to show.");
            }
        } else {
            ui.add_space(18.0);
            widgets::h2(ui, "Discography");
            ui.add_space(8.0);
            title_filter_box(ui, &mut self.catalog.release_query, "Filter discography");
            let query = self.catalog.release_query.clone();
            let mut albums = Vec::new();
            let mut eps = Vec::new();
            let mut singles = Vec::new();
            for album in &detail.albums {
                if !title_contains(&album.title, &query) {
                    continue;
                }
                match release_kind(album.is_single, album.track_count, &album.title) {
                    ReleaseKind::Album => albums.push(album.clone()),
                    ReleaseKind::Ep => eps.push(album.clone()),
                    ReleaseKind::Single => singles.push(album.clone()),
                }
            }
            if albums.is_empty() && eps.is_empty() && singles.is_empty() {
                widgets::hint(ui, "No albums, EPs, or singles match.");
            } else {
                self.release_grid(ui, "Albums", &albums);
                self.release_grid(ui, "EPs", &eps);
                self.release_grid(ui, "Singles", &singles);
            }
        }

        if !detail.similar.is_empty() {
            ui.add_space(8.0);
            widgets::h2(ui, "Similar Artists");
            ui.add_space(8.0);
            let cards = self.artist_cards(ui, &detail.similar, 240);
            if let Some(i) = round_grid(ui, &cards) {
                let id = detail.similar[i].id.clone();
                self.open_artist(&id);
            }
        }
    }

    fn hero_scrim(painter: &egui::Painter, rect: Rect) {
        use egui::epaint::{Mesh, Vertex};
        let [r, g, b, _] = c::BG.to_srgba_unmultiplied();
        let fade = |alpha: u8| {
            Color32::from_rgba_premultiplied(
                (u16::from(r) * u16::from(alpha) / 255) as u8,
                (u16::from(g) * u16::from(alpha) / 255) as u8,
                (u16::from(b) * u16::from(alpha) / 255) as u8,
                alpha,
            )
        };
        let y1 = rect.top() + rect.height() * 0.34;
        let y2 = rect.top() + rect.height() * 0.62;
        let y3 = rect.bottom();
        let uv = egui::epaint::WHITE_UV;
        let mut mesh = Mesh::default();
        for (p, color) in [
            (pos2(rect.left(), y1), fade(0)),
            (pos2(rect.right(), y1), fade(0)),
            (pos2(rect.right(), y2), fade(200)),
            (pos2(rect.left(), y2), fade(200)),
            (pos2(rect.right(), y3), fade(255)),
            (pos2(rect.left(), y3), fade(255)),
        ] {
            mesh.vertices.push(Vertex { pos: p, uv, color });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        mesh.add_triangle(3, 2, 4);
        mesh.add_triangle(3, 4, 5);
        painter.add(mesh);
    }

    fn hero_circle(
        ui: &mut Ui,
        diameter: f32,
        fill: Color32,
        icon_color: Color32,
        tip: &str,
        draw: fn(&egui::Painter, Rect, Color32),
    ) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(vec2(diameter, diameter), Sense::click());
        let painter = ui.painter();
        painter.circle_filled(rect.center(), diameter * 0.5, fill);
        if resp.hovered() {
            painter.circle_stroke(
                rect.center(),
                diameter * 0.5 + 2.0,
                Stroke::new(1.5, Color32::from_white_alpha(90)),
            );
        }
        let icon = Rect::from_center_size(rect.center(), vec2(diameter * 0.42, diameter * 0.42));
        draw(painter, icon, icon_color);
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip)
    }

    fn artist_hero(&mut self, ui: &mut Ui, detail: &ArtistDetail) {
        let name = detail.artist.name.clone();
        let genres = genre_line(&detail.artist.genres);
        let counts = release_counts(&detail.albums);
        let letter = name
            .trim()
            .chars()
            .find(|ch| ch.is_alphanumeric())
            .unwrap_or('\u{266a}');
        let square = detail
            .artist
            .artwork
            .as_ref()
            .filter(|a| !a.url.is_empty())
            .or_else(|| {
                detail
                    .albums
                    .iter()
                    .find_map(|a| a.artwork.as_ref().filter(|art| !art.url.is_empty()))
            });
        let source_aspect = detail.artist.banner.as_ref().and_then(|a| {
            let aw = a.width? as f32;
            let ah = a.height? as f32;
            (aw > 1.0 && ah > 1.0).then_some(ah / aw)
        });
        // Editorial art keeps its frame. A square portrait becomes a wide
        // center slice, which is the face on most artist photos.
        let aspect = source_aspect
            .filter(|r| (0.32..0.72).contains(r))
            .unwrap_or(0.50);
        let width = ui.available_width().max(1.0);
        let height = (width * aspect).clamp(280.0, 440.0);
        let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let tex = if let Some(banner) = detail.artist.banner.as_ref().filter(|a| !a.url.is_empty())
        {
            let bw = ((width * ui.ctx().pixels_per_point()).clamp(600.0, 1200.0) / 200.0).round()
                as u32
                * 200;
            let bh = ((bw as f32) * aspect).round().clamp(300.0, 800.0) as u32;
            self.covers
                .get_box(ui.ctx(), &self.backend, &banner.url, bw, bh)
        } else {
            square.and_then(|a| {
                let ask = a
                    .width
                    .filter(|w| *w > 0)
                    .map(|w| 600.min(w))
                    .unwrap_or(600)
                    .max(16);
                self.covers.get(ui.ctx(), &self.backend, &a.url, ask)
            })
        };
        let painter = ui.painter().clone();
        if let Some(tex) = &tex {
            widgets::paint_cover(&painter, rect, tex, 0.0);
        } else {
            painter.rect_filled(rect, 0.0, c::PANEL);
            let tile = Rect::from_center_size(
                pos2(rect.center().x, rect.top() + height * 0.34),
                vec2(88.0, 88.0),
            );
            icons::letter_tile(&painter, tile, [44.0; 4], letter);
        }
        Self::hero_scrim(&painter, rect);

        let band_h = 150.0;
        let band = Rect::from_min_max(
            pos2(rect.left() + 24.0, (rect.bottom() - band_h).max(rect.top())),
            pos2(rect.right() - 24.0, rect.bottom() - 10.0),
        );
        let name_px = ((width * 0.052).clamp(30.0, 44.0) / 2.0).round() * 2.0;
        let playable = !detail.top_songs.is_empty();
        let mut overlay = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(band)
                .layout(egui::Layout::top_down(egui::Align::Center)),
        );
        overlay.label(
            RichText::new(&name)
                .font(fonts::strong_font(name_px))
                .color(c::WHITE),
        );
        if !genres.is_empty() {
            overlay.label(
                RichText::new(&genres)
                    .size(14.0)
                    .color(Color32::from_white_alpha(210)),
            );
        }
        if !counts.is_empty() {
            overlay.label(
                RichText::new(&counts)
                    .size(13.0)
                    .color(Color32::from_white_alpha(170)),
            );
        }
        if playable {
            overlay.add_space(6.0);
            overlay.horizontal(|ui| {
                if Self::hero_circle(ui, 56.0, c::WHITE, c::BG, "Play", icons::play).clicked() {
                    let ctx = ui.ctx().clone();
                    self.play_tracks(&ctx, &detail.top_songs, false);
                }
                ui.add_space(16.0);
                if Self::hero_circle(
                    ui,
                    40.0,
                    Color32::from_white_alpha(36),
                    c::WHITE,
                    "Shuffle",
                    icons::shuffle,
                )
                .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.play_tracks(&ctx, &detail.top_songs, true);
                }
            });
        }
    }

    fn artist_editorial(&mut self, ui: &mut Ui, text: &str) {
        let open = self.catalog.artist_bio_open;
        let width = ui.available_width().min(720.0);
        ui.scope(|ui| {
            ui.set_max_width(width);
            ui.label(
                RichText::new(editorial_preview(text, open))
                    .size(14.0)
                    .color(c::DIM),
            );
            if text.chars().count() > 280 && ui.button(if open { "Less" } else { "More" }).clicked()
            {
                self.catalog.artist_bio_open = !open;
            }
        });
    }

    fn play_tracks(&mut self, ctx: &egui::Context, tracks: &[Track], shuffle: bool) {
        let mut entries = self.track_entries(tracks);
        if shuffle && !self.settings.shuffle && entries.len() > 1 {
            fastrand::shuffle(&mut entries);
        }
        self.play_queue(ctx, entries, 0);
    }

    /// White play circle and the smaller shuffle circle. `true` when one
    /// of them started a queue.
    fn draw_play_shuffle(&mut self, ui: &mut Ui, tracks: &[Track]) -> bool {
        let mut played = false;
        if Self::hero_circle(ui, 52.0, c::WHITE, c::BG, "Play", icons::play).clicked() {
            let ctx = ui.ctx().clone();
            self.play_tracks(&ctx, tracks, false);
            played = true;
        }
        if Self::hero_circle(ui, 40.0, c::PANEL2, c::WHITE, "Shuffle", icons::shuffle).clicked() {
            let ctx = ui.ctx().clone();
            self.play_tracks(&ctx, tracks, true);
            played = true;
        }
        played
    }

    fn latest_release(&mut self, ui: &mut Ui, album: &Album) -> bool {
        let width = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, 84.0), Sense::click());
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
        let art =
            Rect::from_center_size(pos2(rect.left() + 42.0, rect.center().y), vec2(60.0, 60.0));
        let cover = album
            .artwork
            .as_ref()
            .filter(|a| !a.url.is_empty())
            .and_then(|a| {
                let ask = a
                    .width
                    .filter(|w| *w > 0)
                    .map(|w| 180.min(w))
                    .unwrap_or(180)
                    .max(16);
                self.covers.get(ui.ctx(), &self.backend, &a.url, ask)
            });
        if let Some(tex) = &cover {
            widgets::paint_cover(painter, art, tex, 8.0);
        } else {
            let letter = album
                .title
                .trim()
                .chars()
                .find(|ch| ch.is_alphanumeric())
                .unwrap_or('\u{266a}');
            icons::letter_tile(painter, art, [8.0; 4], letter);
        }
        let year = release_year(album).unwrap_or("");
        let year_w = if year.is_empty() { 0.0 } else { 56.0 };
        let text_x = art.right() + 12.0;
        let text_w = (rect.right() - 16.0 - year_w - text_x).max(20.0);
        widgets::paint_truncated(
            painter,
            &album.title,
            fonts::strong_font(16.0),
            pos2(text_x, rect.center().y - 18.0),
            text_w,
            c::TEXT,
        );
        widgets::paint_truncated(
            painter,
            &release_detail(album),
            fonts::body_font(13.0),
            pos2(text_x, rect.center().y + 4.0),
            text_w,
            c::DIM,
        );
        if !year.is_empty() {
            painter.text(
                pos2(rect.right() - 16.0, rect.center().y),
                Align2::RIGHT_CENTER,
                year,
                fonts::strong_font(15.0),
                c::DIM,
            );
        }
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("Open {}", album.title))
            .clicked()
    }

    fn release_grid(&mut self, ui: &mut Ui, heading: &str, albums: &[Album]) {
        if albums.is_empty() {
            return;
        }
        ui.horizontal(|ui| {
            widgets::h3(ui, heading);
            ui.label(
                RichText::new(albums.len().to_string())
                    .size(12.0)
                    .color(c::DIM),
            );
        });
        ui.add_space(6.0);
        if let Some(i) = card_grid_culled(ui, albums.len(), |ui, i| {
            let album = &albums[i];
            let mut card = Card::new(&album.title, &release_meta(album));
            card.cover = album
                .artwork
                .as_ref()
                .filter(|a| !a.url.is_empty())
                .and_then(|art| self.covers.get(ui.ctx(), &self.backend, &art.url, 300));
            card
        }) {
            let album_id = albums[i].id.clone();
            self.open_album(&album_id);
        }
        ui.add_space(14.0);
    }

    // -- playlist detail -------------------------------------------------------------

    fn render_playlist(&mut self, ui: &mut Ui) {
        if back_button(ui) {
            self.back();
            return;
        }
        ui.add_space(6.0);
        let id = self.catalog.playlist_id.clone();
        if id.is_empty() {
            widgets::hint(ui, "No playlist selected.");
            return;
        }
        if id.starts_with("p.") {
            let restart = std::mem::take(&mut self.catalog.playlist_refresh);
            self.sync_playlist_detail(ui.ctx(), &id, PLAYLIST_POLL, restart);
        } else if self.catalog.playlist.value.is_none()
            && !self.catalog.playlist.busy()
            && self.catalog.playlist.error.is_none()
        {
            self.catalog.playlist.poll();
            let state = self.backend.state.clone();
            let ctx = ui.ctx().clone();
            let fetch_id = id.clone();
            let rx = self.backend.call(&ctx, async move {
                shell::commands::get_playlist(&state, fetch_id).await
            });
            self.catalog.playlist.start(rx);
        } else {
            self.catalog.playlist.poll();
        }
        let err = self.catalog.playlist.error.clone();
        if !slot_ready(
            ui,
            "playlist",
            self.catalog.playlist.loading,
            widgets::PageSkeleton::Playlist,
            err.as_deref(),
            || self.catalog.playlist.clear(),
        ) {
            return;
        }
        let value = self.catalog.playlist.value.take();
        if let Some(detail) = &value {
            self.render_playlist_inner(ui, detail);
        }
        self.catalog.playlist.value = value;
    }

    fn render_playlist_inner(&mut self, ui: &mut Ui, detail: &PlaylistDetail) {
        let playlist = &detail.playlist;
        let cover = playlist.artwork.as_ref().and_then(|a| {
            let ask = a
                .width
                .filter(|w| *w > 0)
                .map(|w| 600.min(w))
                .unwrap_or(600)
                .max(16);
            self.covers.get(ui.ctx(), &self.backend, &a.url, ask)
        });
        let letter = playlist
            .name
            .trim()
            .chars()
            .find(|ch| ch.is_alphanumeric())
            .unwrap_or('\u{266a}');
        let is_library = playlist.id.starts_with("p.");
        let editable = is_library && playlist.can_edit != Some(false);
        let show_unshare = is_library && playlist.is_public != Some(false);
        let show_dup = !detail.tracks.is_empty() && (editable || !is_library);
        let dup_label = if is_library {
            "Duplicate…"
        } else {
            "Save as playlist…"
        };
        let unshare_label = if playlist.is_public == Some(true) {
            "Unshare ✓ public"
        } else {
            "Unshare…"
        };
        let acts = PlaylistActs {
            editable,
            show_unshare,
            show_dup,
            unshare_label,
            dup_label,
        };
        detail_head(ui, cover.as_ref(), letter, |ui| {
            widgets::h3(ui, "Playlist");
            ui.add_space(4.0);
            ui.label(
                RichText::new(&playlist.name)
                    .font(fonts::strong_font(32.0))
                    .color(c::TEXT),
            );
            let meta = playlist_meta(playlist, &detail.tracks);
            if !meta.is_empty() {
                ui.add_space(2.0);
                ui.label(RichText::new(meta).size(13.0).color(c::DIM));
            }
            if let Some(desc) = playlist
                .description
                .as_ref()
                .map(|d| d.trim())
                .filter(|d| !d.is_empty())
            {
                ui.add_space(6.0);
                ui.label(RichText::new(desc).size(13.0).color(c::DIM));
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                if self.draw_play_shuffle(ui, &detail.tracks)
                    && !self.track_entries(&detail.tracks).is_empty()
                {
                    self.note_recent_playlist(&playlist.id, &playlist.name);
                }
                more_menu(ui, "Playlist actions", |ui| {
                    self.playlist_menu(ui, detail, &acts);
                });
            });
            if detail.offline {
                ui.add_space(16.0);
                let available = detail.tracks.iter().filter(|t| !t.unavailable).count();
                widgets::hint(
                    ui,
                    &format!(
                        "Saved copy — {available} of {} tracks available offline.",
                        detail.tracks.len()
                    ),
                );
            }
            ui.add_space(28.0);
            if self.catalog.playlist_query_for != playlist.id {
                self.catalog.playlist_query_for = playlist.id.clone();
                self.catalog.playlist_track_query.clear();
            }
            title_filter_box(
                ui,
                &mut self.catalog.playlist_track_query,
                "Filter by title",
            );
        });
        ui.add_space(22.0);
        // Row-level "Remove from playlist" only for mutable library lists
        // (the old per-row `opts.onRemove`).
        let editable = playlist.id.starts_with("p.") && playlist.can_edit != Some(false);
        let query = self.catalog.playlist_track_query.clone();
        self.track_list(
            ui,
            &detail.tracks,
            if editable {
                Some(playlist.id.as_str())
            } else {
                None
            },
            RowQueue::List,
            &query,
            1,
        );
    }

    /// Playlist actions after Play, shown in the ⋯ menu.
    fn playlist_menu(&mut self, ui: &mut Ui, detail: &PlaylistDetail, acts: &PlaylistActs<'_>) {
        let playlist = &detail.playlist;
        let PlaylistActs {
            editable,
            show_unshare,
            show_dup,
            unshare_label,
            dup_label,
        } = *acts;
        if ui
            .add_enabled(!detail.tracks.is_empty(), egui::Button::new("Add to queue"))
            .clicked()
        {
            let entries = self.track_entries(&detail.tracks);
            let ctx = ui.ctx().clone();
            self.queue_append(&ctx, entries);
            self.set_status("Added to queue.");
            ui.close();
        }
        if editable {
            let extras = duplicate_track_removals(&detail.tracks).removed;
            let label = if extras == 0 {
                "Remove duplicates".to_string()
            } else {
                format!("Remove duplicates ({extras})")
            };
            if ui
                .add_enabled(extras > 0, egui::Button::new(label))
                .clicked()
            {
                let state = self.backend.state.clone();
                let pid = playlist.id.clone();
                let tracks = detail.tracks.clone();
                let ctx = ui.ctx().clone();
                self.backend
                    .fire_playlist_edit(&ctx, "remove duplicates", async move {
                        shell::commands::remove_duplicate_tracks(&state, pid, tracks).await
                    });
                ui.close();
            }
        }
        if ui
            .add_enabled(!detail.tracks.is_empty(), egui::Button::new("Download"))
            .clicked()
        {
            // The snapshot carries the playlist id, name, artwork and track
            // order; per-track downloads alone cannot rebuild it offline.
            let ctx = ui.ctx();
            let state = self.backend.state.clone();
            let snapshot = detail.clone();
            self.backend.fire_msg(ctx, "download playlist", async move {
                shell::commands::download_playlist(state, snapshot).await
            });
            ui.close();
        }
        if editable && ui.button("Rename…").clicked() {
            self.catalog.dialog = Some(Dialog::RenamePlaylist {
                id: playlist.id.clone(),
                name: playlist.name.clone(),
            });
            ui.close();
        }
        if ui.button("Share…").clicked() {
            let ctx = ui.ctx().clone();
            let p = playlist.clone();
            self.share_playlist_now(&ctx, &p);
            ui.close();
        }
        if show_unshare && ui.button(unshare_label).clicked() {
            let ctx = ui.ctx().clone();
            let p = playlist.clone();
            self.unshare_playlist_now(&ctx, &p);
            ui.close();
        }
        if show_dup && ui.button(dup_label).clicked() {
            self.catalog.dialog = Some(Dialog::DuplicatePlaylist {
                ids: detail.tracks.iter().map(|t| t.id.clone()).collect(),
                source: playlist.name.clone(),
                name: format!("{} (copy)", playlist.name),
            });
            ui.close();
        }
        if editable
            && ui
                .button(egui::RichText::new("Delete…").color(c::ACCENT2))
                .clicked()
        {
            self.catalog.dialog = Some(Dialog::DeletePlaylist {
                id: playlist.id.clone(),
                name: playlist.name.clone(),
            });
            ui.close();
        }
    }

    // -- dialogs -------------------------------------------------------------------

    /// Create / rename / delete / duplicate playlist modals (egui has no
    /// native prompts). Rendered at the end of every view.
    fn render_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.catalog.dialog.clone() else {
            return;
        };
        let mut open = true;
        let mut confirmed = false;
        let mut cancelled = false;

        match dialog {
            Dialog::NewPlaylist { mut name, add_song } => {
                egui::Window::new("New playlist")
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.label("Name");
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut name)
                                .hint_text("My playlist")
                                .desired_width(280.0),
                        );
                        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            confirmed = true;
                        }
                        if add_song.is_some() {
                            ui.label(
                                egui::RichText::new("The track is added after creating.")
                                    .size(12.0)
                                    .color(c::DIM),
                            );
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Create").clicked() {
                                confirmed = true;
                            }
                            if ui.button("Cancel").clicked() {
                                cancelled = true;
                            }
                        });
                    });
                if confirmed && !name.trim().is_empty() {
                    let state = self.backend.state.clone();
                    let state2 = self.backend.state.clone();
                    let draft = name.trim().to_owned();
                    let msg_name = draft.clone();
                    let add_song = add_song.clone();
                    self.backend
                        .fire_playlist_edit(ctx, "create playlist", async move {
                            let new_id = shell::commands::create_playlist(&state, draft).await?;
                            match add_song {
                                // Track-menu "+ New playlist…": create, then append.
                                Some(song) => {
                                    shell::commands::add_to_playlist(&state2, new_id, vec![song])
                                        .await
                                }
                                None => Ok(format!("Playlist “{msg_name}” created.")),
                            }
                        });
                }
                self.catalog.dialog = Some(Dialog::NewPlaylist { name, add_song });
            }
            Dialog::RenamePlaylist { id, mut name } => {
                egui::Window::new("Rename playlist")
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.label("Name");
                        let r = ui.add(egui::TextEdit::singleline(&mut name).desired_width(280.0));
                        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            confirmed = true;
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Save").clicked() {
                                confirmed = true;
                            }
                            if ui.button("Cancel").clicked() {
                                cancelled = true;
                            }
                        });
                    });
                if confirmed && !name.trim().is_empty() {
                    let state = self.backend.state.clone();
                    let new_name = name.trim().to_owned();
                    let id = id.clone();
                    self.backend
                        .fire_playlist_edit(ctx, "rename playlist", async move {
                            shell::commands::rename_playlist(&state, id, new_name).await
                        });
                }
                self.catalog.dialog = Some(Dialog::RenamePlaylist { id, name });
            }
            Dialog::DeletePlaylist { id, name } => {
                egui::Window::new("Delete playlist")
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.label(format!("Delete “{name}”? This cannot be undone."));
                        ui.horizontal(|ui| {
                            if ui
                                .button(egui::RichText::new("Delete").color(c::ACCENT2))
                                .clicked()
                            {
                                confirmed = true;
                            }
                            if ui.button("Cancel").clicked() {
                                cancelled = true;
                            }
                        });
                    });
                if confirmed {
                    let state = self.backend.state.clone();
                    let vid = id.clone();
                    self.backend
                        .fire_playlist_edit(ctx, "delete playlist", async move {
                            shell::commands::delete_playlist(&state, vid).await
                        });
                    if self.view == View::Playlist(id) {
                        self.back();
                    }
                }
            }
            Dialog::DuplicatePlaylist {
                ids,
                source,
                mut name,
            } => {
                let n = ids.len();
                egui::Window::new("Duplicate playlist")
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.label(format!("Duplicate “{source}” as:"));
                        let r = ui.add(egui::TextEdit::singleline(&mut name).desired_width(280.0));
                        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            confirmed = true;
                        }
                        ui.horizontal(|ui| {
                            if ui.button("Duplicate").clicked() {
                                confirmed = true;
                            }
                            if ui.button("Cancel").clicked() {
                                cancelled = true;
                            }
                        });
                    });
                if confirmed && !name.trim().is_empty() {
                    let state = self.backend.state.clone();
                    let state2 = self.backend.state.clone();
                    let new_name = name.trim().to_owned();
                    let ids = ids.clone();
                    self.backend
                        .fire_playlist_edit(ctx, "duplicate playlist", async move {
                            let new_id = shell::commands::create_playlist(&state, new_name).await?;
                            if ids.is_empty() {
                                return Ok("Playlist duplicated (empty).".to_string());
                            }
                            shell::commands::add_to_playlist(&state2, new_id, ids).await?;
                            Ok(format!("Playlist duplicated ({n} tracks)."))
                        });
                }
                self.catalog.dialog = Some(Dialog::DuplicatePlaylist { ids, source, name });
            }
            Dialog::ConfirmUpdate => {
                egui::Window::new("Update Sonora")
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        ui.label("Restarting stops playback.");
                        ui.horizontal(|ui| {
                            if ui.button("Update").clicked() {
                                confirmed = true;
                            }
                            if ui.button("Cancel").clicked() {
                                cancelled = true;
                            }
                        });
                    });
                if confirmed {
                    self.start_update_download(ctx);
                }
            }
            Dialog::ReleaseNotes { body } => {
                egui::Window::new("Release notes")
                    .collapsible(false)
                    .resizable(true)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(360.0)
                            .show(ui, |ui| {
                                ui.set_min_width(360.0);
                                if body.trim().is_empty() {
                                    ui.label(
                                        egui::RichText::new("No release notes were published.")
                                            .color(c::DIM),
                                    );
                                } else {
                                    ui.label(&body);
                                }
                            });
                        if ui.button("Close").clicked() {
                            cancelled = true;
                        }
                    });
            }
            Dialog::Shortcuts => {
                egui::Window::new("Keyboard shortcuts")
                    .collapsible(false)
                    .resizable(false)
                    .open(&mut open)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(480.0)
                            .show(ui, |ui| {
                                egui::Grid::new("keymap")
                                    .num_columns(2)
                                    .spacing([24.0, 6.0])
                                    .show(ui, |ui| {
                                        for action in Action::ALL {
                                            ui.label(
                                                egui::RichText::new(
                                                    self.settings.binding(action).label(),
                                                )
                                                .monospace()
                                                .color(c::TEXT),
                                            );
                                            ui.label(action.label());
                                            ui.end_row();
                                        }
                                    });
                            });
                        if ui.button("Close").clicked() {
                            cancelled = true;
                        }
                    });
            }
        }

        if !open || cancelled || confirmed {
            self.catalog.dialog = None;
            Self::blur_focused(ctx);
        }
    }

    // -- downloads and files -------------------------------------------------------

    pub fn tick_library(&mut self, ctx: &egui::Context) {
        let downloads = if self.settings.downloads_dir.trim().is_empty() {
            shell::downloads::default_downloads_dir()
                .display()
                .to_string()
        } else {
            self.settings.downloads_dir.trim().to_string()
        };
        if !self.library.pushed || downloads != self.library.downloads_applied {
            self.library.downloads_applied = downloads.clone();
            self.backend
                .state
                .downloads
                .set_root(std::path::PathBuf::from(&downloads));
        }
        let files = self.settings.files_dir.trim().to_string();
        if !self.library.pushed || files != self.library.files_applied {
            self.library.files_applied = files.clone();
            self.backend
                .state
                .files
                .set_dir(std::path::PathBuf::from(&files));
        }
        self.library.pushed = true;
        self.library.status = self.backend.state.downloads.status();
        let download_gen = self.backend.state.downloads.generation();
        if download_gen != self.library.download_gen {
            self.library.download_gen = download_gen;
            self.library.downloads = self.backend.state.downloads.list();
            self.library.saved_ids = self.backend.state.downloads.saved_ids();
            self.library.pending_ids = self.backend.state.downloads.inflight_ids();
            self.library.failed = self.backend.state.downloads.failures();
        }
        let file_gen = self.backend.state.files.generation();
        if file_gen != self.library.file_gen {
            self.library.file_gen = file_gen;
            self.library.files = self.backend.state.files.tracks();
        }
        if self.backend.state.files.begin_scan() {
            let state = self.backend.state.clone();
            self.backend.spawn(async move {
                let scan = state.clone();
                let root = scan.downloads.root();
                let _ = tokio::task::spawn_blocking(move || scan.files.scan_now(&root)).await;
                state.files.finish_scan();
            });
        } else if self.backend.state.files.dirty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        if self.library.status.running {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    fn is_saved(&self, id: &str) -> bool {
        self.library.saved_ids.contains(id)
    }

    pub(crate) fn enqueue_download(
        &mut self,
        ctx: &egui::Context,
        ids: Vec<String>,
        label: String,
    ) {
        if ids.is_empty() {
            self.set_status("Nothing to download.");
            return;
        }
        let state = self.backend.state.clone();
        self.backend.fire_msg(ctx, "download", async move {
            shell::commands::enqueue_downloads(state, ids, label).await
        });
    }

    pub(crate) fn remove_download(&mut self, ctx: &egui::Context, id: String) {
        let state = self.backend.state.clone();
        self.backend.fire_msg(ctx, "remove download", async move {
            shell::commands::remove_download(&state, id)
        });
    }

    fn render_downloads(&mut self, ui: &mut Ui) {
        let shelf_before = self.library.downloads_shelf;
        let total = self.library.downloads.len();
        ui.horizontal(|ui| {
            widgets::h2(ui, "Downloads");
            if total > 0 {
                ui.label(RichText::new(song_count(total)).size(13.0).color(c::DIM));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                shelf_picker(ui, &mut self.library.downloads_shelf);
            });
        });
        if self.library.downloads_shelf != shelf_before {
            self.library.downloads_album.clear();
        }
        ui.add_space(6.0);
        let status = self.library.status.clone();
        if status.running {
            ui.label(
                RichText::new(format!(
                    "Downloading {}/{} — {}",
                    status.done + status.failed,
                    status.total,
                    status.label
                ))
                .size(13.0)
                .color(c::DIM),
            );
        } else if status.failed > 0 {
            ui.label(
                RichText::new(format!("Saved {}, {} failed", status.done, status.failed))
                    .size(13.0)
                    .color(c::DIM),
            );
            if let Some(err) = &status.last_error {
                ui.label(RichText::new(err).size(12.0).color(c::DIM));
            }
        }
        let entries = self.library.downloads.clone();
        if entries.is_empty() {
            widgets::hint(
                ui,
                "No downloads yet. Use Download on a song, album, or playlist.",
            );
            return;
        }
        ui.add_space(8.0);
        let mut groups: Vec<(String, Vec<shell::downloads::DownloadEntry>)> = Vec::new();
        for entry in entries {
            let album = if entry.album.is_empty() {
                "Singles".to_string()
            } else {
                entry.album.clone()
            };
            if let Some(group) = groups.iter_mut().find(|g| g.0 == album) {
                group.1.push(entry);
            } else {
                groups.push((album, vec![entry]));
            }
        }
        let open = self.library.downloads_album.clone();
        if !open.is_empty() {
            if let Some((_, tracks)) = groups.iter().find(|(name, _)| name == &open) {
                self.download_album_page(ui, &open, tracks);
                return;
            }
            self.library.downloads_album.clear();
        }
        match self.library.downloads_shelf {
            Shelf::Albums => {
                if let Some(name) = self.download_grid(ui, &groups) {
                    self.library.downloads_album = name;
                }
            }
            Shelf::Songs => {
                let tracks: Vec<_> = groups.into_iter().flat_map(|(_, tracks)| tracks).collect();
                self.paint_download_tracks(ui, &tracks);
            }
        }
    }

    fn download_grid(
        &mut self,
        ui: &mut Ui,
        groups: &[(String, Vec<shell::downloads::DownloadEntry>)],
    ) -> Option<String> {
        let root = self.backend.state.downloads.root();
        card_grid_culled(ui, groups.len(), |ui, i| {
            let (album, tracks) = &groups[i];
            let artist = tracks
                .iter()
                .find_map(|t| (!t.artist.trim().is_empty()).then_some(t.artist.as_str()))
                .unwrap_or("");
            let sub = if artist.is_empty() {
                song_count(tracks.len())
            } else {
                format!("{artist} · {}", song_count(tracks.len()))
            };
            let mut card = widgets::Card::new(album, &sub);
            card.cover = tracks
                .iter()
                .find_map(|track| {
                    shell::downloads::existing_cover(&root, track.album_id.as_deref(), &track.id)
                        .map(|path| path.display().to_string())
                })
                .and_then(|path| self.covers.get(ui.ctx(), &self.backend, &path, 300));
            card
        })
        .map(|i| groups[i].0.clone())
    }

    fn download_album_page(
        &mut self,
        ui: &mut Ui,
        album: &str,
        tracks: &[shell::downloads::DownloadEntry],
    ) {
        if back_button(ui) {
            self.library.downloads_album.clear();
            return;
        }
        let artist = tracks
            .iter()
            .find_map(|t| (!t.artist.trim().is_empty()).then(|| t.artist.clone()))
            .unwrap_or_default();
        let album_id = tracks.iter().find_map(|t| {
            t.album_id
                .as_deref()
                .filter(|id| !id.is_empty() && t.album == album)
                .map(str::to_owned)
        });
        let named = tracks.iter().any(|t| t.album == album);
        let root = self.backend.state.downloads.root();
        let cover = tracks.iter().find_map(|track| {
            shell::downloads::existing_cover(&root, track.album_id.as_deref(), &track.id)
                .map(|path| path.display().to_string())
        });
        let cover = cover.and_then(|path| self.covers.get(ui.ctx(), &self.backend, &path, 300));
        let head = shelf_album_head(ui, cover.as_ref(), album, named, &artist, tracks.len());
        if head.open_album {
            let ctx = ui.ctx().clone();
            if let Some(id) = &album_id {
                self.open_album(id);
            } else {
                self.open_album_by_name(&ctx, &artist, album);
            }
        }
        if head.open_artist {
            let ctx = ui.ctx().clone();
            self.open_artist_by_name(&ctx, &artist);
        }
        if head.play {
            let entries = download_mirrors(&self.backend.state.downloads.root(), tracks);
            let ctx = ui.ctx().clone();
            self.play_queue(&ctx, entries, 0);
        }
        ui.add_space(8.0);
        self.paint_download_tracks(ui, tracks);
    }

    fn paint_download_tracks(&mut self, ui: &mut Ui, tracks: &[shell::downloads::DownloadEntry]) {
        let current = self.now_playing_id();
        let root = self.backend.state.downloads.root();
        let visible = ui.clip_rect().expand(ROW_CULL_MARGIN);
        let mut play_at: Option<usize> = None;
        let mut remove_id: Option<String> = None;
        for (i, track) in tracks.iter().enumerate() {
            let row_rect = Rect::from_min_size(
                ui.cursor().min,
                vec2(ui.available_width().max(1.0), TRACK_ROW_H),
            );
            if !visible.intersects(row_rect) {
                ui.allocate_exact_size(
                    vec2(ui.available_width().max(1.0), TRACK_ROW_H),
                    Sense::hover(),
                );
                continue;
            }
            let art = shell::downloads::existing_cover(&root, track.album_id.as_deref(), &track.id)
                .map(|p| p.display().to_string());
            let cover = art
                .as_deref()
                .and_then(|path| self.covers.get(ui.ctx(), &self.backend, path, 60));
            let row = TrackRow {
                num: Some(i as u32 + 1),
                letter: track.title.trim().chars().next(),
                cover,
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                duration: (track.duration_ms > 0).then(|| widgets::fmt_time(track.duration_ms)),
                current: current.as_deref() == Some(track.id.as_str()),
                saved: true,
                ..Default::default()
            };
            let hit = widgets::track_row(ui, &row);
            if hit.artist_clicked && !track.artist.trim().is_empty() {
                let ctx = ui.ctx().clone();
                self.open_artist_by_name(&ctx, &track.artist);
            } else if hit.album_clicked && !track.album.trim().is_empty() {
                let ctx = ui.ctx().clone();
                if let Some(id) = track.album_id.as_deref().filter(|id| !id.is_empty()) {
                    self.open_album(id);
                } else {
                    self.open_album_by_name(&ctx, &track.artist, &track.album);
                }
            } else if hit.response.clicked() {
                play_at = Some(i);
            }
            hit.response.context_menu(|ui| {
                if ui.button("Play").clicked() {
                    play_at = Some(i);
                    ui.close();
                }
                if ui.button("Remove download").clicked() {
                    remove_id = Some(track.id.clone());
                    ui.close();
                }
            });
        }
        if let Some(i) = play_at {
            let mirrors = download_mirrors(&root, tracks);
            let ctx = ui.ctx().clone();
            self.play_queue(&ctx, mirrors, i);
        }
        if let Some(id) = remove_id {
            let ctx = ui.ctx().clone();
            self.remove_download(&ctx, id);
        }
    }

    fn render_files(&mut self, ui: &mut Ui) {
        let shelf_before = self.library.files_shelf;
        let query_now = self.library.files_filter.trim().to_lowercase();
        let total = self
            .library
            .files
            .iter()
            .filter(|t| file_matches(t, &query_now))
            .count();
        ui.horizontal(|ui| {
            widgets::h2(ui, "Files");
            if total > 0 {
                ui.label(RichText::new(song_count(total)).size(13.0).color(c::DIM));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Rescan").clicked() {
                    self.backend.state.files.request_rescan();
                }
                shelf_picker(ui, &mut self.library.files_shelf);
            });
        });
        if self.library.files_shelf != shelf_before {
            self.library.files_open = FilesOpen::None;
        }
        ui.add_space(6.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.library.files_filter)
                .hint_text("Filter by title, artist, or album")
                .desired_width(ui.available_width().min(420.0)),
        );
        ui.add_space(8.0);
        if self.settings.files_dir.trim().is_empty() {
            widgets::hint(
                ui,
                "Choose a folder in Settings. Drop audio into it (for example ~/Music/files) and Sonora will list it here.",
            );
            return;
        }
        let query = self.library.files_filter.trim().to_lowercase();
        let tracks: Vec<shell::files_lib::LocalTrack> = self
            .library
            .files
            .iter()
            .filter(|t| file_matches(t, &query))
            .cloned()
            .collect();
        if tracks.is_empty() {
            widgets::hint(ui, "No audio files in that folder yet.");
            return;
        }
        if self.library.files_shelf == Shelf::Songs && self.library.files_open == FilesOpen::None {
            self.paint_file_tracks(ui, &tracks);
            return;
        }
        let groups = file_groups(&tracks);
        if self.library.files_open != FilesOpen::None {
            if let Some(group) = groups
                .iter()
                .find(|group| group.open == self.library.files_open)
            {
                self.file_album_page(ui, group);
                return;
            }
            self.library.files_open = FilesOpen::None;
        }
        match self.library.files_shelf {
            Shelf::Albums => {
                if let Some(open) = self.file_grid(ui, &groups) {
                    self.library.files_open = open;
                }
            }
            Shelf::Songs => self.paint_file_tracks(ui, &tracks),
        }
    }

    fn file_grid(&mut self, ui: &mut Ui, groups: &[FileGroup]) -> Option<FilesOpen> {
        card_grid_culled(ui, groups.len(), |ui, i| {
            let group = &groups[i];
            let face = file_face(group);
            let mut card = widgets::Card::new(&face.card_title, &face.card_sub);
            card.cover = group
                .tracks
                .iter()
                .find(|track| track.has_art)
                .and_then(|track| {
                    let path = self.file_cover(ui.ctx(), track)?;
                    self.covers.get(ui.ctx(), &self.backend, &path, 300)
                });
            card
        })
        .map(|i| groups[i].open.clone())
    }

    fn file_album_page(&mut self, ui: &mut Ui, group: &FileGroup) {
        if back_button(ui) {
            self.library.files_open = FilesOpen::None;
            return;
        }
        let face = file_face(group);
        let cover = group
            .tracks
            .iter()
            .find(|track| track.has_art)
            .and_then(|track| {
                let path = self.file_cover(ui.ctx(), track)?;
                self.covers.get(ui.ctx(), &self.backend, &path, 300)
            });
        let head = shelf_album_head(
            ui,
            cover.as_ref(),
            &face.heading,
            face.catalog,
            &face.heading_artist,
            group.tracks.len(),
        );
        if head.open_album {
            let ctx = ui.ctx().clone();
            self.open_album_by_name(&ctx, &face.heading_artist, &face.heading);
        }
        if head.open_artist {
            let ctx = ui.ctx().clone();
            self.open_artist_by_name(&ctx, &face.heading_artist);
        }
        if head.play {
            let mirrors = file_mirrors(&group.tracks);
            let ctx = ui.ctx().clone();
            self.play_queue(&ctx, mirrors, 0);
        }
        ui.add_space(8.0);
        self.paint_file_tracks(ui, &group.tracks);
    }

    fn paint_file_tracks(&mut self, ui: &mut Ui, tracks: &[shell::files_lib::LocalTrack]) {
        let current = self.now_playing_id();
        let visible = ui.clip_rect().expand(ROW_CULL_MARGIN);
        let mut act: Option<FileAct> = None;
        for (i, track) in tracks.iter().enumerate() {
            let row_rect = Rect::from_min_size(
                ui.cursor().min,
                vec2(ui.available_width().max(1.0), TRACK_ROW_H),
            );
            if !visible.intersects(row_rect) {
                ui.allocate_exact_size(
                    vec2(ui.available_width().max(1.0), TRACK_ROW_H),
                    Sense::hover(),
                );
                continue;
            }
            let art = self.file_cover(ui.ctx(), track);
            let cover = art
                .as_deref()
                .and_then(|path| self.covers.get(ui.ctx(), &self.backend, path, 60));
            let row = TrackRow {
                num: track.track_number.or(Some(i as u32 + 1)),
                letter: track.title.trim().chars().next(),
                cover,
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: track.album.clone(),
                duration: (track.duration_ms > 0).then(|| widgets::fmt_time(track.duration_ms)),
                current: current.as_deref() == Some(track.id.as_str()),
                ..Default::default()
            };
            let hit = widgets::track_row(ui, &row);
            if hit.artist_clicked && !track.artist.trim().is_empty() {
                let ctx = ui.ctx().clone();
                self.open_artist_by_name(&ctx, &track.artist);
            } else if hit.album_clicked && !track.album.trim().is_empty() {
                let ctx = ui.ctx().clone();
                self.open_album_by_name(&ctx, &track.artist, &track.album);
            } else if hit.response.clicked() {
                act = Some(FileAct::Play(i));
            }
            let path = track.path.clone();
            hit.response.context_menu(|ui| {
                if ui.button("Play").clicked() {
                    act = Some(FileAct::Play(i));
                    ui.close();
                }
                if ui.button("Play next").clicked() {
                    act = Some(FileAct::Next(i));
                    ui.close();
                }
                if ui.button("Add to queue").clicked() {
                    act = Some(FileAct::Append(i));
                    ui.close();
                }
                if ui.button("Show in folder").clicked() {
                    act = Some(FileAct::Reveal(path.clone()));
                    ui.close();
                }
            });
        }
        if let Some(act) = act {
            let mirrors = file_mirrors(tracks);
            let ctx = ui.ctx().clone();
            match act {
                FileAct::Play(i) => self.play_queue(&ctx, mirrors, i),
                FileAct::Next(i) => {
                    if let Some(entry) = mirrors.into_iter().nth(i) {
                        self.queue_play_next(&ctx, vec![entry]);
                        self.set_status("Playing next.");
                    }
                }
                FileAct::Append(i) => {
                    if let Some(entry) = mirrors.into_iter().nth(i) {
                        self.queue_append(&ctx, vec![entry]);
                        self.set_status("Added to queue.");
                    }
                }
                FileAct::Reveal(path) => {
                    let folder = path
                        .parent()
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or(path);
                    let _ = shell::open_url(folder.display().to_string());
                }
            }
        }
    }

    fn file_cover(
        &mut self,
        ctx: &egui::Context,
        track: &shell::files_lib::LocalTrack,
    ) -> Option<String> {
        if !track.has_art {
            return None;
        }
        let path = shell::files_lib::art_path(&track.id);
        if path.is_file() {
            return Some(path.display().to_string());
        }
        if self.library.art_started.insert(track.id.clone()) {
            let id = track.id.clone();
            let state = self.backend.state.clone();
            let ctx = ctx.clone();
            self.backend.spawn(async move {
                if let Some(track) = state.files.get(&id) {
                    let _ = tokio::task::spawn_blocking(move || {
                        shell::files_lib::ensure_art(&track);
                    })
                    .await;
                }
                ctx.request_repaint();
            });
        }
        None
    }

    // -- settings -------------------------------------------------------------------

    pub fn render_settings(&mut self, ui: &mut Ui) {
        widgets::h2(ui, "Settings");
        ui.add_space(12.0);
        let previous = settings_section(ui);
        let mut section = previous;
        let height = (ui.clip_rect().bottom() - ui.cursor().top()).clamp(360.0, 900.0);
        let full = ui.available_width();
        ui.allocate_ui_with_layout(
            vec2(full, height),
            egui::Layout::left_to_right(egui::Align::Min),
            |ui| {
                let nav_w = 188.0;
                egui::Frame::NONE
                    .fill(c::PANEL)
                    .corner_radius(CornerRadius::from(12.0))
                    .inner_margin(Margin::symmetric(8, 8))
                    .show(ui, |ui| {
                        // The split is left-to-right, and a frame inherits that,
                        // which would lay the section list out in one overlapping row.
                        ui.vertical(|ui| {
                            ui.set_width(nav_w - 16.0);
                            ui.set_min_height((height - 16.0).max(0.0));
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for candidate in SettingsSection::ALL {
                                if settings_section_button(
                                    ui,
                                    candidate.label(),
                                    section == candidate,
                                )
                                .clicked()
                                {
                                    section = candidate;
                                }
                            }
                        });
                    });
                ui.add_space(14.0);
                let detail_w = (full - nav_w - 14.0).max(240.0);
                egui::ScrollArea::vertical()
                    .id_salt("settings-detail")
                    .max_width(detail_w)
                    .max_height(height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .fill(c::PANEL)
                            .stroke(Stroke::new(1.0, c::LINE))
                            .corner_radius(CornerRadius::from(12.0))
                            .inner_margin(Margin::symmetric(20, 16))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_min_width((detail_w - 42.0).max(200.0));
                                    ui.set_min_height((height - 34.0).max(0.0));
                                    match section {
                                        SettingsSection::Account => self.settings_account(ui),
                                        SettingsSection::Library => self.settings_library(ui),
                                        SettingsSection::Screen => self.settings_screen(ui),
                                        SettingsSection::Motion => self.settings_motion(ui),
                                        SettingsSection::General => self.settings_general(ui),
                                        SettingsSection::Keyboard => self.settings_keys(ui),
                                        SettingsSection::Connect => self.settings_connect(ui),
                                    }
                                });
                            });
                    });
                if section != previous {
                    self.key_capture = None;
                    self.key_notice = None;
                }
                set_settings_section(ui, section);
            },
        );
    }

    fn settings_account(&mut self, ui: &mut Ui) {
        settings_title(ui, "Sign-in");
        let signed_in = self.auth.signed_in;
        let token_status = self.auth.token_status.clone();
        let signin_busy = self.auth.signin.busy();
        let expired = self.auth.expired;
        let (state_text, state_color) = if signin_busy {
            (
                "Waiting for the browser to finish sign-in.".to_string(),
                c::DIM,
            )
        } else if expired {
            (
                "Session expired. Sign in again to keep playing.".to_string(),
                c::ACCENT2,
            )
        } else {
            match (signed_in, token_status.as_deref()) {
                (Some(true), Some(tok)) => (format!("Signed in · {tok}"), c::DIM),
                (Some(true), None) => ("Signed in.".to_string(), c::DIM),
                (Some(false), _) => ("Not signed in.".to_string(), c::DIM),
                (None, _) => ("Checking sign-in…".to_string(), c::DIM),
            }
        };
        ui.label(RichText::new(state_text).size(15.0).color(state_color));
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if ui
                .add_enabled(!signin_busy, accent_button("Sign in with Apple Music"))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Opens the browser for a one-shot localhost approval")
                .clicked()
            {
                let ctx = ui.ctx().clone();
                self.auth_start_signin(&ctx);
            }
            if ui
                .add_enabled(signin_busy, quiet_button("Cancel"))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Abort a pending browser sign-in")
                .clicked()
            {
                let ctx = ui.ctx().clone();
                self.auth_cancel_signin(&ctx);
            }
            // An expired session still holds a rejected token on disk.
            if ui
                .add_enabled(signed_in == Some(true) || expired, quiet_button("Log out"))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Stops playback and clears the saved login and cached tokens")
                .clicked()
            {
                let ctx = ui.ctx().clone();
                self.auth_logout(&ctx);
            }
        });
        ui.add_space(8.0);
        dim_note(
            ui,
            "Sign-in opens a browser window on this computer. Logging out stops playback and clears the saved login.",
        );
        ui.add_space(16.0);
        settings_toggle(
            ui,
            &mut self.settings.advanced_auth,
            "Show advanced login",
            "Paste a Music User Token, or finish an authorize link by hand.",
        );
        if !self.settings.advanced_auth {
            return;
        }
        ui.add_space(4.0);
        if press(ui, quiet_button("Get authorize URL")).clicked() {
            let ctx = ui.ctx().clone();
            self.auth_get_url(&ctx);
        }
        ui.add_space(8.0);
        let mut_lbl = ui.label(RichText::new("Music User Token").size(13.0).color(c::TEXT));
        ui.add(
            egui::TextEdit::singleline(&mut self.mut_input)
                .hint_text("Paste Music-User-Token")
                .desired_width(ui.available_width()),
        )
        .labelled_by(mut_lbl.id);
        ui.add_space(6.0);
        if press(ui, quiet_button("Save token")).clicked() {
            let ctx = ui.ctx().clone();
            self.auth_submit_token(&ctx);
        }
        ui.add_space(10.0);
        let url_lbl = ui.label(RichText::new("Redirect URL").size(13.0).color(c::TEXT));
        ui.add(
            egui::TextEdit::singleline(&mut self.auth_url_input)
                .hint_text("Paste the authorize redirect URL")
                .desired_width(ui.available_width()),
        )
        .labelled_by(url_lbl.id);
        ui.add_space(6.0);
        if press(ui, quiet_button("Save from URL")).clicked() {
            let ctx = ui.ctx().clone();
            self.auth_submit_url(&ctx);
        }
    }

    fn settings_library(&mut self, ui: &mut Ui) {
        settings_title(ui, "Folders and charts");
        let downloads_shown = if self.settings.downloads_dir.trim().is_empty() {
            shell::downloads::default_downloads_dir()
                .display()
                .to_string()
        } else {
            self.settings.downloads_dir.clone()
        };
        let files_set = !self.settings.files_dir.trim().is_empty();
        let files_shown = if files_set {
            self.settings.files_dir.clone()
        } else {
            "Not set. For example, ~/Music/files".to_string()
        };
        let queue_n = self.player.queue.len();
        let downloads_open = downloads_shown.clone();
        settings_row(ui, |ui| {
            let path = downloads_shown.clone();
            settings_columns(
                ui,
                |ui| {
                    ui.label(RichText::new("Downloads").size(14.0).color(c::TEXT));
                    dim_note(ui, &path);
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.push_id("downloads-folder", |ui| {
                            if press(ui, quiet_button("Choose folder")).clicked() {
                                if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                    self.settings.downloads_dir = path.display().to_string();
                                }
                            }
                            if press(ui, quiet_button("Open folder")).clicked() {
                                let _ = shell::open_url(downloads_open.clone());
                            }
                        });
                    });
                },
            );
        });
        settings_row(ui, |ui| {
            let path = files_shown.clone();
            settings_columns(
                ui,
                |ui| {
                    ui.label(RichText::new("Your files").size(14.0).color(c::TEXT));
                    dim_note(ui, &path);
                },
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.push_id("files-folder", |ui| {
                            if press(ui, quiet_button("Choose folder")).clicked() {
                                if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                    self.settings.files_dir = path.display().to_string();
                                }
                            }
                            if files_set && press(ui, quiet_button("Open folder")).clicked() {
                                let _ = shell::open_url(self.settings.files_dir.clone());
                            }
                        });
                    });
                },
            );
        });
        settings_row(ui, |ui| {
            settings_columns(
                ui,
                |ui| {
                    ui.label(RichText::new("Charts country").size(14.0).color(c::TEXT));
                    dim_note(
                        ui,
                        "Home charts use this country. Search and your library stay on your account.",
                    );
                },
                |ui| {
                    storefront_picker(
                        ui,
                        "settings-home-storefront",
                        &mut self.settings.home_storefront,
                    );
                },
            );
        });
        settings_sub(ui, "Playback");
        let tracks = if queue_n == 1 {
            "1 track".to_string()
        } else {
            format!("{queue_n} tracks")
        };
        settings_row(ui, |ui| {
            let tracks = tracks.clone();
            settings_columns(
                ui,
                |ui| {
                    ui.label(RichText::new("Queue").size(14.0).color(c::TEXT));
                    dim_note(
                        ui,
                        "Loop one, loop queue, infinite, and shuffle are on the player bar.",
                    );
                },
                |ui| {
                    ui.label(RichText::new(tracks).size(14.0).color(c::DIM));
                },
            );
        });
        let tr_desc = self.settings.transition.mode.description();
        settings_choice_row(
            ui,
            "transition-mode",
            &mut self.settings.transition.mode,
            "Track transitions",
            &[
                (shell::TransitionMode::Off, "Off"),
                (shell::TransitionMode::Gapless, "Gapless"),
                (shell::TransitionMode::Crossfade, "Crossfade"),
                (shell::TransitionMode::FadeThrough, "Fade Through"),
                (shell::TransitionMode::FilterSweep, "Filter Sweep"),
                (shell::TransitionMode::SmartMix, "Smart Mix"),
            ],
            tr_desc,
        );
        if self.settings.transition.mode.uses_duration() {
            settings_row(ui, |ui| {
                let mut secs = (self.settings.transition.clamped_duration_ms() as f32) / 1000.0;
                settings_columns(
                    ui,
                    |ui| {
                        ui.label(
                            RichText::new("Transition duration")
                                .size(14.0)
                                .color(c::TEXT),
                        );
                        dim_note(ui, "Length of the overlap or fade between songs (1–20 s).");
                    },
                    |ui| {
                        ui.spacing_mut().slider_width = 160.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut secs, 1.0..=20.0)
                                    .step_by(0.5)
                                    .suffix(" s")
                                    .fixed_decimals(1),
                            )
                            .changed()
                        {
                            self.settings.transition.duration_ms = (secs * 1000.0).round() as u32;
                        }
                    },
                );
            });
        }
        if self.settings.transition.mode != shell::TransitionMode::Off {
            settings_toggle(
                ui,
                &mut self.settings.transition.preserve_album_flow,
                "Preserve album flow",
                "Use gapless instead of overlapping consecutive tracks from the same album.",
            );
        }
        if self.settings.transition.mode == shell::TransitionMode::SmartMix {
            settings_toggle(
                ui,
                &mut self.settings.transition.allow_looping,
                "Allow DJ beat looping",
                "If a song ends with under two bars of beat, loop one clean bar so the mix still lands on a downbeat.",
            );
        }
        settings_toggle(
            ui,
            &mut self.settings.transition.fade_on_skip,
            "Smooth manual skips",
            "Briefly fade out (150 ms) when skipping tracks manually instead of cutting immediately.",
        );
    }

    fn settings_screen(&mut self, ui: &mut Ui) {
        settings_title(ui, "Fullscreen");
        settings_toggle(
            ui,
            &mut self.settings.fs_lyrics,
            "Show lyrics in fullscreen",
            "Lyrics on the fullscreen screen.",
        );
        settings_toggle(
            ui,
            &mut self.settings.lyrics_focus,
            "Focus the current line",
            "Shows that line and the two around it.",
        );
        settings_choice_row(
            ui,
            "fs-layout",
            &mut self.settings.fs_layout,
            "Fullscreen layout",
            &[
                (FsLayout::Vertical, "Vertical"),
                (FsLayout::Horizontal, "Horizontal"),
            ],
            "Vertical stacks the cover above the lyrics. Horizontal puts them side by side.",
        );
        settings_toggle(
            ui,
            &mut self.settings.native_fs,
            "Use native fullscreen",
            "Hides the window frame. On some GPU and compositor setups this quits the app. The overlay still covers the screen either way.",
        );
        settings_sub(ui, "Immersive");
        settings_toggle(
            ui,
            &mut self.settings.immersive,
            "Immersive fullscreen",
            "Uncheck for the classic fullscreen view.",
        );
        settings_choice_row(
            ui,
            "im-layout",
            &mut self.settings.im_layout,
            "Immersive layout",
            &[
                (ImLayout::Split, "Split — cover and lyrics"),
                (ImLayout::Overlay, "Overlay — lyrics on the background"),
            ],
            "Split keeps the cover beside the lyrics. Overlay puts the lyrics on the background.",
        );
        settings_choice_row(
            ui,
            "im-bg",
            &mut self.settings.im_bg,
            "Background",
            &[
                (ImBg::Flow, "Previous look"),
                (ImBg::Static, "Blurred cover"),
                (ImBg::Motion, "Animated cover"),
                (ImBg::Dynamic, "Immersive"),
                (ImBg::Gradient, "Colors only"),
                (ImBg::DynamicBlended, "Dynamic blended"),
            ],
            "What fills the screen behind the lyrics.",
        );
        if self.settings.im_bg == ImBg::DynamicBlended {
            dim_note(
                ui,
                "Uses Apple Motion artwork on the left. Tracks without it fall back to the still cover.",
            );
            ui.add_space(8.0);
        }
        settings_toggle(
            ui,
            &mut self.settings.motion_covers,
            "Play animated covers",
            "Motion artwork where Apple provides it.",
        );
        settings_choice_row(
            ui,
            "im-cover",
            &mut self.settings.im_cover,
            "Foreground cover",
            &[
                (ImCover::Animated, "Animated"),
                (ImCover::Still, "Still"),
                (ImCover::Hidden, "Hidden"),
            ],
            "The cover sitting in front of the background.",
        );
        settings_row(ui, |ui| {
            settings_columns(
                ui,
                |ui| dim_note(ui, "How soft the background is."),
                |ui| settings_slider(ui, "Blur", &mut self.settings.im_blur, 0.0..=40.0),
            );
        });
        settings_row(ui, |ui| {
            settings_columns(
                ui,
                |ui| dim_note(ui, "How dark the background is."),
                |ui| settings_slider(ui, "Dim", &mut self.settings.im_dim, 0.0..=90.0),
            );
        });
    }

    fn settings_motion(&mut self, ui: &mut Ui) {
        settings_title(ui, "Motion");
        settings_toggle(
            ui,
            &mut self.settings.kawarp_follow_song,
            "Follow the song",
            "The immersive background matches how loud the song is right now.",
        );
        if !self.settings.kawarp_follow_song {
            settings_row(ui, |ui| {
                settings_columns(
                    ui,
                    |ui| dim_note(ui, "Steady speed. 0.4 is the original."),
                    |ui| {
                        ui.horizontal(|ui| {
                            let name = ui.label(RichText::new("Speed").size(14.0).color(c::TEXT));
                            ui.spacing_mut().slider_width = 110.0;
                            ui.add(
                                egui::Slider::new(
                                    &mut self.settings.kawarp_speed,
                                    0.0..=crate::kawarp::MAX_SPEED,
                                )
                                .fixed_decimals(1),
                            )
                            .labelled_by(name.id);
                            let at_default =
                                (self.settings.kawarp_speed - crate::kawarp::DEFAULT_SPEED).abs()
                                    < 0.001;
                            if ui
                                .add_enabled(!at_default, quiet_button("Reset"))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Reset to the default speed")
                                .clicked()
                            {
                                self.settings.kawarp_speed = crate::kawarp::DEFAULT_SPEED;
                            }
                        });
                    },
                );
            });
        }
    }

    fn settings_general(&mut self, ui: &mut Ui) {
        settings_title(ui, "App");
        settings_toggle(
            ui,
            &mut self.settings.notifications,
            "Notify when the track changes",
            "A desktop notification with the cover. Off until you turn it on.",
        );
        #[cfg(target_os = "linux")]
        settings_toggle(
            ui,
            &mut self.settings.tray_icon,
            "Show a tray icon",
            "Right-click for play, pause, previous, next, and recent songs and playlists. GNOME needs an AppIndicator extension. Closing the window still quits.",
        );
        settings_sub(ui, "Updates");
        let version = env!("CARGO_PKG_VERSION");
        let update_status = self.update_status().to_owned();
        let update_busy = self.update_busy();
        settings_row(ui, |ui| {
            let status = update_status.clone();
            settings_columns(
                ui,
                |ui| {
                    dim_note(ui, &format!("Current version {version}"));
                    if !status.is_empty() {
                        ui.add_space(4.0);
                        dim_note(ui, &status);
                    }
                },
                |ui| {
                    settings_check(
                        ui,
                        &mut self.settings.check_updates,
                        "Check for updates automatically",
                    );
                    ui.add_space(8.0);
                    if ui
                        .add_enabled(!update_busy, quiet_button("Check now"))
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        self.check_for_update_now(&ctx);
                    }
                },
            );
        });
    }

    fn settings_keys(&mut self, ui: &mut Ui) {
        settings_title(ui, "Keyboard");
        dim_note(
            ui,
            "Click a shortcut, then press the keys you want. Esc cancels.",
        );
        ui.add_space(12.0);
        if let Some(note) = &self.key_notice {
            ui.label(RichText::new(note).size(12.0).color(c::ACCENT));
            ui.add_space(8.0);
        }
        for action in Action::ALL {
            let binding = self.settings.binding(action);
            let capturing = self.key_capture == Some(action);
            let mut clicked = false;
            settings_row(ui, |ui| {
                settings_columns(
                    ui,
                    |ui| {
                        ui.label(RichText::new(action.label()).size(14.0).color(c::TEXT));
                        if capturing {
                            dim_note(ui, "Press a key…");
                        }
                    },
                    |ui| {
                        let text = if capturing {
                            "Press a key…".to_string()
                        } else {
                            binding.label()
                        };
                        if press(ui, quiet_button(&text)).clicked() {
                            clicked = true;
                        }
                    },
                );
            });
            if clicked {
                self.key_capture = Some(action);
                self.key_notice = None;
            }
        }
        ui.add_space(8.0);
        if press(ui, quiet_button("Reset to defaults")).clicked() {
            self.settings.keys.clear();
            self.key_capture = None;
            self.key_notice = None;
        }
    }

    fn settings_connect(&mut self, ui: &mut Ui) {
        settings_title(ui, "Jam");
        settings_row(ui, |ui| {
            settings_columns(
                ui,
                |ui| dim_note(ui, "Shown to other people in a jam."),
                |ui| {
                    let name = ui.label(RichText::new("Name").size(14.0).color(c::TEXT));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.jam_name)
                            .hint_text("Listener")
                            .desired_width(ui.available_width()),
                    )
                    .labelled_by(name.id);
                },
            );
        });
        settings_row(ui, |ui| {
            settings_columns(
                ui,
                |ui| {
                    dim_note(
                        ui,
                        "A jam syncs the queue over a direct connection. No server and no open port. Each person plays with their own Apple Music account.",
                    );
                },
                |ui| {
                    let mut control = self.settings.jam_guests_can_control;
                    if settings_check(ui, &mut control, "Let guests control playback").changed() {
                        if self.jam.is_host() {
                            self.jam_set_control(control);
                        } else {
                            self.settings.jam_guests_can_control = control;
                        }
                    }
                },
            );
        });
        settings_toggle(
            ui,
            &mut self.settings.jam_notify_presence,
            "Notify when people join or leave",
            "A desktop notification. Off until you turn it on.",
        );
        settings_sub(ui, "Discord");
        settings_toggle(
            ui,
            &mut self.settings.discord,
            "Show the current song on Discord",
            "Rich presence while Sonora is playing. Discord has to be running.",
        );
        settings_row(ui, |ui| {
            settings_columns(
                ui,
                |ui| {
                    dim_note(
                        ui,
                        "Leave this empty for the built-in app, or paste your own Discord application ID.",
                    );
                },
                |ui| {
                    let app = ui.label(RichText::new("App ID").size(14.0).color(c::TEXT));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.discord_app_id)
                            .hint_text("Built-in Sonora app")
                            .desired_width(ui.available_width()),
                    )
                    .labelled_by(app.id);
                },
            );
        });
    }
}

enum FileAct {
    Play(usize),
    Next(usize),
    Append(usize),
    Reveal(std::path::PathBuf),
}

fn song_count(n: usize) -> String {
    if n == 1 {
        "1 song".to_string()
    } else {
        format!("{n} songs")
    }
}

struct FileGroup {
    open: FilesOpen,
    tracks: Vec<shell::files_lib::LocalTrack>,
}

/// Albums first (first-seen), then one singles group per artist (first-seen),
/// then one loose group per track. Does not reorder tracks inside a group.
fn file_groups(tracks: &[shell::files_lib::LocalTrack]) -> Vec<FileGroup> {
    let mut albums: Vec<FileGroup> = Vec::new();
    let mut singles: Vec<FileGroup> = Vec::new();
    let mut loose: Vec<FileGroup> = Vec::new();
    for track in tracks {
        let album = track.album.trim();
        let artist = track.artist.trim();
        if !album.is_empty() {
            if let Some(group) = albums
                .iter_mut()
                .find(|group| matches!(&group.open, FilesOpen::Album(name) if name == album))
            {
                group.tracks.push(track.clone());
            } else {
                albums.push(FileGroup {
                    open: FilesOpen::Album(album.to_string()),
                    tracks: vec![track.clone()],
                });
            }
        } else if !artist.is_empty() {
            if let Some(group) = singles
                .iter_mut()
                .find(|group| matches!(&group.open, FilesOpen::Singles(name) if name == artist))
            {
                group.tracks.push(track.clone());
            } else {
                singles.push(FileGroup {
                    open: FilesOpen::Singles(artist.to_string()),
                    tracks: vec![track.clone()],
                });
            }
        } else {
            loose.push(FileGroup {
                open: FilesOpen::Loose(track.id.clone()),
                tracks: vec![track.clone()],
            });
        }
    }
    albums.append(&mut singles);
    albums.append(&mut loose);
    albums
}

struct FileFace {
    card_title: String,
    card_sub: String,
    heading: String,
    /// Empty hides the artist link.
    heading_artist: String,
    /// Heading calls `open_album_by_name`.
    catalog: bool,
}

fn file_face(group: &FileGroup) -> FileFace {
    match &group.open {
        FilesOpen::Album(album) => {
            let heading_artist = group
                .tracks
                .iter()
                .find_map(|track| {
                    let artist = track.artist.trim();
                    (!artist.is_empty()).then(|| artist.to_string())
                })
                .unwrap_or_default();
            let card_sub = if heading_artist.is_empty() {
                song_count(group.tracks.len())
            } else {
                format!("{heading_artist} · {}", song_count(group.tracks.len()))
            };
            FileFace {
                card_title: album.clone(),
                card_sub,
                heading: album.clone(),
                heading_artist,
                catalog: true,
            }
        }
        FilesOpen::Singles(artist) => FileFace {
            card_title: artist.clone(),
            card_sub: song_count(group.tracks.len()),
            heading: "Singles".to_string(),
            heading_artist: artist.clone(),
            catalog: false,
        },
        FilesOpen::Loose(_) => {
            let title = group
                .tracks
                .first()
                .map(|track| track.title.trim())
                .filter(|title| !title.is_empty())
                .unwrap_or("Track");
            FileFace {
                card_title: title.to_string(),
                card_sub: song_count(1),
                heading: title.to_string(),
                heading_artist: String::new(),
                catalog: false,
            }
        }
        FilesOpen::None => unreachable!("a file group is never closed"),
    }
}

fn shelf_picker(ui: &mut Ui, shelf: &mut Shelf) {
    let current = *shelf;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (mode, label) in [(Shelf::Albums, "Albums"), (Shelf::Songs, "Songs")] {
            let selected = current == mode;
            let text = RichText::new(label)
                .font(if selected {
                    fonts::strong_font(13.0)
                } else {
                    fonts::body_font(13.0)
                })
                .color(if selected { c::ACCENT2 } else { c::TEXT });
            if ui
                .selectable_label(selected, text)
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                *shelf = mode;
            }
        }
    });
}

struct AlbumHeadClick {
    open_album: bool,
    open_artist: bool,
    play: bool,
}

/// Large cover, title, and Play — the album header used by Apple Music,
/// Spotify, and Deezer once you open a release.
fn shelf_album_head(
    ui: &mut Ui,
    cover: Option<&egui::TextureHandle>,
    title: &str,
    title_link: bool,
    artist: &str,
    count: usize,
) -> AlbumHeadClick {
    let mut clicked = AlbumHeadClick {
        open_album: false,
        open_artist: false,
        play: false,
    };
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let (art, _) = ui.allocate_exact_size(vec2(148.0, 148.0), egui::Sense::hover());
        if let Some(tex) = cover {
            widgets::paint_cover(ui.painter(), art, tex, 12.0);
        } else if let Some(letter) = title.chars().next() {
            icons::letter_tile(ui.painter(), art, [12.0; 4], letter);
        } else {
            ui.painter()
                .rect_filled(art, egui::CornerRadius::from(12.0), c::PANEL2);
        }
        ui.add_space(6.0);
        ui.vertical(|ui| {
            ui.add_space(16.0);
            if title_link
                && widgets::name_link(ui, title, fonts::strong_font(26.0), c::TEXT, "Open album")
            {
                clicked.open_album = true;
            } else if !title_link {
                ui.label(
                    RichText::new(title)
                        .font(fonts::strong_font(26.0))
                        .color(c::TEXT),
                );
            }
            if !artist.trim().is_empty()
                && widgets::name_link(ui, artist, fonts::body_font(14.0), c::DIM, "Open artist")
            {
                clicked.open_artist = true;
            }
            ui.label(RichText::new(song_count(count)).size(13.0).color(c::DIM));
            ui.add_space(10.0);
            if ui
                .button("Play")
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                clicked.play = true;
            }
        });
    });
    clicked
}

fn file_matches(track: &shell::files_lib::LocalTrack, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    track.title.to_lowercase().contains(query)
        || track.artist.to_lowercase().contains(query)
        || track.album.to_lowercase().contains(query)
}

fn download_mirrors(
    root: &std::path::Path,
    tracks: &[shell::downloads::DownloadEntry],
) -> Vec<MirrorEntry> {
    tracks
        .iter()
        .map(|track| {
            let cover =
                shell::downloads::existing_cover(root, track.album_id.as_deref(), &track.id);
            MirrorEntry {
                item: QueueItem {
                    id: track.id.clone(),
                    kind: "song".into(),
                    title: (!track.title.is_empty()).then(|| track.title.clone()),
                    artist: (!track.artist.is_empty()).then(|| track.artist.clone()),
                },
                radio: false,
                art: cover.map(|cover| cover.display().to_string()),
                duration_ms: (track.duration_ms > 0).then_some(track.duration_ms),
                album: (!track.album.is_empty()).then(|| track.album.clone()),
                genres: Vec::new(),
                jam_uid: 0,
                added_by: String::new(),
                added_by_id: String::new(),
            }
        })
        .collect()
}

fn file_mirrors(tracks: &[shell::files_lib::LocalTrack]) -> Vec<MirrorEntry> {
    tracks
        .iter()
        .map(|track| {
            let art = shell::files_lib::art_path(&track.id);
            MirrorEntry {
                item: QueueItem {
                    id: track.id.clone(),
                    kind: "file".into(),
                    title: (!track.title.is_empty()).then(|| track.title.clone()),
                    artist: (!track.artist.is_empty()).then(|| track.artist.clone()),
                },
                radio: false,
                art: (track.has_art && art.is_file()).then(|| art.display().to_string()),
                duration_ms: (track.duration_ms > 0).then_some(track.duration_ms),
                album: (!track.album.is_empty()).then(|| track.album.clone()),
                genres: Vec::new(),
                jam_uid: 0,
                added_by: String::new(),
                added_by_id: String::new(),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Jam panel building blocks
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum JamBtnStyle {
    Primary,
    Success,
    Secondary,
    Danger,
}

fn jam_card(ui: &mut Ui, body: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(c::PANEL2)
        .corner_radius(CornerRadius::from(12.0))
        .stroke(Stroke::new(1.0, c::LINE))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui);
        });
}

fn jam_button(
    ui: &mut Ui,
    label: &str,
    style: JamBtnStyle,
    icon: Option<fn(&egui::Painter, Rect, Color32)>,
    enabled: bool,
) -> egui::Response {
    let w = ui.available_width();
    let h = 34.0;
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, h), sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if enabled {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();

    let (fill, stroke, text_c) = match style {
        JamBtnStyle::Primary => {
            let bg = if !enabled {
                c::ACCENT.gamma_multiply(0.35)
            } else if pressed {
                c::ACCENT.gamma_multiply(0.85)
            } else if hovered {
                c::ACCENT2
            } else {
                c::ACCENT
            };
            (bg, Stroke::NONE, if enabled { c::WHITE } else { c::DIM })
        }
        JamBtnStyle::Success => (Color32::from_rgb(0x1b, 0x8a, 0x5a), Stroke::NONE, c::WHITE),
        JamBtnStyle::Secondary => {
            let bg = if !enabled {
                Color32::from_rgb(0x1a, 0x1a, 0x22)
            } else if pressed {
                Color32::from_rgb(0x22, 0x22, 0x2c)
            } else if hovered {
                Color32::from_rgb(0x2d, 0x2d, 0x3a)
            } else {
                Color32::from_rgb(0x24, 0x24, 0x30)
            };
            let st = Stroke::new(
                1.0,
                if hovered {
                    Color32::from_rgb(0x3a, 0x3a, 0x4a)
                } else {
                    c::LINE
                },
            );
            (bg, st, if enabled { c::TEXT } else { c::DIM })
        }
        JamBtnStyle::Danger => {
            let bg = if pressed {
                Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 52)
            } else if hovered {
                Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 38)
            } else {
                Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, 20)
            };
            let st = Stroke::new(
                1.0,
                Color32::from_rgba_unmultiplied(0xfa, 0x2d, 0x48, if hovered { 130 } else { 75 }),
            );
            (bg, st, c::ACCENT2)
        }
    };

    ui.painter().rect(
        rect,
        CornerRadius::from(9.0),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );

    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), fonts::strong_font(13.0), text_c);
    if let Some(draw_icon) = icon {
        let icon_sz = 20.0;
        let gap = 5.0;
        let total = icon_sz + gap + galley.size().x;
        let x0 = rect.center().x - total / 2.0;
        let icon_r = Rect::from_center_size(
            pos2(x0 + icon_sz / 2.0, rect.center().y),
            vec2(icon_sz, icon_sz),
        );
        draw_icon(ui.painter(), icon_r, text_c);
        ui.painter().galley(
            pos2(x0 + icon_sz + gap, rect.center().y - galley.size().y / 2.0),
            galley,
            text_c,
        );
    } else {
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x / 2.0,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            text_c,
        );
    }
    resp
}

fn jam_toggle(ui: &mut Ui, on: &mut bool, label: &str) -> egui::Response {
    let size = vec2(36.0, 20.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, label)
    });
    resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);

    let how_on = ui.ctx().animate_bool_responsive(resp.id, *on);
    let r = rect.height() / 2.0;
    let off_bg = Color32::from_rgb(0x32, 0x32, 0x40);
    let bg = Color32::from_rgb(
        (off_bg.r() as f32 + (c::ACCENT.r() as f32 - off_bg.r() as f32) * how_on) as u8,
        (off_bg.g() as f32 + (c::ACCENT.g() as f32 - off_bg.g() as f32) * how_on) as u8,
        (off_bg.b() as f32 + (c::ACCENT.b() as f32 - off_bg.b() as f32) * how_on) as u8,
    );
    ui.painter().rect_filled(rect, CornerRadius::from(r), bg);

    let knob_x = egui::lerp((rect.left() + r)..=(rect.right() - r), how_on);
    ui.painter()
        .circle_filled(pos2(knob_x, rect.center().y), r - 2.5, c::WHITE);
    resp
}

fn jam_path_color(path: PathKind, has_peers: bool) -> Color32 {
    if !has_peers {
        return c::ACCENT;
    }
    match path {
        PathKind::Direct => Color32::from_rgb(0x34, 0xd3, 0x99),
        PathKind::Relayed => Color32::from_rgb(0xfb, 0xbf, 0x24),
        PathKind::Unknown => c::ACCENT,
    }
}

fn paint_status_pill(ui: &mut Ui, text: &str, dot_color: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), fonts::strong_font(11.0), c::TEXT);
    let pad_x = 9.0;
    let dot_r = 3.2;
    let gap = 6.0;
    let w = pad_x * 2.0 + dot_r * 2.0 + gap + galley.size().x;
    let h = 22.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::from(11.0),
        Color32::from_rgba_unmultiplied(dot_color.r(), dot_color.g(), dot_color.b(), 26),
        Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(dot_color.r(), dot_color.g(), dot_color.b(), 80),
        ),
        egui::StrokeKind::Inside,
    );
    ui.painter().circle_filled(
        pos2(rect.left() + pad_x + dot_r, rect.center().y),
        dot_r,
        dot_color,
    );
    ui.painter().galley(
        pos2(
            rect.left() + pad_x + dot_r * 2.0 + gap,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        c::TEXT,
    );
}

fn paint_jam_avatar(painter: &egui::Painter, rect: Rect, name: &str, is_host: bool, seed: &str) {
    let r = rect.height().min(rect.width()) / 2.0;
    if is_host {
        icons::gradient_rounded_rect(painter, rect, [r; 4], c::ACCENT, c::ACCENT2);
    } else {
        const PALETTE: [Color32; 6] = [
            Color32::from_rgb(0x4f, 0x6d, 0xf5),
            Color32::from_rgb(0x14, 0x9b, 0x8b),
            Color32::from_rgb(0xd9, 0x77, 0x24),
            Color32::from_rgb(0x8b, 0x5c, 0xf6),
            Color32::from_rgb(0x02, 0x84, 0xc7),
            Color32::from_rgb(0xc0, 0x4c, 0x93),
        ];
        let hash = seed.bytes().fold(0usize, |acc, b| {
            acc.wrapping_mul(31).wrapping_add(b as usize)
        });
        painter.circle_filled(rect.center(), r, PALETTE[hash % PALETTE.len()]);
    }
    let ch = name
        .trim()
        .chars()
        .next()
        .unwrap_or('L')
        .to_uppercase()
        .to_string();
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        ch,
        fonts::strong_font(rect.height() * 0.46),
        c::WHITE,
    );
}

fn short_ticket(ticket: &str) -> String {
    if ticket.len() <= 30 {
        return ticket.to_string();
    }
    let head: String = ticket.chars().take(21).collect();
    let tail: String = ticket
        .chars()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use apple_music_core::models::{LyricLine, LyricWord, Lyrics};

    use super::*;

    #[test]
    fn karaoke_sweep_overrides_to_white() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        let mut engine = LyricEngine::default();
        engine.set_target("t", "Song", "Artist");
        engine.set_duration(Some(10_000));
        engine.set_lyrics(Lyrics {
            lines: vec![LyricLine {
                ms: 0,
                end_ms: Some(4_000),
                text: "hello world".into(),
                words: vec![
                    LyricWord {
                        ms: 0,
                        end_ms: Some(1_000),
                        text: "hello".into(),
                    },
                    LyricWord {
                        ms: 1_000,
                        end_ms: Some(2_000),
                        text: "world".into(),
                    },
                ],
                bg: false,
                agent: None,
            }],
            synced: true,
            ..Lyrics::default()
        });
        assert!(engine.update(500));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let _ = lyric_lines(ui, &engine, false, 500, 400.0, None, true);
        });
        out.textures_delta.clear();
        let run = crate::lyric_text::raster(
            "hello",
            28.0,
            1.0,
            Color32::from_gray(120),
            Some((0.5, Color32::WHITE)),
        )
        .expect("lyric font");
        let w = run.image.size[0];
        let h = run.image.size[1];
        let mut left = 0.0f32;
        let mut right = 0.0f32;
        for y in 0..h {
            for x in 0..w {
                let p = run.image.pixels[y * w + x];
                let lum = p.r() as f32 + p.g() as f32 + p.b() as f32;
                if x < w / 2 {
                    left += lum;
                } else {
                    right += lum;
                }
            }
        }
        assert!(
            left > right,
            "the karaoke sweep must be brighter on the left of the word"
        );
    }

    fn local_track(
        id: &str,
        title: &str,
        artist: &str,
        album: &str,
    ) -> shell::files_lib::LocalTrack {
        shell::files_lib::LocalTrack {
            id: id.to_string(),
            path: std::path::PathBuf::new(),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            track_number: None,
            duration_ms: 0,
            has_art: false,
        }
    }

    #[test]
    fn albumless_files_do_not_share_one_unknown_album() {
        let tracks = vec![
            local_track("a", "Song A", "Ada", ""),
            local_track("b", "Song B", "Ada", ""),
            local_track("c", "Song C", "Bea", ""),
            local_track("d", "Loose", "", ""),
            local_track("e", "Other", "", ""),
            local_track("w", "Spaced", " ", " "),
            local_track("f", "Keep", "Ada", "Real"),
            local_track("g", "Keep 2", "Bea", "Real"),
        ];
        let groups = file_groups(&tracks);
        let faces: Vec<_> = groups.iter().map(file_face).collect();

        assert_eq!(groups[0].open, FilesOpen::Album("Real".into()));
        assert_eq!(faces[0].card_title, "Real");
        assert_eq!(faces[0].heading, "Real");
        assert!(faces[0].catalog);
        assert_eq!(faces[0].heading_artist, "Ada");
        assert_eq!(faces[0].card_sub, "Ada \u{00b7} 2 songs");
        assert_eq!(
            groups[0]
                .tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["f", "g"]
        );

        assert_eq!(groups[1].open, FilesOpen::Singles("Ada".into()));
        assert_eq!(faces[1].card_title, "Ada");
        assert_eq!(faces[1].heading, "Singles");
        assert!(!faces[1].catalog);
        assert_eq!(faces[1].heading_artist, "Ada");
        assert_eq!(faces[1].card_sub, "2 songs");
        assert_eq!(
            groups[1]
                .tracks
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );

        assert_eq!(groups[2].open, FilesOpen::Singles("Bea".into()));
        assert_eq!(faces[2].card_title, "Bea");
        assert_eq!(faces[2].heading, "Singles");
        assert_eq!(faces[2].card_sub, "1 song");
        assert_eq!(groups[2].tracks[0].id, "c");

        assert_eq!(groups[3].open, FilesOpen::Loose("d".into()));
        assert_eq!(faces[3].card_title, "Loose");
        assert_eq!(faces[3].heading, "Loose");
        assert!(!faces[3].catalog);
        assert_eq!(faces[3].heading_artist, "");
        assert_eq!(faces[3].card_sub, "1 song");

        assert_eq!(groups[4].open, FilesOpen::Loose("e".into()));
        assert_eq!(faces[4].card_title, "Other");
        assert_eq!(faces[4].heading, "Other");

        assert_eq!(groups[5].open, FilesOpen::Loose("w".into()));
        assert_eq!(faces[5].card_title, "Spaced");
        assert_eq!(faces[5].heading, "Spaced");

        assert!(faces
            .iter()
            .all(|face| face.card_title != "Unknown album" && face.heading != "Unknown album"));
    }
}
