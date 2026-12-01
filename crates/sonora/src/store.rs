//! UI settings + session persistence — native JSON in the config dir
//! (the old web UI kept these in `localStorage`, which cannot migrate
//! across toolkits; a fresh start at upgrade was an accepted gap).

use std::path::PathBuf;

use apple_music_core::playback::QueueItem;
use serde::{Deserialize, Serialize};

use crate::app::Settings;
use crate::player::MirrorEntry;

pub fn settings_path() -> Option<PathBuf> {
    shell::paths::app_config_dir().map(|d| d.join("ui-settings.json"))
}

/// Load persisted settings, falling back to defaults on a missing or
/// corrupt file.
pub fn load() -> Settings {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Write settings to disk; returns `true` when the file changed.
pub fn save_if_changed(settings: &Settings, last_saved: &mut Option<String>) -> bool {
    let Ok(json) = serde_json::to_string(settings) else {
        return false;
    };
    if last_saved.as_ref() == Some(&json) {
        return false;
    }
    let Some(path) = settings_path() else {
        return false;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&path, &json).is_ok() {
        *last_saved = Some(json);
        true
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Session (queue + position) — old `sonora-queue-v1` localStorage store.
// ---------------------------------------------------------------------------

/// Persisted queue cap (old `QUEUE_STORE_MAX`).
pub const SESSION_MAX: usize = 300;

/// One persisted queue entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub radio: bool,
    #[serde(default)]
    pub art: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
}

impl From<&MirrorEntry> for SessionEntry {
    fn from(e: &MirrorEntry) -> Self {
        Self {
            id: e.item.id.clone(),
            kind: e.item.kind.clone(),
            title: e.item.title.clone(),
            artist: e.item.artist.clone(),
            radio: e.radio,
            art: e.art.clone(),
            duration_ms: e.duration_ms,
            album: e.album.clone(),
            genres: e.genres.clone(),
        }
    }
}

impl SessionEntry {
    pub fn into_mirror(self) -> MirrorEntry {
        MirrorEntry {
            item: QueueItem {
                id: self.id,
                kind: self.kind,
                title: self.title,
                artist: self.artist,
            },
            radio: self.radio,
            art: self.art,
            duration_ms: self.duration_ms,
            album: self.album,
            genres: self.genres,
            jam_uid: 0,
            added_by: String::new(),
            added_by_id: String::new(),
        }
    }
}

/// Persisted session: the queue mirror + listening position, restored
/// paused on the next launch (never auto-plays).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub v: u32,
    /// Old `queueIndex`; `-1` when nothing was current.
    #[serde(default)]
    pub queue_index: i64,
    #[serde(default)]
    pub queue: Vec<SessionEntry>,
    /// Silent restores resume near here (live player reports win when
    /// present).
    #[serde(default)]
    pub position_ms: u64,
}

pub fn session_path() -> Option<PathBuf> {
    shell::paths::app_config_dir().map(|d| d.join("ui-session.json"))
}

/// Load the persisted session, `None` on a missing or corrupt file.
pub fn load_session() -> Option<Session> {
    let text = std::fs::read_to_string(session_path()?).ok()?;
    let session: Session = serde_json::from_str(&text).ok()?;
    (session.v == 1).then_some(session)
}

pub fn save_session(session: &Session) {
    let Ok(json) = serde_json::to_string(session) else {
        return;
    };
    let Some(path) = session_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, json);
}

// ---------------------------------------------------------------------------
// Recently played (tray quick-switch menus).
// ---------------------------------------------------------------------------

/// How many songs/playlists the tray menus show (and we remember).
pub const RECENT_MAX: usize = 6;

/// A playlist offered in the tray's "Recent playlists" submenu. Only the
/// id and display name are stored: playback re-fetches the track list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RecentPlaylist {
    pub id: String,
    pub name: String,
}

/// Persisted quick-switch history. Songs reuse [`SessionEntry`] so a
/// replay can rebuild a `MirrorEntry` without any network metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recent {
    pub v: u32,
    #[serde(default)]
    pub songs: Vec<SessionEntry>,
    #[serde(default)]
    pub playlists: Vec<RecentPlaylist>,
}

