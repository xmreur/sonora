//! Sonora-owned download library.
//!
//! `<root>/library.json` is the index. Audio lives under
//! `<root>/tracks/<sanitized id>/`. Still covers for tracks that share an
//! album id live once under `<root>/albums/<sanitized album id>/`
//! (`cover.jpg`, `cover-hd.jpg`); a track with no album id keeps its cover
//! beside the audio. Directory names are a sanitized form of the id so a
//! hostile id cannot escape those folders.

use apple_music_core::models::{Artwork, Playlist, PlaylistDetail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DownloadEntry {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    #[serde(default)]
    pub album_id: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    /// Library song id (`i.*`) when the download was requested that way.
    #[serde(default)]
    pub library_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct DownloadLibrary {
    #[serde(default)]
    pub tracks: BTreeMap<String, DownloadEntry>,
    /// Snapshots of playlists the user downloaded. Keyed by playlist id;
    /// missing from older library files, which load as an empty map.
    #[serde(default)]
    pub playlists: BTreeMap<String, PlaylistDetail>,
}

#[derive(Debug, Clone, Default)]
pub struct DownloadStatus {
    pub running: bool,
    pub done: u32,
    pub total: u32,
    pub failed: u32,
    pub label: String,
    pub last_error: Option<String>,
}

pub struct Downloads {
    root: Mutex<PathBuf>,
    library: Mutex<DownloadLibrary>,
    status: Mutex<DownloadStatus>,
    inflight: Mutex<HashSet<String>>,
    failed: Mutex<HashMap<String, String>>,
    generation: AtomicU64,
    tx: Mutex<Option<UnboundedSender<String>>>,
}

impl Downloads {
    pub fn new() -> Self {
        let root = default_downloads_dir();
        let library = load_library(&root);
        share_existing_covers(&root, &library);
        Self {
            root: Mutex::new(root),
            library: Mutex::new(library),
            status: Mutex::new(DownloadStatus::default()),
            inflight: Mutex::new(HashSet::new()),
            failed: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(1),
            tx: Mutex::new(None),
        }
    }

    pub fn root(&self) -> PathBuf {
        self.root
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> DownloadStatus {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Point at another tree. Does not move files.
    pub fn set_root(&self, dir: PathBuf) {
        let dir = if dir.as_os_str().is_empty() {
            default_downloads_dir()
        } else {
            dir
        };
        let mut root = self.root.lock().unwrap_or_else(|e| e.into_inner());
        if *root == dir {
            return;
        }
        *root = dir.clone();
        drop(root);
        let loaded = load_library(&dir);
        share_existing_covers(&dir, &loaded);
        *self.library.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn contains(&self, id: &str) -> bool {
        let root = self.root();
        let lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        lookup(&lib, id).is_some_and(|e| audio_path(&root, &e.id).is_file())
    }

    pub fn saved_ids(&self) -> HashSet<String> {
        let root = self.root();
        let lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        let mut ids = HashSet::new();
        for (id, entry) in &lib.tracks {
            if audio_path(&root, id).is_file() {
                ids.insert(id.clone());
                if let Some(library_id) = &entry.library_id {
                    ids.insert(library_id.clone());
                }
            }
        }
        ids
    }

    pub fn list(&self) -> Vec<DownloadEntry> {
        let root = self.root();
        let lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        lib.tracks
            .values()
            .filter(|e| audio_path(&root, &e.id).is_file())
            .cloned()
            .collect()
    }

    pub fn entry(&self, id: &str) -> Option<DownloadEntry> {
        let lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        let entry = lookup(&lib, id)?.clone();
        drop(lib);
        if audio_path(&self.root(), &entry.id).is_file() {
            Some(entry)
        } else {
            None
        }
    }

    /// Remember the playlist a download came from. Saving the snapshot even
    /// when every track is already on disk is what makes the playlist
    /// browsable offline (the per-track index alone has no playlist data).
    pub fn save_playlist(&self, detail: &PlaylistDetail) -> Result<(), String> {
        if detail.playlist.id.trim().is_empty() {
            return Err("playlist has no id".to_string());
        }
        let root = self.root();
        let mut lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        let mut snapshot = detail.clone();
        snapshot.offline = false;
        lib.playlists.insert(snapshot.playlist.id.clone(), snapshot);
        save_library(&root, &lib)?;
        drop(lib);
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Stored snapshot, without availability checks. Used to refresh it
    /// after a successful online fetch.
    pub fn playlist(&self, id: &str) -> Option<PlaylistDetail> {
        let lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        lib.playlists.get(id).cloned()
    }

    /// Saved playlists as cards for the offline Playlists view.
    pub fn offline_playlists(&self) -> Vec<Playlist> {
        let lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<Playlist> = lib
            .playlists
            .values()
            .map(|detail| {
                let mut p = detail.playlist.clone();
                p.track_count = Some(detail.tracks.len() as u32);
                p
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Rebuild a playlist detail for offline display. Tracks keep their
    /// saved order and metadata; missing audio becomes an unavailable row,
    /// and local cover files replace URLs that would need the network.
    pub fn offline_detail(&self, id: &str) -> Option<PlaylistDetail> {
        let root = self.root();
        let lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = lib.playlists.get(id)?;
        Some(offline_detail_from(&root, &lib, snapshot))
    }

    pub fn read_audio(&self, id: &str) -> Option<(DownloadEntry, Vec<u8>)> {
        let entry = self.entry(id)?;
        let bytes = std::fs::read(audio_path(&self.root(), &entry.id)).ok()?;
        if bytes.is_empty() {
            None
        } else {
            Some((entry, bytes))
        }
    }

    pub fn cover_file(&self, id: &str) -> Option<PathBuf> {
        let entry = self.entry(id)?;
        existing_cover(&self.root(), entry.album_id.as_deref(), &entry.id)
    }

    pub fn has_lyrics(&self, id: &str) -> bool {
        let Some(entry) = self.entry(id) else {
            return false;
        };
        lyrics_path(&self.root(), &entry.id).is_file()
    }

    pub fn read_lyrics(&self, id: &str) -> Option<apple_music_core::models::Lyrics> {
        let entry = self.entry(id)?;
        let raw = std::fs::read(lyrics_path(&self.root(), &entry.id)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    pub fn write_lyrics(
        &self,
        id: &str,
        lyrics: &apple_music_core::models::Lyrics,
    ) -> Result<(), String> {
        let entry = self
            .entry(id)
            .ok_or_else(|| "that track is not downloaded".to_string())?;
        let raw = serde_json::to_vec_pretty(lyrics).map_err(|e| e.to_string())?;
        write_atomic(&lyrics_path(&self.root(), &entry.id), &raw)
    }

    /// Insert `id` into the in-flight set. False when it is already queued
    /// or saved.
    pub fn claim(&self, id: &str) -> bool {
        if self.contains(id) && self.has_lyrics(id) {
            return false;
        }
        let inserted = self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string());
        if inserted {
            self.failed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id);
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        inserted
    }

    pub fn release(&self, id: &str) {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inflight_ids(&self) -> HashSet<String> {
        self.inflight
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn failures(&self) -> HashMap<String, String> {
        self.failed
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn note_failure(&self, id: &str, err: &str) {
        self.failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), err.to_string());
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn clear_failure(&self, id: &str) {
        let removed = self
            .failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
            .is_some();
        if removed {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn begin_batch(&self, count: u32, label: String) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if !status.running {
            *status = DownloadStatus::default();
        }
        status.running = true;
        status.total = status.total.saturating_add(count);
        status.label = label;
    }

    pub fn finish_one(&self, error: Option<String>) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if error.is_some() {
            status.failed = status.failed.saturating_add(1);
            status.last_error = error;
        } else {
            status.done = status.done.saturating_add(1);
        }
        if status.done.saturating_add(status.failed) >= status.total {
            status.running = false;
        }
    }

    /// First call installs the worker channel and returns its receiver.
    pub fn install_worker(&self) -> Option<UnboundedReceiver<String>> {
        let mut tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        if tx.is_some() {
            return None;
        }
        let (send, recv) = tokio::sync::mpsc::unbounded_channel();
        *tx = Some(send);
        Some(recv)
    }

    pub fn push(&self, id: String) -> Result<(), String> {
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let tx = tx
            .as_ref()
            .ok_or_else(|| "download worker is not running".to_string())?;
        tx.send(id)
            .map_err(|_| "download worker stopped".to_string())
    }

    pub fn insert(&self, entry: DownloadEntry) -> Result<(), String> {
        let root = self.root();
        let mut lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        lib.tracks.insert(entry.id.clone(), entry);
        save_library(&root, &lib)?;
        drop(lib);
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<String, String> {
        let root = self.root();
        let mut lib = self.library.lock().unwrap_or_else(|e| e.into_inner());
        let entry = lookup(&lib, id)
            .cloned()
            .ok_or_else(|| "that track is not downloaded".to_string())?;
        let key = entry.id.clone();
        lib.tracks.remove(&key);
        let album_id = entry.album_id.clone();
        let drop_album = album_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some_and(|album| {
                !lib.tracks
                    .values()
                    .any(|e| e.album_id.as_deref() == Some(album))
            });
        save_library(&root, &lib)?;
        drop(lib);
        let dir = audio_path(&root, &key)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.join("tracks").join(sanitize_id(&key)));
        if dir.starts_with(root.join("tracks")) {
            let _ = std::fs::remove_dir_all(&dir);
        }
        if drop_album {
            if let Some(album) = album_id.as_deref() {
                let album_dir = root.join("albums").join(sanitize_id(album));
                if album_dir.starts_with(root.join("albums")) {
                    let _ = std::fs::remove_dir_all(album_dir);
                }
            }
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(format!("Removed {key}"))
    }
}

impl Default for Downloads {
    fn default() -> Self {
        Self::new()
    }
}

pub fn default_downloads_dir() -> PathBuf {
    dirs::audio_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Music")))
        .unwrap_or_else(std::env::temp_dir)
        .join("Sonora")
}

/// Directory-safe id. Slashes and `..` cannot survive this.
pub fn sanitize_id(id: &str) -> String {
    let safe: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let trimmed = safe.trim_matches('.');
    if trimmed.is_empty() {
        "track".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn audio_path(root: &Path, id: &str) -> PathBuf {
    track_dir(root, id).join("audio.m4a")
}

fn album_key(album_id: Option<&str>) -> Option<&str> {
    album_id.map(str::trim).filter(|s| !s.is_empty())
}

/// Still covers live once per album. Tracks with no album id keep the
/// file next to their audio.
pub fn cover_dir(root: &Path, album_id: Option<&str>, track_id: &str) -> PathBuf {
    match album_key(album_id) {
        Some(album) => root.join("albums").join(sanitize_id(album)),
        None => track_dir(root, track_id),
    }
}

pub fn cover_path(root: &Path, album_id: Option<&str>, track_id: &str) -> PathBuf {
    cover_dir(root, album_id, track_id).join("cover.jpg")
}

/// Upgraded cover, written beside the original. A distinct file name
/// matters: the UI caches textures by path, so overwriting `cover.jpg`
/// would keep painting the old pixels until eviction.
pub fn cover_hd_path(root: &Path, album_id: Option<&str>, track_id: &str) -> PathBuf {
    cover_dir(root, album_id, track_id).join("cover-hd.jpg")
}

/// Best cover on disk: the upgraded fullscreen file when present, else
/// the original (possibly 600px) one.
pub fn existing_cover(root: &Path, album_id: Option<&str>, track_id: &str) -> Option<PathBuf> {
    let hd = cover_hd_path(root, album_id, track_id);
    if hd.is_file() {
        return Some(hd);
    }
    let basic = cover_path(root, album_id, track_id);
    basic.is_file().then_some(basic)
}

/// Move per-track covers onto the shared album file and delete the copies.
/// Idempotent. Tracks with no album id are left alone.
pub fn share_existing_covers(root: &Path, lib: &DownloadLibrary) {
    let mut groups: BTreeMap<&str, Vec<&DownloadEntry>> = BTreeMap::new();
    for entry in lib.tracks.values() {
        if let Some(album) = entry.album_id.as_deref().filter(|s| !s.is_empty()) {
            groups.entry(album).or_default().push(entry);
        }
    }
    for (album, tracks) in groups {
        let dir = root.join("albums").join(sanitize_id(album));
        adopt_cover(&dir, "cover-hd.jpg", root, &tracks);
        adopt_cover(&dir, "cover.jpg", root, &tracks);
        let hd = dir.join("cover-hd.jpg").is_file();
        let basic = dir.join("cover.jpg").is_file();
        if hd {
            let _ = std::fs::remove_file(dir.join("cover.jpg"));
        }
        if !hd && !basic {
            continue;
        }
        for track in tracks {
            let track_dir = track_dir(root, &track.id);
            if hd {
                let _ = std::fs::remove_file(track_dir.join("cover-hd.jpg"));
            }
            let _ = std::fs::remove_file(track_dir.join("cover.jpg"));
        }
    }
}

/// First existing per-track file becomes the album file. Later copies are
/// deleted by the caller once the destination is in place.
fn adopt_cover(dir: &Path, name: &str, root: &Path, tracks: &[&DownloadEntry]) {
    let dest = dir.join(name);
    if dest.is_file() {
        return;
    }
    for track in tracks {
        let src = track_dir(root, &track.id).join(name);
        if !src.is_file() {
            continue;
        }
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        if std::fs::rename(&src, &dest).is_ok() {
            return;
        }
        if std::fs::copy(&src, &dest).is_ok() {
            let _ = std::fs::remove_file(&src);
            return;
        }
    }
}

pub fn lyrics_path(root: &Path, id: &str) -> PathBuf {
    track_dir(root, id).join("lyrics.json")
}

fn track_dir(root: &Path, id: &str) -> PathBuf {
    root.join("tracks").join(sanitize_id(id))
}

/// Pure half of [`Downloads::offline_detail`], kept separate so missing
/// tracks / library-id mapping can be tested without disk state.
fn offline_detail_from(
    root: &Path,
    lib: &DownloadLibrary,
    snapshot: &PlaylistDetail,
) -> PlaylistDetail {
    let mut detail = snapshot.clone();
    detail.offline = true;
    detail.playlist.track_count = Some(snapshot.tracks.len() as u32);
    for track in &mut detail.tracks {
        if track.unavailable {
            track.artwork = None;
            continue;
        }
        match lookup(lib, &track.id) {
            Some(entry) if audio_path(root, &entry.id).is_file() => {
                // Library ids (`i.*`) resolve to the catalog id the audio
                // was saved under; play that id so the offline route hits.
                track.id = entry.id.clone();
                track.artwork =
                    existing_cover(root, entry.album_id.as_deref(), &entry.id).map(|cover| {
                        Artwork {
                            url: cover.display().to_string(),
                            width: None,
                            height: None,
                        }
                    });
            }
            _ => {
                track.unavailable = true;
                track.artwork = None;
            }
        }
    }
    detail
}

pub fn lookup<'a>(lib: &'a DownloadLibrary, id: &str) -> Option<&'a DownloadEntry> {
    if let Some(entry) = lib.tracks.get(id) {
        return Some(entry);
    }
    lib.tracks
        .values()
        .find(|e| e.library_id.as_deref() == Some(id))
}

pub fn load_library(root: &Path) -> DownloadLibrary {
    let path = root.join("library.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return DownloadLibrary::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_library(root: &Path, lib: &DownloadLibrary) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let raw = serde_json::to_vec_pretty(lib).map_err(|e| e.to_string())?;
    write_atomic(&root.join("library.json"), &raw)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let staging = path.with_extension("part");
    std::fs::write(&staging, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&staging, path).map_err(|e| {
        let _ = std::fs::remove_file(&staging);
        e.to_string()
    })
}

/// Metadata fields pulled from a catalog `songs` payload.
pub fn entry_from_song(
    id: String,
    library_id: Option<String>,
    v: &serde_json::Value,
) -> DownloadEntry {
    let attrs = v
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .and_then(|i| i.get("attributes"));
    let text = |key: &str| {
        attrs
            .and_then(|a| a.get(key))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string()
    };
    let album_id = v
        .pointer("/data/0/relationships/albums/data/0/id")
        .and_then(|s| s.as_str())
        .map(str::to_string);
    DownloadEntry {
        title: {
            let name = text("name");
            if name.is_empty() {
                id.clone()
            } else {
                name
            }
        },
        artist: text("artistName"),
        album: text("albumName"),
        album_id,
        duration_ms: attrs
            .and_then(|a| a.get("durationInMillis"))
            .and_then(|d| d.as_u64())
            .unwrap_or(0),
        id,
        library_id,
    }
}

pub fn artwork_template(v: &serde_json::Value) -> Option<String> {
    v.pointer("/data/0/attributes/artwork/url")
        .and_then(|s| s.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

/// Size of a saved cover. Big enough for the immersive/fullscreen cover
/// on a HiDPI screen; the file is what offline playback paints.
pub const COVER_PX: u32 = 1200;

/// Apple artwork template → a concrete fullscreen-sized JPEG URL.
pub fn cover_url(template: &str) -> Option<String> {
    let mut template = template.trim().to_string();
    if template.is_empty() {
        return None;
    }
    if let Some(rest) = template.strip_prefix("//") {
        template = format!("https://{rest}");
    }
    if !(template.starts_with("http://") || template.starts_with("https://")) {
        return None;
    }
    let size = COVER_PX.to_string();
    Some(
        template
            .replace("{w}", &size)
            .replace("{h}", &size)
            .replace("{c}", "bb")
            .replace("{f}", "jpg")
            .replace("{q}", "60"),
    )
}

/// True when the saved cover is smaller than [`COVER_PX`], missing, or not
/// a readable JPEG — i.e. the catalog still can replace it. An existing
/// upgraded file is accepted as-is: if the catalog had no larger source,
/// retrying on every launch would not help.
pub fn cover_needs_upgrade(root: &Path, album_id: Option<&str>, id: &str) -> bool {
    if cover_hd_path(root, album_id, id).is_file() {
        return false;
    }
    match std::fs::read(cover_path(root, album_id, id)) {
        Ok(bytes) => jpeg_size(&bytes).is_none_or(|(w, h)| w < COVER_PX || h < COVER_PX),
        Err(_) => true,
    }
}

/// Width × height from a JPEG start-of-frame header. Header-only scan;
/// pixels are never decoded.
pub fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        // Fill bytes can precede a marker.
        let mut m = i + 1;
        while bytes.get(m) == Some(&0xFF) {
            m += 1;
        }
        let marker = *bytes.get(m)?;
        i = m + 1;
        if marker == 0xD9 {
            return None;
        }
        // Standalone markers carry no length field.
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        let len = u16::from_be_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]) as usize;
        if len < 2 || i.checked_add(len)? > bytes.len() {
            return None;
        }
        // SOF0–SOF15, minus DHT (C4), JPG (C8) and DAC (CC).
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let seg = bytes.get(i + 2..i + len)?;
            let height = u16::from_be_bytes([*seg.get(1)?, *seg.get(2)?]);
            let width = u16::from_be_bytes([*seg.get(3)?, *seg.get(4)?]);
            return (width > 0 && height > 0).then_some((u32::from(width), u32::from(height)));
        }
        i += len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Component;

    #[test]
    fn sanitize_drops_path_separators() {
        assert_eq!(sanitize_id("../etc/passwd"), "etcpasswd");
        assert_eq!(sanitize_id(".."), "track");
        assert_eq!(sanitize_id("i.abc_1"), "i.abc_1");
        let root = Path::new("/tmp/sonora-dl");
        let path = audio_path(root, "../etc/passwd");
        assert_eq!(
            path,
            root.join("tracks").join("etcpasswd").join("audio.m4a")
        );
        assert!(path.starts_with(root));
        assert!(!path.components().any(|c| matches!(c, Component::ParentDir)));
    }

    #[test]
    fn cover_url_requests_a_fullscreen_sized_still() {
        let url = cover_url("https://x/{w}x{h}{c}.{f}?q={q}").unwrap();
        assert_eq!(url, "https://x/1200x1200bb.jpg?q=60");
    }

    /// Minimal JPEG header: SOI, an APP0 segment, then a SOF marker with
    /// the given dimensions. Enough for the header-only size scan.
    fn jpeg_header(marker: u8, width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8];
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
        bytes.extend_from_slice(&[0xFF, marker, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        bytes
    }

    #[test]
    fn jpeg_size_reads_the_frame_header() {
        assert_eq!(jpeg_size(&jpeg_header(0xC0, 600, 600)), Some((600, 600)));
        // Progressive JPEGs use SOF2; both are valid frames.
        assert_eq!(jpeg_size(&jpeg_header(0xC2, 1200, 900)), Some((1200, 900)));
        assert_eq!(jpeg_size(b"not a jpeg"), None);
    }

    #[test]
    fn small_covers_are_upgraded_and_hd_wins() {
        let dir = std::env::temp_dir().join(format!("sonora-cover-hd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tracks").join("123")).unwrap();
        // No cover at all: worth fetching one.
        assert!(cover_needs_upgrade(&dir, None, "123"));
        // The old 600px download: still needs the upgrade.
        std::fs::write(cover_path(&dir, None, "123"), jpeg_header(0xC0, 600, 600)).unwrap();
        assert!(cover_needs_upgrade(&dir, None, "123"));
        assert_eq!(
            existing_cover(&dir, None, "123"),
            Some(cover_path(&dir, None, "123"))
        );
        // Once the upgraded file lands, it is preferred and no longer
        // flagged.
        std::fs::write(
            cover_hd_path(&dir, None, "123"),
            jpeg_header(0xC0, 1200, 1200),
        )
        .unwrap();
        assert!(!cover_needs_upgrade(&dir, None, "123"));
        assert_eq!(
            existing_cover(&dir, None, "123"),
            Some(cover_hd_path(&dir, None, "123"))
        );
        // A catalog whose best still is 600px is accepted after one
        // attempt instead of retrying on every launch.
        std::fs::write(
            cover_hd_path(&dir, None, "123"),
            jpeg_header(0xC0, 600, 600),
        )
        .unwrap();
        assert!(!cover_needs_upgrade(&dir, None, "123"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_round_trip() {
        let dir = std::env::temp_dir().join(format!("sonora-dl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let entry = DownloadEntry {
            id: "123".into(),
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            album_id: Some("a1".into()),
            duration_ms: 1000,
            library_id: Some("i.abc".into()),
        };
        let mut lib = DownloadLibrary::default();
        lib.tracks.insert(entry.id.clone(), entry.clone());
        save_library(&dir, &lib).unwrap();
        let loaded = load_library(&dir);
        assert_eq!(loaded, lib);
        assert_eq!(lookup(&loaded, "i.abc").map(|e| e.id.as_str()), Some("123"));
        assert_eq!(
            lookup(&loaded, "123").map(|e| e.title.as_str()),
            Some("Song")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_library_without_playlists_still_loads() {
        let dir = std::env::temp_dir().join(format!("sonora-dl-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("library.json"), r#"{"tracks":{}}"#).unwrap();
        let lib = load_library(&dir);
        assert!(lib.tracks.is_empty());
        assert!(lib.playlists.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_detail_keeps_order_and_marks_missing_tracks() {
        use apple_music_core::models::{Playlist, Track};

        let dir = std::env::temp_dir().join(format!("sonora-dl-offline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_atomic(&audio_path(&dir, "123"), b"audio").unwrap();
        let cover = cover_path(&dir, None, "123");
        write_atomic(&cover, b"jpeg").unwrap();

        let mut lib = DownloadLibrary::default();
        lib.tracks.insert(
            "123".into(),
            DownloadEntry {
                id: "123".into(),
                title: "Song".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                album_id: None,
                duration_ms: 1000,
                library_id: Some("i.abc".into()),
            },
        );
        let snapshot = PlaylistDetail {
            playlist: Playlist {
                id: "p.test".into(),
                name: "Saved".into(),
                track_count: Some(2),
                ..Playlist::default()
            },
            tracks: vec![
                Track {
                    id: "i.abc".into(),
                    title: "Song".into(),
                    ..Track::default()
                },
                Track {
                    id: "456".into(),
                    title: "Gone".into(),
                    ..Track::default()
                },
            ],
            offline: false,
        };

        let detail = offline_detail_from(&dir, &lib, &snapshot);
        assert!(detail.offline);
        assert_eq!(detail.playlist.track_count, Some(2));
        assert_eq!(detail.tracks.len(), 2);
        assert_eq!(detail.tracks[0].id, "123");
        assert!(!detail.tracks[0].unavailable);
        let cover_url = cover.display().to_string();
        assert_eq!(
            detail.tracks[0].artwork.as_ref().map(|a| a.url.as_str()),
            Some(cover_url.as_str())
        );
        assert_eq!(detail.tracks[1].id, "456");
        assert!(detail.tracks[1].unavailable);
        assert!(detail.tracks[1].artwork.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_playlist_survives_reload() {
        use apple_music_core::models::{Playlist, PlaylistDetail};

        let dir = std::env::temp_dir().join(format!("sonora-dl-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Downloads::new();
        store.set_root(dir.clone());
        let detail = PlaylistDetail {
            playlist: Playlist {
                id: "p.saved".into(),
                name: "Saved mix".into(),
                ..Playlist::default()
            },
            tracks: Vec::new(),
            offline: true,
        };
        store.save_playlist(&detail).unwrap();
        let stored = store.playlist("p.saved").unwrap();
        assert_eq!(stored.playlist.name, "Saved mix");
        assert!(!stored.offline, "snapshots are stored in live form");
        let list = store.offline_playlists();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].track_count, Some(0));
        let reloaded = load_library(&dir);
        assert_eq!(reloaded.playlists.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn album_tracks_share_one_cover_file() {
        let dir = std::env::temp_dir().join(format!("sonora-dl-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut lib = DownloadLibrary::default();
        for id in ["t1", "t2"] {
            lib.tracks.insert(
                id.into(),
                DownloadEntry {
                    id: id.into(),
                    title: id.into(),
                    artist: "A".into(),
                    album: "Al".into(),
                    album_id: Some("alb".into()),
                    duration_ms: 1,
                    library_id: None,
                },
            );
            write_atomic(&track_dir(&dir, id).join("cover-hd.jpg"), b"same-jpeg").unwrap();
        }
        lib.tracks.insert(
            "solo".into(),
            DownloadEntry {
                id: "solo".into(),
                title: "Solo".into(),
                artist: "A".into(),
                album: String::new(),
                album_id: None,
                duration_ms: 1,
                library_id: None,
            },
        );
        write_atomic(&cover_path(&dir, None, "solo"), b"solo").unwrap();

        share_existing_covers(&dir, &lib);
        let shared = existing_cover(&dir, Some("alb"), "t1").unwrap();
        assert_eq!(
            existing_cover(&dir, Some("alb"), "t2").as_ref(),
            Some(&shared)
        );
        assert_eq!(
            shared.file_name().and_then(|n| n.to_str()),
            Some("cover-hd.jpg")
        );
        assert_eq!(
            shared
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("alb")
        );
        assert_eq!(std::fs::read(&shared).unwrap(), b"same-jpeg");
        assert!(!track_dir(&dir, "t1").join("cover-hd.jpg").exists());
        assert!(!track_dir(&dir, "t2").join("cover-hd.jpg").exists());
        assert_eq!(
            existing_cover(&dir, None, "solo").unwrap(),
            cover_path(&dir, None, "solo")
        );
        share_existing_covers(&dir, &lib);
        assert_eq!(existing_cover(&dir, Some("alb"), "t1").unwrap(), shared);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
