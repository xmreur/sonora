//! Sonora UI shell (egui/eframe).
//!
//! This crate holds the whole frontend: theming, widgets, views and the
//! application state. Backend services (auth, playback, API) live in the
//! `shell` crate and are wired in as phases land.

pub mod app;
pub mod artwork;
pub mod backend;
pub mod fonts;
pub mod gst_bundle;
pub mod icons;
pub mod immersive;
pub mod jam;
pub mod kawarp;
mod lyric_text;
pub mod lyrics;
pub mod motion;
pub mod player;
pub mod store;
pub mod theme;
pub mod tray;
#[cfg(test)]
mod ui_smoke;
pub mod views;
pub mod widgets;