impl Default for Recent {
    fn default() -> Self {
        Self {
            v: 1,
            songs: Vec::new(),
            playlists: Vec::new(),
        }
    }
}

pub fn recent_path() -> Option<PathBuf> {
    shell::paths::app_config_dir().map(|d| d.join("ui-recent.json"))
}

/// Load the quick-switch history, falling back to empty on a missing or
/// corrupt file (same policy as settings/session).
pub fn load_recent() -> Recent {
    let Some(text) = recent_path().and_then(|p| std::fs::read_to_string(p).ok()) else {
        return Recent::default();
    };
    match serde_json::from_str::<Recent>(&text) {
        Ok(recent) if recent.v == 1 => recent,
        _ => Recent::default(),
    }
}

pub fn save_recent(recent: &Recent) {
    let Ok(json) = serde_json::to_string(recent) else {
        return;
    };
    let Some(path) = recent_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, json);
}

/// Move an id to the front of a capped MRU list. Returns `true` only when
/// the order actually changed, so callers can avoid a needless disk write.
fn push_unique<T, F>(list: &mut Vec<T>, item: T, id: F, cap: usize) -> bool
where
    F: Fn(&T) -> &str,
{
    let before: Vec<String> = list.iter().map(|x| id(x).to_owned()).collect();
    let key = id(&item).to_owned();
    list.retain(|x| id(x) != key);
    list.insert(0, item);
    list.truncate(cap);
    let after: Vec<String> = list.iter().map(|x| id(x).to_owned()).collect();
    before != after
}

/// Remember a played track. Returns `true` if the file should be saved.
pub fn push_recent_song(recent: &mut Recent, song: SessionEntry) -> bool {
    if song.id.is_empty() {
        return false;
    }
    push_unique(&mut recent.songs, song, |e| &e.id, RECENT_MAX)
}

/// Remember a playlist the user started playing. Returns `true` if the
/// file should be saved.
pub fn push_recent_playlist(recent: &mut Recent, playlist: RecentPlaylist) -> bool {
    if playlist.id.is_empty() {
        return false;
    }
    push_unique(&mut recent.playlists, playlist, |p| &p.id, RECENT_MAX)
}

// ---------------------------------------------------------------------------
// Search history: songs played from search results.
// `Query` stays so files from older builds still parse. Those rows are
// dropped on load and are not shown.
// ---------------------------------------------------------------------------

/// How many played search results the search field remembers.
pub const SEARCH_HISTORY_MAX: usize = 20;

/// One row in the search field's recent list. A query and a played song
/// stay distinct even when the title matches the text that was searched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SearchHistoryItem {
    Query {
        term: String,
    },
    Played {
        id: String,
        title: String,
        #[serde(default)]
        artist: String,
        #[serde(default)]
        album: String,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        art: Option<String>,
        /// Kept so a replay carries the same radio affinity as the
        /// original search row. Not drawn in the popup.
        #[serde(default)]
        genres: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct SearchHistoryFile {
    v: u32,
    #[serde(default)]
    items: Vec<SearchHistoryItem>,
}

pub fn search_history_path() -> Option<PathBuf> {
    shell::paths::app_config_dir().map(|d| d.join("ui-search-history.json"))
}

/// Load search history, empty on a missing or corrupt file.
pub fn load_search_history() -> Vec<SearchHistoryItem> {
    let Some(text) = search_history_path().and_then(|p| std::fs::read_to_string(p).ok()) else {
        return Vec::new();
    };
    match serde_json::from_str::<SearchHistoryFile>(&text) {
        Ok(file) if file.v == 1 => file
            .items
            .into_iter()
            .filter(|item| match item {
                SearchHistoryItem::Played { id, .. } => !id.is_empty(),
                SearchHistoryItem::Query { .. } => false,
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub fn save_search_history(items: &[SearchHistoryItem]) {
    let Ok(json) = serde_json::to_string(&SearchHistoryFile {
        v: 1,
        items: items.to_vec(),
    }) else {
        return;
    };
    let Some(path) = search_history_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, json);
}

/// Identity for dedupe: queries compare trimmed and case-insensitive;
/// played songs compare by catalog id.
pub fn search_history_key(item: &SearchHistoryItem) -> String {
    match item {
        SearchHistoryItem::Query { term } => format!("q:{}", term.trim().to_lowercase()),
        SearchHistoryItem::Played { id, .. } => format!("p:{id}"),
    }
}

/// Move `item` to the front of a capped list. Returns `true` when the
/// order changed. Blank queries and songs with no id are ignored.
pub fn push_search_history(items: &mut Vec<SearchHistoryItem>, item: SearchHistoryItem) -> bool {
    let key = search_history_key(&item);
    if key == "q:" || key == "p:" {
        return false;
    }
    let before: Vec<String> = items.iter().map(search_history_key).collect();
    items.retain(|existing| search_history_key(existing) != key);
    items.insert(0, item);
    items.truncate(SEARCH_HISTORY_MAX);
    let after: Vec<String> = items.iter().map(search_history_key).collect();
    before != after
}

/// Drop the entry with `key`. Returns `true` when something was removed.
pub fn remove_search_history(items: &mut Vec<SearchHistoryItem>, key: &str) -> bool {
    let before = items.len();
    items.retain(|item| search_history_key(item) != key);
    items.len() != before
}

/// History rows matching `needle`. An empty needle is the full list.
/// Queries match their text; played songs match title, artist, or album.
pub fn search_history_matches<'a>(
    items: &'a [SearchHistoryItem],
    needle: &str,
) -> Vec<&'a SearchHistoryItem> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return items.iter().collect();
    }
    items
        .iter()
        .filter(|item| match item {
            SearchHistoryItem::Query { term } => term.to_lowercase().contains(&needle),
            SearchHistoryItem::Played {
                title,
                artist,
                album,
                ..
            } => {
                title.to_lowercase().contains(&needle)
                    || artist.to_lowercase().contains(&needle)
                    || album.to_lowercase().contains(&needle)
            }
        })
        .collect()
}

impl SearchHistoryItem {
    /// A played result, ready to queue. Queries have nothing to play.
    pub fn played_mirror(&self) -> Option<MirrorEntry> {
        let Self::Played {
            id,
            title,
            artist,
            album,
            duration_ms,
            art,
            genres,
        } = self
        else {
            return None;
        };
        if id.is_empty() {
            return None;
        }
        Some(MirrorEntry {
            item: QueueItem {
                id: id.clone(),
                kind: "song".to_owned(),
                title: (!title.is_empty()).then(|| title.clone()),
                artist: (!artist.is_empty()).then(|| artist.clone()),
            },
            radio: false,
            art: art.clone(),
            duration_ms: *duration_ms,
            album: (!album.is_empty()).then(|| album.clone()),
            genres: genres.clone(),
            jam_uid: 0,
            added_by: String::new(),
            added_by_id: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> SessionEntry {
        SessionEntry {
            id: id.to_owned(),
            kind: "song".to_owned(),
            title: Some(id.to_owned()),
            artist: None,
            radio: false,
            art: None,
            duration_ms: None,
            album: None,
            genres: Vec::new(),
        }
    }

    #[test]
    fn recent_songs_are_moved_to_front_and_capped() {
        let mut recent = Recent::default();
        for i in 0..RECENT_MAX + 2 {
            assert!(push_recent_song(&mut recent, song(&format!("i.{i}"))));
        }
        assert_eq!(recent.songs.len(), RECENT_MAX);
        assert_eq!(recent.songs[0].id, format!("i.{}", RECENT_MAX + 1));
        assert!(recent.songs.iter().all(|s| s.id.starts_with("i.")));
    }

    #[test]
    fn replaying_a_recent_song_does_not_duplicate_it() {
        let mut recent = Recent::default();
        assert!(push_recent_song(&mut recent, song("i.1")));
        assert!(push_recent_song(&mut recent, song("i.2")));
        assert!(push_recent_song(&mut recent, song("i.1")));
        let ids: Vec<_> = recent.songs.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["i.1", "i.2"]);
        // Already at the front: no order change, no disk write.
        assert!(!push_recent_song(&mut recent, song("i.1")));
    }

    #[test]
    fn recent_playlists_dedupe_by_id() {
        let mut recent = Recent::default();
        let a = RecentPlaylist {
            id: "p.1".to_owned(),
            name: "A".to_owned(),
        };
        let b = RecentPlaylist {
            id: "p.2".to_owned(),
            name: "B".to_owned(),
        };
        assert!(push_recent_playlist(&mut recent, a.clone()));
        assert!(push_recent_playlist(&mut recent, b));
        assert!(push_recent_playlist(&mut recent, a));
        assert_eq!(recent.playlists.len(), 2);
        assert_eq!(recent.playlists[0].name, "A");
    }

    fn query(term: &str) -> SearchHistoryItem {
        SearchHistoryItem::Query {
            term: term.to_owned(),
        }
    }

    fn played(id: &str, title: &str, artist: &str, album: &str) -> SearchHistoryItem {
        SearchHistoryItem::Played {
            id: id.to_owned(),
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            duration_ms: Some(180_000),
            art: None,
            genres: vec!["R&B".to_owned()],
        }
    }

    #[test]
    fn search_history_keeps_queries_beside_played_songs() {
        let mut items = Vec::new();
        assert!(!push_search_history(&mut items, query("   ")));
        assert!(push_search_history(&mut items, query("Blond")));
        assert!(push_search_history(
            &mut items,
            played("s1", "Nights", "Frank Ocean", "Blonde")
        ));
        // Same words, different kind: both stay.
        assert!(push_search_history(&mut items, query("Nights")));
        assert_eq!(items.len(), 3);
        // Case-insensitive query dedupe, newest casing wins and moves front.
        assert!(push_search_history(&mut items, query("blond")));
        assert_eq!(items.len(), 3);
        match &items[0] {
            SearchHistoryItem::Query { term } => assert_eq!(term, "blond"),
            other => panic!("query should lead, got {other:?}"),
        }
        assert!(!push_search_history(&mut items, query("blond")));
        assert!(matches!(&items[1], SearchHistoryItem::Query { term } if term == "Nights"));
        assert!(matches!(&items[2], SearchHistoryItem::Played { id, .. } if id == "s1"));
    }

    #[test]
    fn search_history_is_capped_and_filterable() {
        let mut items = Vec::new();
        for i in 0..SEARCH_HISTORY_MAX + 3 {
            assert!(push_search_history(&mut items, query(&format!("q{i}"))));
        }
        assert_eq!(items.len(), SEARCH_HISTORY_MAX);
        match &items[0] {
            SearchHistoryItem::Query { term } => {
                assert_eq!(term, &format!("q{}", SEARCH_HISTORY_MAX + 2))
            }
            other => panic!("newest query should lead, got {other:?}"),
        }
        let items = vec![
            query("Frank Ocean"),
            played("s1", "Nights", "Frank Ocean", "Blonde"),
        ];
        assert_eq!(search_history_matches(&items, "").len(), 2);
        assert_eq!(search_history_matches(&items, "   ").len(), 2);
        assert_eq!(search_history_matches(&items, "blonde").len(), 1);
        assert_eq!(search_history_matches(&items, "FRANK").len(), 2);
        assert!(search_history_matches(&items, "nope").is_empty());
        let key = search_history_key(&items[1]);
        let mut items = items;
        assert!(remove_search_history(&mut items, &key));
        assert_eq!(items.len(), 1);
        assert!(!remove_search_history(&mut items, &key));
    }

    #[test]
    fn played_search_history_rebuilds_a_queue_row() {
        let item = played("s1", "Nights", "Frank Ocean", "Blonde");
        let entry = item.played_mirror().expect("played row");
        assert_eq!(entry.item.id, "s1");
        assert_eq!(entry.item.kind, "song");
        assert_eq!(entry.item.title.as_deref(), Some("Nights"));
        assert_eq!(entry.album.as_deref(), Some("Blonde"));
        assert_eq!(entry.duration_ms, Some(180_000));
        assert_eq!(entry.genres, ["R&B"]);
        assert!(query("Nights").played_mirror().is_none());
        assert!(played("", "Nights", "", "").played_mirror().is_none());
    }
}
