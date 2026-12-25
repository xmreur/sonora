//! Application state and the persistent chrome (sidebar, top bar, player bar).

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use apple_music_core::models::{
    AlbumDetail, ArtistDetail, Playlist, PlaylistDetail, SearchResults,
};
use egui::{vec2, Align2, CornerRadius, Margin, Pos2, Rect, RichText, Sense, Stroke};

use crate::artwork;
use crate::backend::{Backend, Pending};
use crate::fonts;
use crate::icons;
use crate::player::{MirrorEntry, PlayerUi, QueueOrigin};
use crate::theme::c;
use crate::widgets;

/// Sidebar footer build tag.
pub const BUILD: &str = concat!("build ", env!("CARGO_PKG_VERSION"));

const ACTIVITY_CAP: usize = 120;
/// Which screen the content area shows. Detail pages carry their id, so
/// re-clicking the same card is a no-op and `history` restores the page.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum View {
    Browse,
    Search,
    Playlists,
    Lyrics,
    Settings,
    Album(String),
    Artist(String),
    Playlist(String),
    Downloads,
    Files,
}

impl View {
    /// Top-level pages the sidebar can highlight (`true` for them only).
    pub fn is_root(&self) -> bool {
        matches!(
            self,
            Self::Browse
                | Self::Playlists
                | Self::Downloads
                | Self::Files
                | Self::Lyrics
                | Self::Settings
        )
    }
}

// ---------------------------------------------------------------------------
// Settings — the old `aml-settings` localStorage object as native JSON in
// the config dir (old localStorage values do not migrate; accepted gap).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FsLayout {
    Vertical,
    Horizontal,
}

impl FsLayout {
    pub fn label(self) -> &'static str {
        match self {
            Self::Vertical => "vertical",
            Self::Horizontal => "horizontal",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImLayout {
    Split,
    Overlay,
}

impl ImLayout {
    pub fn label(self) -> &'static str {
        match self {
            Self::Split => "split (cover + lyrics)",
            Self::Overlay => "overlay (lyrics over background)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImBg {
    Flow,
    Static,
    Motion,
    Dynamic,
    Gradient,
    /// Motion artwork fills the left of the fullscreen view and feathers into
    /// the Kawarp/gradient background; lyrics sit on the right.
    DynamicBlended,
}

impl ImBg {
    pub fn label(self) -> &'static str {
        match self {
            Self::Flow => "immersive (old)",
            Self::Static => "blurred still cover",
            Self::Motion => "animated cover",
            Self::Dynamic => "immersive",
            Self::Gradient => "colors only",
            Self::DynamicBlended => "dynamic blended",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImCover {
    Animated,
    Still,
    Hidden,
}

impl ImCover {
    pub fn label(self) -> &'static str {
        match self {
            Self::Animated => "animated",
            Self::Still => "still",
            Self::Hidden => "hidden",
        }
    }
}

fn default_check_updates() -> bool {
    true
}

fn default_tray_icon() -> bool {
    true
}

fn default_kawarp_speed() -> f32 {
    crate::kawarp::DEFAULT_SPEED
}

fn default_kawarp_follow() -> bool {
    true
}

/// One rebindable shortcut. `keys` holds `egui::Key::name()` strings, so an
/// unknown name in an old settings file simply never matches. Multiple keys
/// are defaults only; capturing a new shortcut replaces them with one.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Binding {
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub command: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
}

impl Binding {
    fn new(key: egui::Key, m: egui::Modifiers) -> Self {
        let key = key.name().to_string();
        Self {
            // `?` already carries its shift on most layouts; keeping the
            // modifier would make the same shortcut fail on others.
            shift: m.shift && !shift_is_symbol(&key),
            command: m.command,
            alt: m.alt,
            keys: vec![key],
        }
    }

    pub(crate) fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.command {
            parts.push(
                if cfg!(target_os = "macos") {
                    "Cmd"
                } else {
                    "Ctrl"
                }
                .to_string(),
            );
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        parts.push(
            self.keys
                .iter()
                .map(|k| key_label(k))
                .collect::<Vec<_>>()
                .join(" / "),
        );
        parts.join(" + ")
    }
}

fn key_label(key: &str) -> &str {
    match key {
        "Left" => "←",
        "Right" => "→",
        "Up" => "↑",
        "Down" => "↓",
        _ => egui::Key::from_name(key)
            .map(|k| k.symbol_or_name())
            .unwrap_or(key),
    }
}

/// Punctuation whose logical key already encodes the shifted character.
fn shift_is_symbol(key: &str) -> bool {
    matches!(
        key,
        "Questionmark"
            | "Exclamationmark"
            | "Colon"
            | "Plus"
            | "Pipe"
            | "OpenCurlyBracket"
            | "CloseCurlyBracket"
    )
}

/// A command the user can bind to a key combination.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Action {
    PlayPause,
    Previous,
    Next,
    SeekBack,
    SeekForward,
    VolumeUp,
    VolumeDown,
    Mute,
    Shuffle,
    Repeat,
    Search,
    ViewBrowse,
    ViewPlaylists,
    ViewDownloads,
    ViewFiles,
    ViewLyrics,
    ViewSettings,
    Back,
    Queue,
    Fullscreen,
    Help,
    Close,
}

impl Action {
    pub(crate) const ALL: [Self; 22] = [
        Self::PlayPause,
        Self::Previous,
        Self::Next,
        Self::SeekBack,
        Self::SeekForward,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::Mute,
        Self::Shuffle,
        Self::Repeat,
        Self::Search,
        Self::ViewBrowse,
        Self::ViewPlaylists,
        Self::ViewDownloads,
        Self::ViewFiles,
        Self::ViewLyrics,
        Self::ViewSettings,
        Self::Back,
        Self::Queue,
        Self::Fullscreen,
        Self::Help,
        Self::Close,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::PlayPause => "Play / pause",
            Self::Previous => "Previous track",
            Self::Next => "Next track",
            Self::SeekBack => "Seek back 10 s",
            Self::SeekForward => "Seek forward 10 s",
            Self::VolumeUp => "Volume up 5%",
            Self::VolumeDown => "Volume down 5%",
            Self::Mute => "Mute / unmute",
            Self::Shuffle => "Toggle shuffle",
            Self::Repeat => "Cycle repeat mode",
            Self::Search => "Focus search",
            Self::ViewBrowse => "Go to Browse",
            Self::ViewPlaylists => "Go to Playlists",
            Self::ViewDownloads => "Go to Downloads",
            Self::ViewFiles => "Go to Files",
            Self::ViewLyrics => "Go to Lyrics",
            Self::ViewSettings => "Go to Settings",
            Self::Back => "Back",
            Self::Queue => "Toggle queue",
            Self::Fullscreen => "Toggle fullscreen",
            Self::Help => "Keyboard shortcuts",
            Self::Close => "Close topmost layer",
        }
    }
}

pub type KeyBindings = BTreeMap<Action, Binding>;

fn default_binding(action: Action) -> Binding {
    let b = |keys: &[egui::Key], command: bool, shift: bool, alt: bool| Binding {
        keys: keys.iter().map(|k| k.name().to_string()).collect(),
        command,
        shift,
        alt,
    };
    match action {
        Action::PlayPause => b(&[egui::Key::Space], false, false, false),
        Action::Previous => b(&[egui::Key::ArrowLeft], true, false, false),
        Action::Next => b(&[egui::Key::ArrowRight], true, false, false),
        Action::SeekBack => b(&[egui::Key::ArrowLeft], false, true, false),
        Action::SeekForward => b(&[egui::Key::ArrowRight], false, true, false),
        Action::VolumeUp => b(&[egui::Key::ArrowUp], false, false, false),
        Action::VolumeDown => b(&[egui::Key::ArrowDown], false, false, false),
        Action::Mute => b(&[egui::Key::M], false, false, false),
        Action::Shuffle => b(&[egui::Key::S], false, false, false),
        Action::Repeat => b(&[egui::Key::R], false, false, false),
        Action::Search => b(&[egui::Key::Slash], false, false, false),
        Action::ViewBrowse => b(&[egui::Key::Num1], true, false, false),
        Action::ViewPlaylists => b(&[egui::Key::Num2], true, false, false),
        Action::ViewDownloads => b(&[egui::Key::Num3], true, false, false),
        Action::ViewFiles => b(&[egui::Key::Num4], true, false, false),
        Action::ViewLyrics => b(&[egui::Key::Num5], true, false, false),
        Action::ViewSettings => b(&[egui::Key::Num6], true, false, false),
        Action::Back => b(&[egui::Key::ArrowLeft], false, false, true),
        Action::Queue => b(&[egui::Key::Q], false, false, false),
        Action::Fullscreen => b(&[egui::Key::F], false, false, false),
        Action::Help => b(&[egui::Key::Questionmark], false, false, false),
        Action::Close => b(&[egui::Key::Escape], false, false, false),
    }
}

/// Container-level default: any field missing from the JSON falls back to
/// [`Settings::default`] (old settings files stay forward-compatible).
/// `check_updates` cannot rely on `bool`'s default (`false`): a settings
/// file written before this field existed must keep auto-check on.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    // Display
    pub fs_lyrics: bool,
    pub lyrics_focus: bool,
    pub fs_layout: FsLayout,
    pub native_fs: bool,
    // Immersive fullscreen
    pub immersive: bool,
    pub im_layout: ImLayout,
    pub im_bg: ImBg,
    pub motion_covers: bool,
    pub im_cover: ImCover,
    pub im_blur: f32,
    pub im_dim: f32,
    /// Immersive-background warp speed. Missing from older settings files,
    /// so it stays at the original 0.4.
    #[serde(default = "default_kawarp_speed")]
    pub kawarp_speed: f32,
    /// Speed the warp up and down with the song's loudness. Missing from
    /// older settings files, so the previous energy-driven motion stays on.
    #[serde(default = "default_kawarp_follow")]
    pub kawarp_follow_song: bool,
    // Integrations
    pub notifications: bool,
    /// Desktop notification when someone joins or leaves a jam.
    /// Missing from older settings files, so it stays off.
    #[serde(default)]
    pub jam_notify_presence: bool,
    pub discord: bool,
    pub discord_app_id: String,
    // Debug
    pub debug: bool,
    // Playback (UI-side)
    pub infinite: bool,
    pub loop_one: bool,
    /// Repeat the queue from the top after the last track. Missing from
    /// older settings files, so it stays off.
    #[serde(default)]
    pub loop_queue: bool,
    /// Shuffle mode: the upcoming queue plays in random order, each
    /// track exactly once per pass; off restores playlist order.
    pub shuffle: bool,
    /// Optional smooth track-to-track transition mode and timing.
    /// Missing from older settings files, so it defaults to Off.
    #[serde(default)]
    pub transition: shell::TransitionConfig,
    /// Output-stage 8D spatial audio effect. Missing from older settings
    /// files, so it stays off.
    #[serde(default)]
    pub eight_d: bool,
    pub volume: f32,
    // Auth
    pub advanced_auth: bool,
    /// Scheduled GitHub release check. Missing from older settings files,
    /// so the default is explicit (`true`) rather than `bool::default`.
    #[serde(default = "default_check_updates")]
    pub check_updates: bool,
    /// Tag (`vX.Y.Z`) the user chose not to be nagged about.
    #[serde(default)]
    pub skipped_version: Option<String>,
    /// Folder Sonora writes downloaded tracks into. Empty uses `~/Music/Sonora`.
    #[serde(default)]
    pub downloads_dir: String,
    /// Folder of the user's own audio files. Empty until they pick one.
    #[serde(default)]
    pub files_dir: String,
    /// Right-hand queue pane. Missing from older settings files, so a
    /// fresh launch leaves it closed.
    #[serde(default)]
    pub queue_open: bool,
    /// Name shown to other people in a jam. Empty uses the OS username.
    #[serde(default = "crate::jam::default_jam_name")]
    pub jam_name: String,
    /// When off, guests can still add tracks but not skip, seek, or pause.
    #[serde(default)]
    pub jam_guests_can_control: bool,
    /// Right-hand jam pane. Shares the queue column.
    #[serde(default)]
    pub jam_open: bool,
    /// Linux StatusNotifierItem tray icon (with media controls, a
    /// "Minimize to tray" action and quick-switch recents). Older settings
    /// files get it on by default. Window close still quits.
    #[serde(default = "default_tray_icon")]
    pub tray_icon: bool,
    /// Catalog storefront for the homepage charts. Empty means the account's
    /// own storefront (the previous behaviour); a code such as `jp` pins the
    /// charts to that country's catalog. Missing from older settings files.
    #[serde(default)]
    pub home_storefront: String,
    /// User shortcuts. Actions missing here use their defaults.
    #[serde(default)]
    pub keys: KeyBindings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fs_lyrics: true,
            lyrics_focus: false,
            fs_layout: FsLayout::Vertical,
            native_fs: false,
            immersive: true,
            im_layout: ImLayout::Split,
            im_bg: ImBg::DynamicBlended,
            motion_covers: true,
            im_cover: ImCover::Animated,
            im_blur: 24.0,
            im_dim: 55.0,
            kawarp_speed: crate::kawarp::DEFAULT_SPEED,
            kawarp_follow_song: true,
            notifications: false,
            jam_notify_presence: false,
            discord: false,
            discord_app_id: String::new(),
            debug: false,
            infinite: true,
            loop_one: false,
            loop_queue: false,
            shuffle: false,
            transition: shell::TransitionConfig::default(),
            eight_d: false,
            volume: 80.0,
            advanced_auth: false,
            check_updates: true,
            skipped_version: None,
            downloads_dir: String::new(),
            files_dir: String::new(),
            queue_open: false,
            jam_name: crate::jam::default_jam_name(),
            jam_guests_can_control: false,
            jam_open: false,
            tray_icon: true,
            home_storefront: String::new(),
            keys: KeyBindings::new(),
        }
    }
}

impl Settings {
    pub(crate) fn binding(&self, action: Action) -> Binding {
        self.keys
            .get(&action)
            .filter(|b| !b.keys.is_empty())
            .cloned()
            .unwrap_or_else(|| default_binding(action))
    }

    /// Bind `action` unless another action already owns one of the keys.
    pub(crate) fn bind(&mut self, action: Action, binding: Binding) -> Result<(), Action> {
        if let Some(other) = Action::ALL
            .iter()
            .copied()
            .find(|a| *a != action && self.binding(*a).overlaps(&binding))
        {
            return Err(other);
        }
        self.keys.insert(action, binding);
        Ok(())
    }
}

impl Binding {
    fn overlaps(&self, other: &Self) -> bool {
        self.command == other.command
            && self.shift == other.shift
            && self.alt == other.alt
            && self.keys.iter().any(|k| other.keys.contains(k))
    }
}

// ---------------------------------------------------------------------------

pub struct ActivityRow {
    pub stamp: String,
    pub text: String,
    pub dbg: bool,
}

/// Data slots for the views — one in-flight backend call each. Views
/// auto-start a slot while it is empty, idle and error-free (`busy()`
/// plus `value`/`error` gate this), and re-start it after `clear()`.
#[derive(Default)]
pub struct Catalog {
    /// Browse charts (Top Songs / Top Albums / charts playlists).
    pub charts: Pending<SearchResults>,
    /// `home_storefront` value the charts slot was last fetched for; a
    /// change clears the slot so Browse refetches automatically.
    pub(crate) charts_storefront_for: String,
    /// Search results for `SonoraApp::search_term`.
    pub search: Pending<SearchResults>,
    pub albums: Pending<AlbumDetail>,
    pub artists: Pending<ArtistDetail>,
    pub playlist: Pending<PlaylistDetail>,
    /// Library playlists (Playlists view). Refetched when the view is
    /// opened, on a short interval while it stays open, and after a
    /// local edit — the list also changes from other devices and from
    /// collaborators.
    pub playlists: Pending<Vec<Playlist>>,
    /// Set when the list should be refetched even if it is still fresh
    /// (view just opened, or a local edit finished).
    pub(crate) playlists_refresh: bool,
    /// `true` while the Playlists view was showing on the previous tick.
    pub(crate) playlists_open: bool,
    /// Set when the open library playlist should be refetched even if
    /// its tracks are still fresh.
    pub(crate) playlist_refresh: bool,
    /// `true` while a library playlist detail was showing on the previous tick.
    pub(crate) playlist_open: bool,
    /// One-shot fetch for the playlist-grid context menu's "Play".
    pub card_play: Pending<PlaylistDetail>,
    /// Track-menu "Artist →"/"Album →" name resolution (old
    /// openArtistByName/openAlbumByName: search → first hit → detail).
    pub resolve: Pending<(ResolveKind, SearchResults)>,
    /// Playlists-page filter, matched against the playlist name.
    pub(crate) playlist_list_query: String,
    /// Artist-page filter, matched against album, EP, and single titles.
    pub(crate) release_query: String,
    pub(crate) release_query_for: String,
    /// Artist editorial note expanded past the short preview.
    pub(crate) artist_bio_open: bool,
    /// Artist id the bio toggle belongs to; a different artist collapses it.
    pub(crate) artist_bio_for: String,
    /// Track-title filter on the open album or EP.
    pub(crate) album_track_query: String,
    pub(crate) album_query_for: String,
    /// Track-title filter on the open playlist.
    pub(crate) playlist_track_query: String,
    pub(crate) playlist_query_for: String,
    /// Detail ids currently open (empty = closed).
    pub album_id: String,
    pub artist_id: String,
    pub playlist_id: String,
    /// Modal dialog state (create / rename / delete playlist).
    pub dialog: Option<Dialog>,
}

/// What a `Catalog::resolve` search should open once it lands (the old
/// openArtistByName/openAlbumByName one-shot flows).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveKind {
    /// Open the artist whose name matches (exact match preferred, else
    /// the first hit — old openArtistByName).
    Artist { name: String },
    /// Open the first album hit for `artist album` (old openAlbumByName).
    Album { artist: String, album: String },
}

/// Modal dialogs — egui has no native prompts, so each carries its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dialog {
    /// `add_song` — track to append right after creation (track-menu
    /// "+ New playlist…", the old `window.prompt` flow).
    NewPlaylist {
        name: String,
        add_song: Option<String>,
    },
    RenamePlaylist {
        id: String,
        name: String,
    },
    DeletePlaylist {
        id: String,
        name: String,
    },
    /// Duplicate a playlist: create `name` (pre-filled `… (copy)`), then
    /// append `ids` (old `duplicatePlaylistFlow`).
    DuplicatePlaylist {
        ids: Vec<String>,
        source: String,
        name: String,
    },
    /// Restarting for an update stops the current track.
    ConfirmUpdate,
    /// GitHub release body for the pending update.
    ReleaseNotes {
        body: String,
    },
    /// The `?` keyboard cheat sheet.
    Shortcuts,
}

/// Sign-in state, mirrored into the sidebar and the account card.
pub struct AuthUi {
    /// `auth_state` result (None until the first probe answers).
    pub signed_in: Option<bool>,
    /// `token_status` result ("official (env)" / "shared web-player …").
    pub token_status: Option<String>,
    /// Apple rejected a request with 401 while the dev token was still
    /// valid: the MUT is dead. Drives the "session expired" banner.
    pub expired: bool,
    probe: Pending<bool>,
    token_probe: Pending<String>,
    pub signin: Pending<String>,
    /// Re-run both probes once their in-flight calls settle.
    pub(crate) probe_dirty: bool,
}

impl Default for AuthUi {
    fn default() -> Self {
        Self {
            signed_in: None,
            token_status: None,
            expired: false,
            probe: Pending::default(),
            token_probe: Pending::default(),
            signin: Pending::default(),
            probe_dirty: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdatePhase {
    Idle,
    Downloading,
    Installing,
    /// NSIS wizard is open. This process stays up until the installer
    /// has replaced the files and kills it. Not `Idle`, so a second
    /// "Update" cannot start another installer.
    InstallerOpen,
}

/// In-app update: one check slot, the release it found, and the download
/// counters the banner reads while a file is in flight.
struct UpdateUi {
    check: Pending<Option<shell::updater::UpdateInfo>>,
    download: Pending<PathBuf>,
    apply: Pending<()>,
    available: Option<shell::updater::UpdateInfo>,
    install: shell::updater::InstallKind,
    phase: UpdatePhase,
    /// Set when a check is started so the next one waits 24h. `None`
    /// until the first check, which waits a few seconds after launch.
    last_check: Option<Instant>,
    booted: Instant,
    /// This check was the Settings "Check now" button — surface errors.
    /// Scheduled checks stay quiet.
    manual: bool,
    /// "Not now": hide the banner for this tag until the next launch.
    dismissed_tag: Option<String>,
    bytes: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    /// Settings card status line.
    status: String,
}

impl UpdateUi {
    fn new() -> Self {
        Self {
            check: Pending::default(),
            download: Pending::default(),
            apply: Pending::default(),
            available: None,
            install: shell::updater::current_install(),
            phase: UpdatePhase::Idle,
            last_check: None,
            booted: Instant::now(),
            manual: false,
            dismissed_tag: None,
            bytes: Arc::new(AtomicU64::new(0)),
            total: Arc::new(AtomicU64::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            status: String::new(),
        }
    }
}

/// Downloads index and the watched-folder listing. Refreshed from the
/// shell when their generation counters move.
#[derive(Default)]
pub(crate) struct LibraryUi {
    pub pushed: bool,
    pub downloads_applied: String,
    pub files_applied: String,
    pub download_gen: u64,
    pub file_gen: u64,
    pub downloads: Vec<shell::downloads::DownloadEntry>,
    pub files: Vec<shell::files_lib::LocalTrack>,
    pub saved_ids: std::collections::HashSet<String>,
    pub pending_ids: std::collections::HashSet<String>,
    pub failed: std::collections::HashMap<String, String>,
    pub status: shell::downloads::DownloadStatus,
    pub files_filter: String,
    pub art_started: std::collections::HashSet<String>,
    pub downloads_shelf: Shelf,
    pub files_shelf: Shelf,
    /// Album open inside Downloads. Empty shows the shelf.
    pub downloads_album: String,
    /// Open Files page. `None` shows the shelf.
    pub files_open: FilesOpen,
}

/// Albums grid or flat song list, the same split Apple Music and Spotify
/// use for a library.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Shelf {
    #[default]
    Albums,
    Songs,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) enum FilesOpen {
    #[default]
    None,
    Album(String),
    /// Album tag empty; every track in the group has this trimmed artist.
    Singles(String),
    /// Album and artist both empty. Value is `LocalTrack::id`.
    Loose(String),
}

fn search_id() -> egui::Id {
    egui::Id::unique("sonora-search")
}

pub struct SonoraApp {
    pub view: View,
    /// Back-stack for detail pages (album/artist/playlist).
    pub history: Vec<View>,
    pub search_input: String,
    pub search_term: String,
    /// Songs played from search results. Newest first.
    pub search_history: Vec<crate::store::SearchHistoryItem>,
    /// The history list is open. It stays open when the field loses focus
    /// to a click on a row, so that click still lands.
    search_history_open: bool,
    pub status: String,
    pub activity: VecDeque<ActivityRow>,
    pub settings: Settings,
    pub fullscreen: bool,
    /// Queue index last scrolled into view, so the pane follows track
    /// changes without pinning the scroll on every frame.
    pub(crate) queue_follow: Option<usize>,
    /// Whether the window manager was last asked for OS fullscreen.
    /// Tracked so the native-fullscreen checkbox applies while the overlay
    /// is already open, not only on the next toggle.
    native_fs_on: bool,
    /// Decoded app icon for the sidebar brand row (loaded on first frame).
    brand_icon: Option<egui::TextureHandle>,
    pub mut_input: String,
    pub auth_url_input: String,
    /// Seek-bar drag position (0..=1000), shared with the fullscreen bar.
    pub(crate) seek: f32,
    /// Tokio runtime + shared `shell` state.
    pub backend: Backend,
    /// Player status, transport actions, queue mirror.
    pub player: PlayerUi,
    /// View data slots.
    pub catalog: Catalog,
    /// Sign-in state and its in-flight calls.
    pub auth: AuthUi,
    /// Decoded cover textures (disk-backed fetch, 48 MB LRU).
    pub covers: artwork::Covers,
    /// Timed-lyrics engine + fetch/cache (old `lyric` + friends).
    pub lyrics: crate::lyrics::LyricsUi,
    /// Fullscreen/immersive overlay state (cover palette, flow blobs).
    pub fs: crate::immersive::ImmersiveUi,
    /// Animated covers: manifest cache + per-surface GStreamer slots.
    pub motion: crate::motion::MotionUi,
    /// Last JSON written to disk (settings change detection).
    settings_saved: Option<String>,
    /// Linux tray icon. Disabled by default in tests (no D-Bus).
    pub tray: crate::tray::Tray,
    /// Recently played songs/playlists for the tray quick-switch menus.
    pub recent: crate::store::Recent,
    /// Dedicated playlist fetch for a tray "recent playlists" click, so
    /// the open view's data slot is untouched.
    tray_playlist: Pending<PlaylistDetail>,
    /// Id behind the in-flight tray playlist fetch (for cleaning up a
    /// playlist that was deleted or left the library).
    tray_playlist_id: Option<String>,
    /// Whether we last asked the window manager to hide the viewport.
    window_hidden: bool,
    update: UpdateUi,
    pub(crate) library: LibraryUi,
    /// Live jam, if one is running. Idle until Start or Join.
    pub jam: crate::jam::JamUi,
    /// Action whose shortcut button is waiting for a key press.
    pub(crate) key_capture: Option<Action>,
    /// Conflict message shown in the keyboard settings.
    pub(crate) key_notice: Option<String>,
    /// Last periodic glibc allocator trim (keeps long sessions flat).
    last_trim: Instant,
    /// Tracks whether any lyrics surface (View::Lyrics or fullscreen) was
    /// open last frame so leaving it clears the supersampled glyph cache.
    lyrics_surface_open: bool,
}

fn stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let day = secs % 86_400;
    format!("{:02}:{:02}:{:02}", day / 3600, (day % 3600) / 60, day % 60)
}

impl Default for SonoraApp {
    fn default() -> Self {
        Self::new(Backend::new())
    }
}

/// One activation in the search-field history popup.
pub(crate) enum SearchHistAct {
    Play(crate::store::SearchHistoryItem),
    PlayNext(crate::store::SearchHistoryItem),
    Append(crate::store::SearchHistoryItem),
    Favorite(String),
    Download {
        id: String,
        title: String,
    },
    RemoveDownload(String),
    AddTo {
        playlist: String,
        item: crate::store::SearchHistoryItem,
    },
    NewPlaylistWith(crate::store::SearchHistoryItem),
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
    Remove(String),
    Clear,
}

/// Shared tail of the history row menu: Lyrics / Artist → / Album →.
fn history_nav_menu(
    ui: &mut egui::Ui,
    id: &str,
    title: &str,
    artist: &str,
    album: &str,
    out: &mut Option<SearchHistAct>,
) {
    if ui.button("Lyrics").clicked() {
        *out = Some(SearchHistAct::Lyrics {
            id: id.to_owned(),
            title: title.to_owned(),
            artist: artist.to_owned(),
        });
        ui.close();
    }
    let artist = artist.trim();
    if !artist.is_empty() && ui.button(format!("Artist → {artist}")).clicked() {
        *out = Some(SearchHistAct::Artist {
            name: artist.to_owned(),
        });
        ui.close();
    }
    let album = album.trim();
    if !album.is_empty() && ui.button(format!("Album → {album}")).clicked() {
        *out = Some(SearchHistAct::Album {
            artist: artist.to_owned(),
            album: album.to_owned(),
        });
        ui.close();
    }
}

/// Accessible name for a history row: every stored field the row draws.
fn history_song_label(title: &str, artist: &str, album: &str, duration: Option<&str>) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let title = title.trim();
    if !title.is_empty() {
        parts.push(title);
    }
    let artist = artist.trim();
    if !artist.is_empty() {
        parts.push(artist);
    }
    let album = album.trim();
    if !album.is_empty() {
        parts.push(album);
    }
    if let Some(duration) = duration {
        parts.push(duration);
    }
    if parts.is_empty() {
        "Play song".to_owned()
    } else {
        parts.join(", ")
    }
}

fn song_meta_line(artist: &str, album: &str) -> String {
    let artist = artist.trim();
    let album = album.trim();
    match (artist.is_empty(), album.is_empty()) {
        (false, false) => format!("{artist} \u{00b7} {album}"),
        (false, true) => artist.to_owned(),
        (true, false) => album.to_owned(),
        (true, true) => String::new(),
    }
}

fn played_history_row(
    app: &mut SonoraApp,
    ui: &mut egui::Ui,
    item: &crate::store::SearchHistoryItem,
    out: &mut Option<SearchHistAct>,
) {
    let crate::store::SearchHistoryItem::Played {
        id,
        title,
        artist,
        album,
        duration_ms,
        art,
        ..
    } = item
    else {
        return;
    };
    let key = crate::store::search_history_key(item);
    let duration = duration_ms.map(widgets::fmt_time);
    let label = history_song_label(title, artist, album, duration.as_deref());
    let sub = song_meta_line(artist, album);
    let cover = art
        .as_deref()
        .filter(|url| !url.is_empty())
        .and_then(|url| app.covers.get(ui.ctx(), &app.backend, url, 60));

    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 56.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let remove_w = 22.0;
            let gap = ui.spacing().item_spacing.x;
            let row_w = (ui.available_width() - remove_w - gap).max(40.0);
            let (rect, resp) = ui.allocate_exact_size(vec2(row_w, 56.0), Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(
                    Rect::from_min_size(
                        Pos2::new(rect.left(), rect.top() + 2.0),
                        vec2(rect.width(), 52.0),
                    ),
                    CornerRadius::from(8.0),
                    c::PANEL2,
                );
            }
            paint_history_song(ui, rect, title, &sub, duration.as_deref(), cover.as_ref());
            if resp.clicked() {
                *out = Some(SearchHistAct::Play(item.clone()));
            }
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
            resp.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
            resp.context_menu(|ui| {
                if ui.button("Play").clicked() {
                    *out = Some(SearchHistAct::Play(item.clone()));
                    ui.close();
                }
                if ui.button("Play next").clicked() {
                    *out = Some(SearchHistAct::PlayNext(item.clone()));
                    ui.close();
                }
                if ui.button("Add to queue").clicked() {
                    *out = Some(SearchHistAct::Append(item.clone()));
                    ui.close();
                }
                if ui.button("♥ Add to favorites").clicked() {
                    *out = Some(SearchHistAct::Favorite(id.clone()));
                    ui.close();
                }
                if app.library.saved_ids.contains(id) {
                    if ui.button("Remove download").clicked() {
                        *out = Some(SearchHistAct::RemoveDownload(id.clone()));
                        ui.close();
                    }
                } else if ui.button("Download").clicked() {
                    *out = Some(SearchHistAct::Download {
                        id: id.clone(),
                        title: title.clone(),
                    });
                    ui.close();
                }
                ui.separator();
                history_nav_menu(ui, id, title, artist, album, out);
                ui.menu_button("Add to playlist", |ui| {
                    app.sync_library_playlists(
                        ui.ctx(),
                        crate::views::PLAYLIST_MENU_MAX_AGE,
                        false,
                    );
                    let mut picked = None;
                    app.playlist_menu_list(ui, |pid| picked = Some(pid));
                    if let Some(playlist) = picked {
                        *out = Some(SearchHistAct::AddTo {
                            playlist,
                            item: item.clone(),
                        });
                        ui.close();
                    }
                });
                if ui.button("+ New playlist…").clicked() {
                    *out = Some(SearchHistAct::NewPlaylistWith(item.clone()));
                    ui.close();
                }
                ui.separator();
                if ui.button("Remove from history").clicked() {
                    *out = Some(SearchHistAct::Remove(key.clone()));
                    ui.close();
                }
            });

            let remove_tip = if title.trim().is_empty() {
                "Remove".to_owned()
            } else {
                format!("Remove {}", title.trim())
            };
            if ui
                .add_sized(
                    vec2(remove_w, remove_w),
                    egui::Button::new(RichText::new("\u{00d7}").color(c::DIM)).frame(false),
                )
                .on_hover_text(remove_tip)
                .clicked()
            {
                *out = Some(SearchHistAct::Remove(key));
            }
        },
    );
}

fn paint_history_song(
    ui: &egui::Ui,
    rect: Rect,
    title: &str,
    sub: &str,
    duration: Option<&str>,
    cover: Option<&egui::TextureHandle>,
) {
    let painter = ui.painter();
    let art = 40.0;
    let art_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 6.0, rect.center().y - art / 2.0),
        vec2(art, art),
    );
    if let Some(tex) = cover {
        widgets::paint_cover(painter, art_rect, tex, 6.0);
    } else {
        let letter = title
            .trim()
            .chars()
            .find(|ch| ch.is_alphanumeric())
            .unwrap_or('\u{266a}');
        icons::letter_tile(painter, art_rect, [6.0; 4], letter);
    }

    let dur_w = if duration.is_some() { 46.0 } else { 0.0 };
    let text_x = art_rect.right() + 10.0;
    let text_w = (rect.right() - 8.0 - dur_w - text_x).max(20.0);
    let title_y = if sub.is_empty() {
        rect.center().y - 8.0
    } else {
        rect.center().y - 16.0
    };
    widgets::paint_truncated(
        painter,
        title.trim(),
        fonts::body_font(14.0),
        Pos2::new(text_x, title_y),
        text_w,
        c::TEXT,
    );
    if !sub.is_empty() {
        widgets::paint_truncated(
            painter,
            sub,
            fonts::body_font(12.0),
            Pos2::new(text_x, rect.center().y + 2.0),
            text_w,
            c::DIM,
        );
    }
    if let Some(duration) = duration {
        painter.text(
            Pos2::new(rect.right() - 6.0, rect.center().y),
            Align2::RIGHT_CENTER,
            duration,
            fonts::body_font(12.0),
            c::DIM,
        );
    }
}

impl SonoraApp {
    pub fn new(backend: Backend) -> Self {
        let settings = crate::store::load();
        let mut app = Self {
            view: View::Browse,
            history: Vec::new(),
            search_input: String::new(),
            search_term: String::new(),
            search_history: crate::store::load_search_history(),
            search_history_open: false,
            status: String::new(),
            activity: VecDeque::new(),
            settings,
            fullscreen: false,
            queue_follow: None,
            native_fs_on: false,
            brand_icon: None,
            mut_input: String::new(),
            auth_url_input: String::new(),
            seek: 0.0,
            backend,
            player: PlayerUi::default(),
            catalog: Catalog::default(),
            auth: AuthUi::default(),
            covers: artwork::Covers::default(),
            lyrics: crate::lyrics::LyricsUi::default(),
            fs: crate::immersive::ImmersiveUi::default(),
            motion: crate::motion::MotionUi::new(),
            settings_saved: None,
            tray: crate::tray::Tray::default(),
            recent: crate::store::load_recent(),
            tray_playlist: Pending::default(),
            tray_playlist_id: None,
            window_hidden: false,
            update: UpdateUi::new(),
            library: LibraryUi::default(),
            jam: crate::jam::JamUi::default(),
            key_capture: None,
            key_notice: None,
            last_trim: Instant::now(),
            lyrics_surface_open: false,
        };
        app.log(format!("sonora {} — egui shell", env!("CARGO_PKG_VERSION")));
        // Session boot (old restoreSession): seed the gray set from the
        // backend's persisted dead ids before anything renders, then
        // restore the persisted queue — paused near the last position,
        // never auto-plays. The backend dies with the process, so there
        // is no live audio to adopt on a fresh launch.
        if let Ok(ids) = shell::commands::dead_ids(&app.backend.state) {
            for id in ids {
                if !id.is_empty() {
                    app.player.dead.insert(id);
                }
            }
        }
        if let Some(s) = crate::store::load_session() {
            app.restore_session(s);
        }
        // Infinite already selected never passes through the mode button,
        // which is the only place that used to ask for similar songs.
        if app.settings.infinite {
            app.player.arm_radio();
        }
        app
    }

    /// Apply the configured downloads dir and kick off the one-shot
    /// cover upgrade in the background. Older builds saved 600px covers;
    /// this re-fetches them at the fullscreen size without blocking boot
    /// or playback. Failures leave the old cover for the next launch.
    pub fn start_cover_upgrade(&self, ctx: &egui::Context) {
        let dir = if self.settings.downloads_dir.trim().is_empty() {
            shell::downloads::default_downloads_dir()
        } else {
            std::path::PathBuf::from(self.settings.downloads_dir.trim())
        };
        self.backend.state.downloads.set_root(dir);
        let state = self.backend.state.clone();
        let ctx = ctx.clone();
        self.backend.spawn(async move {
            shell::commands::upgrade_download_covers(&state).await;
            ctx.request_repaint();
        });
    }

    /// Apply a persisted session at boot (old `restoreSession`): the queue
    /// comes back paused near the last position, never auto-playing, and
    /// the smooth clock is seeded so the first readout is sane before any
    /// report lands. Split out of [`Self::new`] so the sync tests can
    /// restore a session without going through the config dir.
    pub(crate) fn restore_session(&mut self, s: crate::store::Session) {
        if s.queue.is_empty() {
            return;
        }
        let entries: Vec<MirrorEntry> = s
            .queue
            .into_iter()
            .map(crate::store::SessionEntry::into_mirror)
            .collect();
        let len = entries.len();
        let idx = s.queue_index.max(0) as usize;
        let idx = idx.min(len - 1);
        self.player.origin = QueueOrigin::from_entries(&entries);
        self.player.restored = Some((s.position_ms, entries[idx].duration_ms.unwrap_or(0)));
        // Seed the smooth clock so `est` is sane before the first status
        // report lands (paused anchor).
        self.player
            .clock
            .seed(s.position_ms, entries[idx].duration_ms.unwrap_or(0));
        self.player.index = Some(idx);
        self.player.queue = entries;
        self.log("Queue restored — press play to resume");
    }

    pub fn log(&mut self, text: impl Into<String>) {
        self.activity.push_back(ActivityRow {
            stamp: stamp(),
            text: text.into(),
            dbg: false,
        });
        while self.activity.len() > ACTIVITY_CAP {
            self.activity.pop_front();
        }
    }

    pub fn log_dbg(&mut self, text: impl Into<String>) {
        self.activity.push_back(ActivityRow {
            stamp: stamp(),
            text: text.into(),
            dbg: true,
        });
        while self.activity.len() > ACTIVITY_CAP {
            self.activity.pop_front();
        }
    }

    pub fn set_status(&mut self, text: impl Into<String>) {
        self.status = text.into();
    }

    pub fn run_search(&mut self) {
        let term = self.search_input.trim().to_owned();
        if term.is_empty() {
            return;
        }
        self.log(format!("search “{term}”"));
        self.search_term = term;
        // Results refetch for the new term (the slot auto-starts in-view).
        self.catalog.search.clear();
        self.history.clear();
        self.view = View::Search;
    }

    pub(crate) fn remember_search(&mut self, item: crate::store::SearchHistoryItem) {
        if crate::store::push_search_history(&mut self.search_history, item) {
            crate::store::save_search_history(&self.search_history);
        }
    }

    /// A song played from the search results page. Plays on other screens
    /// (charts, albums, the queue) are not search history.
    pub(crate) fn remember_search_play(&mut self, track: &apple_music_core::models::Track) {
        if !matches!(self.view, View::Search) || track.id.is_empty() {
            return;
        }
        let art = track
            .artwork
            .as_ref()
            .map(|a| a.url.clone())
            .filter(|url| !url.is_empty());
        self.remember_search(crate::store::SearchHistoryItem::Played {
            id: track.id.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            duration_ms: track.duration_ms,
            art,
            genres: track.genres.clone(),
        });
    }

    pub(crate) fn apply_search_history(&mut self, ctx: &egui::Context, act: SearchHistAct) {
        match act {
            SearchHistAct::Play(item) => {
                let Some(entry) = item.played_mirror() else {
                    return;
                };
                self.remember_search(item);
                self.play_queue(ctx, vec![entry], 0);
            }
            SearchHistAct::PlayNext(item) => {
                let Some(entry) = item.played_mirror() else {
                    return;
                };
                self.queue_play_next(ctx, vec![entry]);
                self.set_status("Playing next.");
            }
            SearchHistAct::Append(item) => {
                let Some(entry) = item.played_mirror() else {
                    return;
                };
                self.queue_append(ctx, vec![entry]);
                self.set_status("Added to queue.");
            }
            SearchHistAct::Favorite(id) => {
                if id.is_empty() {
                    return;
                }
                let state = self.backend.state.clone();
                let ctx = ctx.clone();
                self.backend.fire_msg(&ctx, "favorites", async move {
                    shell::commands::add_to_favorites(&state, vec![id]).await
                });
            }
            SearchHistAct::Download { id, title } => {
                if id.is_empty() {
                    return;
                }
                let title = title.trim();
                let label = if title.is_empty() {
                    format!("Track · {id}")
                } else {
                    format!("Track · {title}")
                };
                self.enqueue_download(ctx, vec![id], label);
            }
            SearchHistAct::RemoveDownload(id) => {
                if id.is_empty() {
                    return;
                }
                self.remove_download(ctx, id);
            }
            SearchHistAct::AddTo { playlist, item } => {
                let crate::store::SearchHistoryItem::Played { id, .. } = &item else {
                    return;
                };
                if id.is_empty() {
                    return;
                }
                let song = id.clone();
                let state = self.backend.state.clone();
                let ctx = ctx.clone();
                self.backend
                    .fire_playlist_edit(&ctx, "add to playlist", async move {
                        shell::commands::add_to_playlist(&state, playlist, vec![song]).await
                    });
            }
            SearchHistAct::NewPlaylistWith(item) => {
                let crate::store::SearchHistoryItem::Played { id, .. } = &item else {
                    return;
                };
                if id.is_empty() {
                    return;
                }
                self.catalog.dialog = Some(Dialog::NewPlaylist {
                    name: String::new(),
                    add_song: Some(id.clone()),
                });
            }
            SearchHistAct::Lyrics { id, title, artist } => {
                self.open_lyrics_for(ctx, &id, &title, &artist);
            }
            SearchHistAct::Artist { name } => self.open_artist_by_name(ctx, &name),
            SearchHistAct::Album { artist, album } => {
                self.open_album_by_name(ctx, &artist, &album);
            }
            SearchHistAct::Remove(key) => {
                if crate::store::remove_search_history(&mut self.search_history, &key) {
                    crate::store::save_search_history(&self.search_history);
                }
            }
            SearchHistAct::Clear => {
                if self.search_history.is_empty() {
                    return;
                }
                self.search_history.clear();
                crate::store::save_search_history(&self.search_history);
            }
        }
    }

    /// Songs played from search results, under the search field.
    /// Typed text filters title, artist, and album; an empty field shows
    /// the whole list. A click on the row plays that song. `open` is
    /// egui's popup flag: a click outside clears it, a click on a row
    /// does not.
    fn show_search_history(
        &mut self,
        anchor: &egui::Response,
        history: &[crate::store::SearchHistoryItem],
        typed: &str,
        open: &mut bool,
        out: &mut Option<SearchHistAct>,
    ) {
        use crate::store::{search_history_matches, SearchHistoryItem};
        let played: Vec<&SearchHistoryItem> = search_history_matches(history, typed)
            .into_iter()
            .filter(|item| matches!(item, SearchHistoryItem::Played { .. }))
            .collect();
        if played.is_empty() {
            return;
        }
        let width = anchor.rect.width().max(280.0);
        egui::Popup::from_response(anchor)
            .open_bool(open)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(width)
            .gap(6.0)
            .frame(
                egui::Frame::new()
                    .fill(c::PANEL)
                    .stroke(Stroke::new(1.0, c::LINE))
                    .corner_radius(CornerRadius::from(10.0))
                    .inner_margin(8.0),
            )
            .show(|ui| {
                ui.set_min_width(width);
                ui.set_max_width(width);
                ui.label(
                    RichText::new("PLAYED")
                        .font(fonts::strong_font(12.0))
                        .color(c::DIM),
                );
                ui.add_space(2.0);
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        for item in &played {
                            played_history_row(self, ui, item, out);
                        }
                    });
                ui.add_space(4.0);
                if ui
                    .add(
                        egui::Button::new(RichText::new("Clear search history").color(c::DIM))
                            .frame(false),
                    )
                    .clicked()
                {
                    *out = Some(SearchHistAct::Clear);
                }
            });
    }

    // -- navigation ----------------------------------------------------------

    /// Navigate to a top-level view (clears the detail back-stack).
    pub fn go(&mut self, view: View) {
        self.history.clear();
        self.view = view;
    }

    /// Open a detail page, pushing the current page onto the back-stack.
    pub fn open(&mut self, view: View) {
        if self.view == view {
            return;
        }
        self.history.push(std::mem::replace(&mut self.view, view));
    }

    /// Back button target: pop the detail history (no-op on root views).
    pub fn back(&mut self) {
        if let Some(prev) = self.history.pop() {
            self.view = prev;
            self.adopt_view_ids();
        }
    }

    /// Detail pages render `catalog.*_id`, not the id stored on `View`.
    /// Restoring a history entry has to point those slots at the page
    /// being shown, or Back stays on the album you just left.
    fn adopt_view_ids(&mut self) {
        match self.view.clone() {
            View::Album(id) => {
                if self.catalog.album_id != id {
                    self.catalog.album_id = id;
                    self.catalog.albums.clear();
                }
            }
            View::Artist(id) => {
                if self.catalog.artist_id != id {
                    self.catalog.artist_id = id;
                    self.catalog.artists.clear();
                }
            }
            View::Playlist(id) => {
                if self.catalog.playlist_id != id {
                    self.catalog.playlist_id = id;
                    self.catalog.playlist.clear();
                }
            }
            View::Browse
            | View::Search
            | View::Playlists
            | View::Downloads
            | View::Files
            | View::Lyrics
            | View::Settings => {}
        }
    }

    pub fn open_album(&mut self, id: &str) {
        if self.view != View::Album(id.to_owned()) {
            self.open(View::Album(id.to_owned()));
        }
        if self.catalog.album_id != id {
            self.catalog.album_id = id.to_owned();
            self.catalog.albums.clear();
        }
    }

    pub fn open_artist(&mut self, id: &str) {
        if self.view != View::Artist(id.to_owned()) {
            self.open(View::Artist(id.to_owned()));
        }
        if self.catalog.artist_id != id {
            self.catalog.artist_id = id.to_owned();
            self.catalog.artists.clear();
        }
    }

    pub fn open_playlist(&mut self, id: &str) {
        if self.view != View::Playlist(id.to_owned()) {
            self.open(View::Playlist(id.to_owned()));
        }
        if self.catalog.playlist_id != id {
            self.catalog.playlist_id = id.to_owned();
            self.catalog.playlist.clear();
        }
    }

    /// Library playlists change outside this app (another device, or
    /// someone else on a collaborative playlist). Mark the list and the
    /// open library detail for a refetch when their screen opens, and
    /// after a write made here succeeds. The views keep showing the
    /// current data until that refetch lands.
    pub(crate) fn note_playlist_visibility(&mut self) {
        if self.backend.take_playlist_dirty() {
            self.catalog.playlists_refresh = true;
            if self.catalog.playlist_id.starts_with("p.") {
                self.catalog.playlist_refresh = true;
            }
        }
        let list_open = self.view == View::Playlists;
        if list_open && !self.catalog.playlists_open {
            self.catalog.playlists_refresh = true;
        }
        self.catalog.playlists_open = list_open;

        let detail_open =
            matches!(self.view, View::Playlist(_)) && self.catalog.playlist_id.starts_with("p.");
        if detail_open && !self.catalog.playlist_open {
            self.catalog.playlist_refresh = true;
        }
        self.catalog.playlist_open = detail_open;
    }

    // -- name-based flows (track menu: Lyrics / Artist→ / Album→) ----------

    /// Track-menu "Lyrics": show this track's lyrics (old openLyrics —
    /// fetches that track's lyrics, not the playing one's).
    pub fn open_lyrics_for(&mut self, ctx: &egui::Context, id: &str, title: &str, artist: &str) {
        self.lyrics.open_for(ctx, &self.backend, id, title, artist);
        self.go(View::Lyrics);
    }

    /// Track-menu "Artist → name": search, then open the best match
    /// (old openArtistByName).
    pub fn open_artist_by_name(&mut self, ctx: &egui::Context, name: &str) {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        self.exit_fullscreen(ctx);
        self.set_status(format!("Finding artist “{name}”…"));
        let state = self.backend.state.clone();
        let rx = self.backend.call(ctx, async move {
            shell::commands::search_catalog(&state, name.clone())
                .await
                .map(|r| (ResolveKind::Artist { name }, r))
        });
        self.catalog.resolve.start(rx);
    }

    /// Track-menu "Album → name": search `artist album`, open the first
    /// hit (old openAlbumByName).
    pub fn open_album_by_name(&mut self, ctx: &egui::Context, artist: &str, album: &str) {
        let album = album.trim().to_owned();
        if album.is_empty() {
            return;
        }
        let artist = artist.trim().to_owned();
        self.exit_fullscreen(ctx);
        let term = if artist.is_empty() {
            album.clone()
        } else {
            format!("{artist} {album}")
        };
        self.set_status(format!("Finding album “{album}”…"));
        let state = self.backend.state.clone();
        let rx = self.backend.call(ctx, async move {
            shell::commands::search_catalog(&state, term)
                .await
                .map(|r| {
                    (
                        ResolveKind::Album {
                            artist: artist.clone(),
                            album,
                        },
                        r,
                    )
                })
        });
        self.catalog.resolve.start(rx);
    }

    /// Land a name resolution (called every frame from `logic`): open
    /// the detail page or report that nothing matched.
    pub fn tick_resolve(&mut self) {
        self.catalog.resolve.poll();
        let Some((kind, results)) = self.catalog.resolve.value.take() else {
            if let Some(err) = self.catalog.resolve.error.take() {
                self.set_status(crate::backend::friendly_error(&err));
            }
            return;
        };
        match kind {
            ResolveKind::Artist { name } => {
                let hit = results
                    .artists
                    .iter()
                    .find(|a| a.name.eq_ignore_ascii_case(&name))
                    .or_else(|| results.artists.first());
                match hit {
                    Some(a) => {
                        self.log(format!("artist → {}", a.name));
                        let id = a.id.clone();
                        self.open_artist(&id);
                    }
                    None => self.set_status(format!("No artist found for {name}")),
                }
            }
            ResolveKind::Album { album, .. } => match results.albums.first() {
                Some(a) => {
                    self.log(format!("album → {}", a.title));
                    let id = a.id.clone();
                    self.open_album(&id);
                }
                None => self.set_status(format!("No album found for {album}")),
            },
        }
    }

    /// Lyrics auto-fetch for the audible track (old autoFetchLyrics,
    /// which ran from the track-change path only) plus the in-flight
    /// fetch landing. The track duration feeds the open-ended last
    /// lyric window.
    pub fn tick_lyrics(&mut self, ctx: &egui::Context) {
        if let Some(line) = self.lyrics.tick_fetch() {
            self.log_dbg(line);
        }
        self.lyrics.set_duration(self.player.clock.duration());
        // Advance the highlight every frame, including fullscreen, where
        // the lyrics page (the old only caller of `position`) is not drawn.
        let pos = match &self.player.report {
            Some(r) if r.track_id.is_some() => self.player.clock.est(),
            _ => self.player.restored.map(|(p, _)| p).unwrap_or(0),
        };
        self.lyrics.position(self.now_playing_id().as_deref(), pos);
        // The lyrics follow the now-playing track even before a report
        // lands: a restored session fetches its lyrics from the mirror.
        let cur = self.now_playing_id().map(|id| {
            let (title, artist, _) = self.now_meta();
            (id, title, artist)
        });
        match cur {
            Some((id, title, artist)) => {
                let local = self
                    .player
                    .queue
                    .iter()
                    .any(|e| e.item.id == id && e.item.kind == "file");
                self.lyrics
                    .note_playing(ctx, &self.backend, &id, &title, &artist, local);
            }
            None => self.lyrics.forget_playing(),
        }
    }

    // -- auth actions (account card / sidebar) --------------------------------

    /// "Get authorize URL": fetch it, open it in the system browser, and
    /// copy it into the manual field (old `#authBtn` behavior).
    pub fn auth_get_url(&mut self, ctx: &egui::Context) {
        let state = self.backend.state.clone();
        self.backend.fire_msg(ctx, "authorize URL", async move {
            let url = shell::commands::authorize_url(&state).await?;
            let _ = shell::open_url(url.clone());
            Ok(url)
        });
        self.set_status("Approve in the browser, then paste MUT / redirect URL below.");
    }

    /// Automatic sign-in: opens the browser on a one-shot localhost page
    /// and waits (up to 5 minutes) for the approval.
    pub fn auth_start_signin(&mut self, ctx: &egui::Context) {
        if self.auth.signin.busy() {
            self.set_status("Sign-in already in progress — finish or cancel it first.");
            return;
        }
        let state = self.backend.state.clone();
        let rx = self.backend.call(
            ctx,
            async move { shell::commands::start_signin(state).await },
        );
        self.auth.signin.start(rx);
        self.set_status("Waiting for sign-in in the browser (up to 5 minutes)…");
    }

    pub fn auth_cancel_signin(&mut self, ctx: &egui::Context) {
        let state = self.backend.state.clone();
        self.backend.fire_msg(ctx, "cancel sign-in", async move {
            shell::commands::cancel_signin(&state)
        });
        self.auth.signin.clear();
        self.auth.probe_dirty = true;
    }

    /// Paste the full music user token.
    pub fn auth_submit_token(&mut self, ctx: &egui::Context) {
        let token = self.mut_input.trim().to_owned();
        if token.is_empty() {
            self.set_status("Paste a music user token first.");
            return;
        }
        let state = self.backend.state.clone();
        self.backend.fire_msg(ctx, "save MUT", async move {
            shell::commands::submit_user_token(&state, token).map(|_| "MUT saved.".to_string())
        });
        // Optimistic: a paste is the user answering the expiry prompt. If
        // Apple still rejects it, the next 401 raises the banner again.
        self.auth.expired = false;
        self.auth.probe_dirty = true;
    }

    /// Paste the redirect URL of an approved authorize flow.
    pub fn auth_submit_url(&mut self, ctx: &egui::Context) {
        let url = self.auth_url_input.trim().to_owned();
        if url.is_empty() {
            self.set_status("Paste the redirect URL first.");
            return;
        }
        let state = self.backend.state.clone();
        self.backend.fire_msg(ctx, "save redirect URL", async move {
            shell::commands::submit_auth_url(&state, url)
        });
        // Same optimistic clear as a direct MUT paste.
        self.auth.expired = false;
        self.auth.probe_dirty = true;
    }

    pub fn auth_logout(&mut self, ctx: &egui::Context) {
        let state = self.backend.state.clone();
        self.backend.fire_msg(
            ctx,
            "logout",
            async move { shell::commands::logout(&state) },
        );
        self.auth.signed_in = Some(false);
        self.auth.expired = false;
        self.auth.probe_dirty = true;
    }

    /// Consume finished auth calls; start the probes while dirty.
    fn tick_auth(&mut self, ctx: &egui::Context) {
        self.auth.probe.poll();
        self.auth.token_probe.poll();
        self.auth.signin.poll();

        // A backend call was answered with 401: explain it instead of
        // letting the raw status line stand in as an error message.
        if self.backend.take_auth_expired() {
            self.on_auth_rejected();
        }

        if let Some(signed) = self.auth.probe.value.take() {
            self.auth.signed_in = Some(signed);
        }
        if let Some(err) = self.auth.probe.error.take() {
            self.auth.signed_in = Some(false);
            self.log_dbg(format!("auth state: {err}"));
        }
        if let Some(tok) = self.auth.token_probe.value.take() {
            self.auth.token_status = Some(tok);
        }
        if let Some(msg) = self.auth.signin.value.take() {
            self.auth.expired = false;
            self.set_status(&msg);
            self.log(msg);
            self.auth.probe_dirty = true;
        }
        if let Some(err) = self.auth.signin.error.take() {
            self.set_status(&err);
            self.log(err);
        }

        if self.auth.probe_dirty
            && !self.auth.probe.busy()
            && !self.auth.token_probe.busy()
            && !self.auth.signin.busy()
        {
            self.auth.probe_dirty = false;
            let state = self.backend.state.clone();
            let rx = self
                .backend
                .call(ctx, async move { shell::commands::auth_state(&state) });
            self.auth.probe.start(rx);
            let state = self.backend.state.clone();
            let rx = self.backend.call(
                ctx,
                async move { shell::commands::token_status(&state).await },
            );
            self.auth.token_probe.start(rx);
        }
    }

    /// A backend call was rejected with 401: work out *why* in plain
    /// terms — an expired developer token fixes itself (retry is enough),
    /// an expired developer *env* key needs the user, and everything else
    /// means Apple no longer accepts the Music-User-Token.
    fn on_auth_rejected(&mut self) {
        use shell::commands::AuthFailure;
        let state = self.backend.state.clone();
        match shell::commands::classify_auth_failure(&state) {
            // Cache already dropped by classify; next call re-scrapes.
            AuthFailure::DevTokenRefreshed => {
                self.set_status(
                    "Apple access token expired — refreshed automatically. Retry the action.",
                );
                self.log("401: expired developer token — cache dropped, will re-fetch");
            }
            AuthFailure::EnvTokenExpired => {
                self.set_status(
                    "APPLE_MUSIC_DEVELOPER_TOKEN has expired — renew it (or unset it to use \
                     the automatic token).",
                );
                self.log("401: APPLE_MUSIC_DEVELOPER_TOKEN expired — renew the env key");
            }
            AuthFailure::SessionExpired => {
                // The probe below still finds the (rejected) MUT, so the
                // `expired` flag — not `signed_in` — is what drives the UI.
                self.auth.expired = true;
                self.set_status("Your Apple Music session has expired — sign in again.");
                self.log("401: developer token still valid → Apple rejected the MUT");
            }
        }
        self.auth.probe_dirty = true;
    }

    /// Red banner above the view: the MUT Apple stopped accepting, with a
    /// one-click way back to the sign-in card.
    fn render_auth_banner(&mut self, ui: &mut egui::Ui) {
        egui::Frame::new()
            .fill(c::PANEL2)
            .corner_radius(egui::CornerRadius::from(8.0))
            .inner_margin(Margin::symmetric(14, 10))
            .stroke(Stroke::new(1.0, c::ACCENT2))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Your Apple Music session has expired.")
                        .strong()
                        .size(14.0)
                        .color(c::ACCENT2),
                );
                ui.label(
                    RichText::new(
                        "Apple rejected the saved login — sign in again to keep browsing \
                         your library.",
                    )
                    .size(13.0)
                    .color(c::TEXT),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("Sign in again").clicked() {
                        self.auth.expired = false;
                        self.go(View::Settings);
                    }
                    if ui.button("Dismiss").clicked() {
                        self.auth.expired = false;
                    }
                });
            });
        ui.add_space(10.0);
    }

    fn update_due(&self) -> bool {
        match self.update.last_check {
            None => self.update.booted.elapsed() >= Duration::from_secs(3),
            Some(at) => at.elapsed() >= Duration::from_secs(24 * 60 * 60),
        }
    }

    pub(crate) fn update_busy(&self) -> bool {
        self.update.check.busy()
            || self.update.download.busy()
            || self.update.apply.busy()
            || self.update.phase != UpdatePhase::Idle
    }

    fn spawn_update_check(&mut self, ctx: &egui::Context, manual: bool) {
        if self.update_busy() {
            return;
        }
        self.update.manual = manual;
        self.update.last_check = Some(Instant::now());
        if manual {
            self.update.status = "Checking…".into();
            self.update.dismissed_tag = None;
        }
        let current = env!("CARGO_PKG_VERSION").to_owned();
        let rx = self.backend.call(ctx, async move {
            shell::commands::check_for_update(&current).await
        });
        self.update.check.start(rx);
    }

    pub(crate) fn update_status(&self) -> &str {
        &self.update.status
    }

    /// Settings → Updates → Check now. Runs even when auto-check is off.
    pub(crate) fn check_for_update_now(&mut self, ctx: &egui::Context) {
        self.spawn_update_check(ctx, true);
    }

    fn tick_updates(&mut self, ctx: &egui::Context) {
        self.update.check.poll();
        self.update.download.poll();
        self.update.apply.poll();

        if let Some(found) = self.update.check.value.take() {
            let manual = self.update.manual;
            self.update.manual = false;
            match found {
                Some(info) => {
                    let tag = info.tag.clone();
                    self.update.available = Some(info);
                    if manual {
                        // Check now is an explicit request, so a previous
                        // "Skip this version" should not keep hiding it.
                        if self.settings.skipped_version.as_deref() == Some(tag.as_str()) {
                            self.settings.skipped_version = None;
                        }
                        self.update.dismissed_tag = None;
                        self.update.status = format!("{tag} is available.");
                    }
                }
                None => {
                    self.update.available = None;
                    if manual {
                        self.update.status = "You're up to date.".into();
                    }
                }
            }
        }
        if let Some(err) = self.update.check.error.take() {
            let manual = self.update.manual;
            self.update.manual = false;
            if manual {
                self.update.status = err;
            } else {
                self.log_dbg(format!("update check: {err}"));
            }
        }

        if self.update.phase == UpdatePhase::Downloading {
            if let Some(path) = self.update.download.value.take() {
                self.begin_install(ctx, path);
            } else if let Some(err) = self.update.download.error.take() {
                self.update.cancel.store(false, Ordering::Relaxed);
                self.update.phase = UpdatePhase::Idle;
                if err != shell::updater::CANCELLED {
                    self.update.status = err.clone();
                    self.log(format!("update: {err}"));
                }
            }
        }

        if self.update.phase == UpdatePhase::Installing {
            if self.update.apply.value.take().is_some() {
                if matches!(
                    self.update.install,
                    shell::updater::InstallKind::WindowsNsis { .. }
                ) {
                    // Spawned means the wizard is open, not that the new
                    // exe is in place. Closing here quits before the copy
                    // and the finish page then starts the old binary.
                    self.update.phase = UpdatePhase::InstallerOpen;
                    self.update.status =
                        "Installer opened. Sonora will close when the new files are copied.".into();
                } else {
                    // The helper is already waiting. Close on this thread so
                    // glutin can unbind EGL while the display still exists;
                    // `process::exit` from the install task panics with
                    // "EGL Api couldn't be bound anymore."
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            } else if let Some(err) = self.update.apply.error.take() {
                self.update.phase = UpdatePhase::Idle;
                self.update.status = err.clone();
                self.log(format!("update: {err}"));
            }
        }

        if self.settings.check_updates && !self.update_busy() && self.update_due() {
            self.spawn_update_check(ctx, false);
        }
        if self.update.phase != UpdatePhase::Idle {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn update_banner_visible(&self) -> bool {
        let Some(info) = &self.update.available else {
            return false;
        };
        if self.settings.skipped_version.as_deref() == Some(info.tag.as_str()) {
            return false;
        }
        if self.update.phase == UpdatePhase::Idle
            && self.update.dismissed_tag.as_deref() == Some(info.tag.as_str())
        {
            return false;
        }
        true
    }

    fn open_update_page(&mut self) {
        let url = self
            .update
            .available
            .as_ref()
            .map(|info| info.html_url.clone())
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| shell::updater::RELEASES_PAGE.to_string());
        if let Err(err) = shell::open_url(url) {
            self.update.status = err;
        }
    }

    /// "Update" from the banner. A playing track confirms first.
    pub(crate) fn begin_update(&mut self, ctx: &egui::Context) {
        if !self.update.install.can_apply() {
            self.open_update_page();
            return;
        }
        if self.update.phase != UpdatePhase::Idle {
            return;
        }
        if self.player.clock.is_playing() {
            self.catalog.dialog = Some(Dialog::ConfirmUpdate);
            return;
        }
        self.start_update_download(ctx);
    }

    pub(crate) fn start_update_download(&mut self, ctx: &egui::Context) {
        let Some(info) = self.update.available.clone() else {
            return;
        };
        if !self.update.install.can_apply() || self.update.phase != UpdatePhase::Idle {
            return;
        }
        self.update.bytes.store(0, Ordering::Relaxed);
        self.update.total.store(0, Ordering::Relaxed);
        self.update.cancel.store(false, Ordering::Relaxed);
        self.update.phase = UpdatePhase::Downloading;
        self.update.status.clear();
        let kind = self.update.install.clone();
        let bytes = Arc::clone(&self.update.bytes);
        let total = Arc::clone(&self.update.total);
        let cancel = Arc::clone(&self.update.cancel);
        let rx = self.backend.call(ctx, async move {
            shell::updater::download_for(&info, &kind, &bytes, &total, &cancel).await
        });
        self.update.download.start(rx);
    }

    fn begin_install(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.update.phase = UpdatePhase::Installing;
        let kind = self.update.install.clone();
        let rx = self.backend.call(ctx, async move {
            // One beat so the banner can paint "Installing…" before quit.
            tokio::time::sleep(Duration::from_millis(200)).await;
            tokio::task::spawn_blocking(move || shell::updater::install_and_restart(&kind, &path))
                .await
                .map_err(|e| e.to_string())?
        });
        self.update.apply.start(rx);
    }

    fn render_update_banner(&mut self, ui: &mut egui::Ui) {
        let Some(tag) = self.update.available.as_ref().map(|info| info.tag.clone()) else {
            return;
        };
        let can_apply = self.update.install.can_apply();
        let phase = self.update.phase;
        let got = self.update.bytes.load(Ordering::Relaxed);
        let total = self.update.total.load(Ordering::Relaxed);
        let cancelling = self.update.cancel.load(Ordering::Relaxed);
        let ctx = ui.ctx().clone();

        egui::Frame::new()
            .fill(c::PANEL2)
            .corner_radius(egui::CornerRadius::from(8.0))
            .inner_margin(Margin::symmetric(14, 10))
            .stroke(Stroke::new(1.0, c::ACCENT2))
            .show(ui, |ui| {
                let title = match phase {
                    UpdatePhase::Downloading => match got.saturating_mul(100).checked_div(total) {
                        Some(pct) => format!("Downloading… {}%", pct.min(100)),
                        None => "Downloading…".to_string(),
                    },
                    UpdatePhase::Installing => "Installing…".to_string(),
                    UpdatePhase::InstallerOpen => {
                        "Installer opened. Sonora will close when the new files are copied."
                            .to_string()
                    }
                    UpdatePhase::Idle => format!("Sonora {tag} is available."),
                };
                ui.label(RichText::new(title).strong().size(14.0).color(c::ACCENT2));
                if phase == UpdatePhase::Idle && !can_apply {
                    ui.label(
                        RichText::new(
                            "This install is updated from the release page (package manager, \
                             Flatpak, or a read-only copy).",
                        )
                        .size(13.0)
                        .color(c::TEXT),
                    );
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| match phase {
                    UpdatePhase::Downloading => {
                        if ui
                            .add_enabled(!cancelling, egui::Button::new("Cancel"))
                            .clicked()
                        {
                            self.update.cancel.store(true, Ordering::Relaxed);
                        }
                    }
                    UpdatePhase::Installing | UpdatePhase::InstallerOpen => {}
                    UpdatePhase::Idle if can_apply => {
                        if ui.button("Update").clicked() {
                            self.begin_update(&ctx);
                        }
                        if ui.button("Release notes").clicked() {
                            let body = self
                                .update
                                .available
                                .as_ref()
                                .map(|info| info.notes.clone())
                                .unwrap_or_default();
                            self.catalog.dialog = Some(Dialog::ReleaseNotes { body });
                        }
                        if ui.button("Not now").clicked() {
                            self.update.dismissed_tag = Some(tag.clone());
                        }
                        if ui.button("Skip this version").clicked() {
                            self.settings.skipped_version = Some(tag.clone());
                            crate::store::save_if_changed(&self.settings, &mut self.settings_saved);
                        }
                    }
                    UpdatePhase::Idle => {
                        if ui.button("Open release page").clicked() {
                            self.open_update_page();
                        }
                    }
                });
            });
        ui.add_space(10.0);
    }

    /// off → loop-one → loop queue → infinite queue → shuffle → off.
    /// The modes are mutually exclusive: entering one leaves the others.
    pub fn cycle_mode(&mut self) {
        if self.jam.is_guest() && !self.jam.applying {
            self.set_status("Only the host can change playback mode.");
            return;
        }
        if self.settings.loop_one {
            self.settings.loop_one = false;
            self.settings.loop_queue = true;
            self.set_status("Looping the queue");
        } else if self.settings.loop_queue {
            self.settings.loop_queue = false;
            self.settings.infinite = true;
            self.player.cancel_radio_retry();
            self.player.arm_radio();
            self.set_status("Infinite queue on");
        } else if self.settings.infinite {
            self.settings.infinite = false;
            // A pending radio-fill retry must not fire under the new
            // mode (same as toggling the ∞ checkbox off).
            self.player.cancel_radio_retry();
            self.set_shuffle(true);
        } else if self.settings.shuffle {
            self.set_shuffle(false);
        } else {
            self.settings.loop_one = true;
            self.set_status("Looping the current track");
        }
        self.sync_jam_host();
        self.log("mode cycle");
    }

    // -- chrome -------------------------------------------------------------

    fn render_topbar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("topbar")
            .frame(
                egui::Frame::new()
                    .fill(c::BG)
                    .inner_margin(Margin::symmetric(16, 12)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                let mut run = false;
                let mut hist: Option<SearchHistAct> = None;
                // `horizontal` sizes to the controls. `with_layout` would
                // take the whole panel, and a gap after that grows it forever.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let button_w = 104.0;
                    let gap = 10.0;
                    let field_w = (ui.available_width() - button_w - gap).max(160.0);
                    // Pill chrome is margin plus the 1px stroke, on both sides.
                    let content_w = (field_w - 26.0).max(100.0);
                    let shown = egui::Frame::NONE
                        .fill(c::PANEL2)
                        .stroke(Stroke::new(1.0, c::LINE))
                        .corner_radius(CornerRadius::from(20.0))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(content_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let (icon_rect, _) =
                                    ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                                icons::search(ui.painter(), icon_rect, c::DIM);
                                let reserve = if self.search_input.is_empty() {
                                    0.0
                                } else {
                                    22.0 + 8.0
                                };
                                let edit_w = (ui.available_width() - reserve).max(48.0);
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut self.search_input)
                                        .id(search_id())
                                        .hint_text("Search songs, albums, playlists\u{2026}")
                                        .desired_width(edit_w)
                                        .frame(egui::Frame::NONE)
                                        .margin(Margin::symmetric(2, 2)),
                                );
                                if !self.search_input.is_empty()
                                    && icons::button(
                                        ui,
                                        vec2(22.0, 22.0),
                                        icons::close,
                                        "Clear search",
                                    )
                                    .clicked()
                                {
                                    self.search_input.clear();
                                    resp.request_focus();
                                }
                                resp
                            })
                            .inner
                        });
                    let edit = shown.inner;
                    if edit.has_focus() {
                        ui.painter().rect_stroke(
                            shown.response.rect,
                            CornerRadius::from(20.0),
                            Stroke::new(1.5, c::ACCENT),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let search_btn = egui::Button::new(
                        RichText::new("Search")
                            .color(c::WHITE)
                            .font(fonts::strong_font(14.0)),
                    )
                    .fill(c::ACCENT)
                    .corner_radius(CornerRadius::from(20.0))
                    .min_size(vec2(button_w, 40.0));
                    if ui
                        .add(search_btn)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        run = true;
                    }
                    // A click on a row blurs the field before this pass, so
                    // the list has to stay open from the previous frame or
                    // the click lands on nothing. Escape closes it in
                    // `handle_keys` so one keypress only peels one layer.
                    if edit.has_focus() && !self.search_history.is_empty() {
                        self.search_history_open = true;
                    }
                    if self.search_history_open {
                        let history = self.search_history.clone();
                        let typed = self.search_input.clone();
                        let mut open = self.search_history_open;
                        self.show_search_history(
                            &shown.response,
                            &history,
                            &typed,
                            &mut open,
                            &mut hist,
                        );
                        self.search_history_open = open;
                    }
                    if edit.lost_focus() && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter)) {
                        run = true;
                    }
                });

                ui.add_space(12.0);
                // hairline under the bar, below the gap
                let r = ui.min_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(r.left(), r.bottom() - 0.5),
                        Pos2::new(r.right(), r.bottom() - 0.5),
                    ],
                    Stroke::new(1.0, c::LINE),
                );

                if run || hist.is_some() {
                    self.search_history_open = false;
                }
                if run {
                    self.run_search();
                }
                if let Some(act) = hist {
                    self.apply_search_history(ui.ctx(), act);
                }
            });
    }

    /// Decode the bundled app icon once and keep it as an egui texture.
    /// The same PNG is used for the window icon and the tray icon.
    fn brand_icon(ctx: &egui::Context) -> Option<egui::TextureHandle> {
        let img = image::load_from_memory(include_bytes!("../icons/128x128.png")).ok()?;
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [width as usize, height as usize],
            rgba.as_raw(),
        );
        Some(ctx.load_texture("sonora-brand", image, egui::TextureOptions::default()))
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let screen_w = ui.ctx().content_rect().width();
        let side_w = if screen_w < 860.0 {
            (screen_w * 0.22).clamp(148.0, 200.0)
        } else {
            (screen_w * 0.18).clamp(180.0, 248.0)
        };
        egui::Panel::left("sidebar")
            .exact_size(side_w)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(c::PANEL).inner_margin(14.0))
            .show(ui, |ui| {
                // brand — the real app mark, not a generic music glyph.
                if self.brand_icon.is_none() {
                    self.brand_icon = Self::brand_icon(ui.ctx());
                }
                ui.horizontal(|ui| {
                    if let Some(icon) = &self.brand_icon {
                        ui.add(egui::Image::from_texture(icon).max_size(vec2(22.0, 22.0)));
                    } else {
                        // The bundled icon is always present; keep a
                        // cheap fallback rather than panicking the UI.
                        ui.label(
                            RichText::new("♪")
                                .font(fonts::strong_font(20.0))
                                .color(c::ACCENT),
                        );
                    }
                    ui.label(
                        RichText::new("Sonora")
                            .font(fonts::strong_font(20.0))
                            .color(c::TEXT),
                    );
                });
                ui.add_space(6.0);

                // nav
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 4.0);
                    let items = [
                        (View::Browse, "Browse", icons::house as NavIcon),
                        (View::Playlists, "Playlists", icons::playlist as NavIcon),
                        (View::Downloads, "Downloads", icons::download as NavIcon),
                        (View::Files, "Files", icons::folder as NavIcon),
                        (View::Lyrics, "Lyrics", icons::microphone as NavIcon),
                        (View::Settings, "Settings", icons::gear as NavIcon),
                    ];
                    for (view, label, icon) in items {
                        let selected = self.view == view;
                        if nav_button(ui, label, selected, icon).clicked() {
                            self.go(view);
                        }
                    }
                });

                ui.add_space(10.0);
                ui.label(RichText::new(&self.status).size(12.0).color(c::DIM));
                if self.library.status.running {
                    ui.label(
                        RichText::new(format!(
                            "Downloading {}/{}",
                            self.library.status.done + self.library.status.failed,
                            self.library.status.total
                        ))
                        .size(12.0)
                        .color(c::DIM),
                    );
                } else if self.library.status.failed > 0 {
                    let line = match &self.library.status.last_error {
                        Some(err) => format!("{} failed — {err}", self.library.status.failed),
                        None => format!("{} downloads failed", self.library.status.failed),
                    };
                    ui.label(RichText::new(line).size(12.0).color(c::ACCENT2));
                }
                ui.add_space(10.0);

                // Activity section
                section_line(ui);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("ACTIVITY")
                            .font(fonts::strong_font(12.0))
                            .color(c::DIM),
                    );
                    ui.checkbox(&mut self.settings.debug, "debug");
                });
                if self.settings.debug {
                    self.activity_log(ui);
                }

                ui.add_space(8.0);
                ui.label(RichText::new(BUILD).size(11.0).color(c::DIM));
                let (signed, signed_color) = if self.auth.expired {
                    ("Session expired", c::ACCENT2)
                } else {
                    (
                        match self.auth.signed_in {
                            Some(true) => "Signed in",
                            Some(false) => "Not signed in",
                            None => "…",
                        },
                        c::DIM,
                    )
                };
                ui.label(RichText::new(signed).size(12.0).color(signed_color));
            });
    }

    fn activity_log(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("activity")
            .max_height(150.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for row in &self.activity {
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        &format!("{} ", row.stamp),
                        0.0,
                        egui::TextFormat {
                            font_id: fonts::body_font(11.0),
                            color: c::DIM,
                            ..Default::default()
                        },
                    );
                    job.append(
                        &row.text,
                        0.0,
                        egui::TextFormat {
                            font_id: fonts::body_font(11.0),
                            color: if row.dbg { c::DIM } else { c::TEXT },
                            ..Default::default()
                        },
                    );
                    ui.add(egui::Label::new(job));
                }
            });
    }

    fn render_playerbar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("playerbar")
            .frame(
                egui::Frame::new()
                    .fill(c::PANEL)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                // The content rect sits inside the panel margin, so a line
                // at its top lands on the cover. Draw on the panel's outer
                // edge and span the full window width.
                let content = ui.max_rect();
                let outer = content.expand2(vec2(14.0, 10.0));
                ui.painter().line_segment(
                    [outer.left_top(), outer.right_top()],
                    Stroke::new(1.0, c::LINE),
                );

                let width = ui.available_width();
                let narrow = width < 720.0;
                let bar_h = if narrow { 64.0 } else { 78.0 };
                let (bar, _) = ui.allocate_exact_size(vec2(width, bar_h), Sense::hover());
                // Right column has to fit jam, queue, speaker, slider and
                // fullscreen without spilling into the seek bar.
                let right_w = if narrow { 232.0 } else { 288.0 };
                let cover = if narrow { 48.0 } else { 64.0 };
                let left_w = if narrow { cover } else { 300.0 };
                let cluster_w = bar.width() - left_w - right_w - 24.0;
                let mut cluster =
                    egui::Rect::from_center_size(bar.center(), vec2(cluster_w, bar_h));
                let left_limit = bar.left() + left_w + 8.0;
                let right_limit = bar.right() - right_w - 8.0;
                if cluster.width() > right_limit - left_limit {
                    cluster = egui::Rect::from_min_max(
                        egui::pos2(left_limit, bar.top()),
                        egui::pos2(right_limit, bar.bottom()),
                    );
                } else if cluster.left() < left_limit {
                    cluster = cluster.translate(vec2(left_limit - cluster.left(), 0.0));
                } else if cluster.right() > right_limit {
                    cluster = cluster.translate(vec2(right_limit - cluster.right(), 0.0));
                }

                let mut left_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_size(
                            bar.left_top(),
                            vec2(left_w, bar_h),
                        ))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                {
                    let ui = &mut left_ui;
                    let (cover_rect, _) =
                        ui.allocate_exact_size(vec2(cover, cover), Sense::hover());
                    let bar_art = self.current_art();
                    let bar_fallback = self.current_art_local();
                    let art_px = 128;
                    if let Some(url) = &bar_art {
                        self.covers.pin(url, art_px);
                    }
                    if let Some(url) = &bar_fallback {
                        self.covers.pin(url, art_px);
                    }
                    let bar_cover = bar_art.as_deref().and_then(|url| {
                        self.covers.get_fallback(
                            ui.ctx(),
                            &self.backend,
                            url,
                            bar_fallback.as_deref(),
                            art_px,
                        )
                    });
                    if self.player.mix_vis.active {
                        let blend = widgets::mix_art_in(self.player.mix_vis.progress);
                        let from_tex = self
                            .player
                            .mix_vis
                            .from_art
                            .as_deref()
                            .and_then(|u| self.covers.get(ui.ctx(), &self.backend, u, art_px))
                            .or_else(|| bar_cover.clone());
                        let to_tex = self
                            .player
                            .mix_vis
                            .to_art
                            .as_deref()
                            .and_then(|u| self.covers.get(ui.ctx(), &self.backend, u, art_px));
                        if let Some(tex) = &from_tex {
                            widgets::paint_cover_alpha(
                                ui.painter(),
                                cover_rect,
                                tex,
                                8.0,
                                1.0 - blend,
                            );
                        }
                        if let Some(tex) = &to_tex {
                            widgets::paint_cover_alpha(ui.painter(), cover_rect, tex, 8.0, blend);
                        } else if from_tex.is_none() {
                            ui.painter().rect_filled(
                                cover_rect,
                                egui::CornerRadius::from(8.0),
                                c::PANEL2,
                            );
                            icons::music_note(ui.painter(), cover_rect, c::DIM);
                        }
                    } else if let Some(tex) = &bar_cover {
                        crate::widgets::paint_cover(ui.painter(), cover_rect, tex, 8.0);
                    } else {
                        ui.painter().rect_filled(
                            cover_rect,
                            egui::CornerRadius::from(8.0),
                            c::PANEL2,
                        );
                        icons::music_note(ui.painter(), cover_rect, c::DIM);
                    }

                    // Title flips in a short window; artwork dissolves on its own curve.
                    let (title, artist, album, meta_alpha) = if self.player.mix_vis.active {
                        let p = self.player.mix_vis.progress;
                        let out_a = widgets::mix_title_out(p);
                        let in_a = widgets::mix_title_in(p);
                        if out_a >= in_a {
                            (
                                self.player.mix_vis.from_title.clone(),
                                self.player.mix_vis.from_artist.clone(),
                                self.player.mix_vis.from_album.clone(),
                                out_a,
                            )
                        } else {
                            (
                                self.player.mix_vis.to_title.clone(),
                                self.player.mix_vis.to_artist.clone(),
                                self.player.mix_vis.to_album.clone(),
                                in_a,
                            )
                        }
                    } else {
                        let (t, a, al) = self.now_meta();
                        (t, a, al, 1.0)
                    };
                    let title = (!title.is_empty()).then_some(title);
                    let artist = (!artist.trim().is_empty()).then_some(artist);
                    let album = (!album.trim().is_empty()).then_some(album);
                    let text_col = c::TEXT.gamma_multiply(meta_alpha);
                    let dim_col = c::DIM.gamma_multiply(meta_alpha);
                    let meta_w = (left_w - cover - ui.spacing().item_spacing.x).max(0.0);
                    if meta_w > 40.0 {
                        ui.allocate_ui_with_layout(
                            vec2(meta_w, cover),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| match title {
                                Some(t) => {
                                    ui.add_space(4.0);
                                    Self::marquee_line(
                                        ui,
                                        &t,
                                        fonts::strong_font(14.0),
                                        text_col,
                                        meta_w,
                                        None,
                                    );
                                    if let Some(a) = &artist {
                                        let clicked = if widgets::artist_names(a).len() > 1 {
                                            widgets::artist_links(
                                                ui,
                                                a,
                                                fonts::body_font(12.0),
                                                dim_col,
                                            )
                                        } else if Self::marquee_line(
                                            ui,
                                            a,
                                            fonts::body_font(12.0),
                                            dim_col,
                                            meta_w,
                                            Some("Open artist"),
                                        ) {
                                            Some(a.clone())
                                        } else {
                                            None
                                        };
                                        if let Some(name) = clicked {
                                            let ctx = ui.ctx().clone();
                                            self.open_artist_by_name(&ctx, &name);
                                        }
                                    }
                                    if let Some(album_name) = &album {
                                        if Self::marquee_line(
                                            ui,
                                            album_name,
                                            fonts::body_font(11.0),
                                            dim_col,
                                            meta_w,
                                            Some("Open album"),
                                        ) {
                                            let ctx = ui.ctx().clone();
                                            let artist = artist.as_deref().unwrap_or("");
                                            self.open_album_by_name(&ctx, artist, album_name);
                                        }
                                    }
                                }
                                None => {
                                    ui.add_space(cover * 0.28);
                                    ui.label(
                                        RichText::new("Not playing.")
                                            .font(fonts::strong_font(14.0))
                                            .color(c::TEXT),
                                    );
                                }
                            },
                        );
                    }
                }

                // Buttons and the seek bar share one centered column, so
                // the cluster stays under the buttons instead of sliding
                // toward whichever side column is wider.
                self.render_transport(ui, cluster.center().x, cluster.top() + 22.0);
                let seek_rect = egui::Rect::from_min_max(
                    egui::pos2(cluster.left(), cluster.top() + 46.0),
                    cluster.right_bottom(),
                );
                let mut seek_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(seek_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                {
                    let ui = &mut seek_ui;
                    let (pos_ms, dur_ms) = match &self.player.report {
                        Some(r) if r.track_id.is_some() => (self.player.clock.est(), r.duration_ms),
                        _ => self.player.restored.unwrap_or((0, 0)),
                    };
                    ui.horizontal(|ui| {
                        if self.player.mix_vis.active {
                            ui.label(RichText::new("Mixing").size(12.0).strong().color(c::TEXT));
                            let time_w = 46.0;
                            let seek_w = (seek_rect.width()
                                - time_w * 2.0
                                - ui.spacing().item_spacing.x * 2.0)
                                .max(24.0);
                            let (bar_rect, _) =
                                ui.allocate_exact_size(vec2(seek_w, 16.0), Sense::hover());
                            let t = ui.input(|i| i.time);
                            widgets::paint_mixing_bar(ui.painter(), bar_rect, t);
                            // Invisible duration keeps the bar from jumping when the mix ends.
                            ui.label(
                                RichText::new(widgets::fmt_time(0))
                                    .size(12.0)
                                    .color(egui::Color32::TRANSPARENT)
                                    .monospace(),
                            );
                        } else {
                            ui.label(
                                RichText::new(widgets::fmt_time(pos_ms))
                                    .size(12.0)
                                    .color(c::DIM)
                                    .monospace(),
                            );
                            let time_w = 42.0;
                            let seek_w = (seek_rect.width()
                                - time_w * 2.0
                                - ui.spacing().item_spacing.x * 2.0)
                                .max(24.0);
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
                                    egui::Slider::new(&mut self.seek, 0.0..=1000.0)
                                        .show_value(false),
                                );
                                // Named for screen readers / `get_by_label` (a bare
                                // slider is an input with no accessible name).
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
                    });
                }

                let vol_w = if narrow { 56.0 } else { 80.0 };
                let mut right_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_size(
                            egui::pos2(bar.right() - right_w, bar.top()),
                            vec2(right_w, bar_h),
                        ))
                        .layout(egui::Layout::right_to_left(egui::Align::Center)),
                );
                {
                    let ui = &mut right_ui;
                    // Allocated right-to-left: fullscreen on the window edge,
                    // then volume, then the queue button.
                    let fs_tip = if self.fullscreen {
                        "Exit fullscreen"
                    } else {
                        "Fullscreen"
                    };
                    if icons::button(ui, vec2(30.0, 30.0), icons::fullscreen, fs_tip).clicked() {
                        let ctx = ui.ctx().clone();
                        self.toggle_fullscreen(&ctx);
                    }
                    ui.scope(|ui| {
                        ui.spacing_mut().slider_width = vol_w;
                        ui.add(
                            egui::Slider::new(&mut self.settings.volume, 0.0..=100.0)
                                .show_value(false),
                        )
                        .on_hover_text("Volume");
                    });
                    let (vol_icon, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                    icons::volume(ui.painter(), vol_icon, c::TEXT);
                    let drawer_open = self.settings.queue_open || self.settings.jam_open;
                    let queue_active = drawer_open && !self.jam.show_jam;
                    if icons::button_active(
                        ui,
                        vec2(30.0, 30.0),
                        icons::queue_list,
                        "Queue",
                        queue_active,
                    )
                    .clicked()
                    {
                        self.toggle_queue_drawer();
                    }
                    let jam_live = self.jam.live();
                    let jam_busy = self.jam.busy();
                    let jam_active = jam_live || jam_busy || (drawer_open && self.jam.show_jam);
                    let jam_tip = if jam_live {
                        let n = self.jam.participants.len().max(1);
                        if n == 1 {
                            "Jam · 1 listening"
                        } else {
                            "Jam · Live"
                        }
                    } else if jam_busy {
                        "Jam · Connecting…"
                    } else {
                        "Start or join a jam"
                    };
                    let jam_btn = icons::button_active(
                        ui,
                        vec2(30.0, 30.0),
                        icons::users,
                        jam_tip,
                        jam_active,
                    );
                    if jam_live {
                        let count = self.jam.participants.len().max(1);
                        let label = if count > 9 {
                            "9+".to_string()
                        } else {
                            count.to_string()
                        };
                        let center =
                            egui::pos2(jam_btn.rect.right() - 4.0, jam_btn.rect.top() + 5.0);
                        let r = if count > 9 { 8.0 } else { 7.0 };
                        ui.painter()
                            .circle(center, r, c::ACCENT, Stroke::new(1.5, c::PANEL));
                        ui.painter().text(
                            center,
                            egui::Align2::CENTER_CENTER,
                            label,
                            fonts::strong_font(9.0),
                            c::WHITE,
                        );
                    } else if jam_busy {
                        let t = ui.ctx().input(|i| i.time);
                        let alpha = ((t * 4.0).sin() * 0.35 + 0.65).clamp(0.25, 1.0);
                        let dot = c::ACCENT.gamma_multiply(alpha as f32);
                        let center =
                            egui::pos2(jam_btn.rect.right() - 4.0, jam_btn.rect.top() + 5.0);
                        ui.painter()
                            .circle(center, 4.5, dot, Stroke::new(1.5, c::PANEL));
                        ui.ctx().request_repaint();
                    }
                    if jam_btn.clicked() {
                        self.toggle_jam_drawer();
                    }
                }
            });
    }

    /// Title or artist that scrolls like an LED strip when it doesn't fit.
    /// `tip` makes the line a link (artist or album in the player bar).
    fn marquee_line(
        ui: &mut egui::Ui,
        text: &str,
        font: egui::FontId,
        color: egui::Color32,
        width: f32,
        tip: Option<&str>,
    ) -> bool {
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_owned(), font.clone(), color);
        let text_w = galley.size().x;
        let height = galley.size().y.max(14.0);
        let sense = if tip.is_some() {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, resp) = ui.allocate_exact_size(vec2(width, height), sense);
        let resp = if let Some(tip) = tip {
            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip)
        } else {
            resp
        };
        let color = if tip.is_some() && resp.hovered() {
            c::ACCENT2
        } else {
            color
        };
        let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
        if tip.is_some() && resp.hovered() {
            let underline_w = text_w.min(width);
            ui.painter().line_segment(
                [
                    rect.left_bottom(),
                    egui::pos2(rect.left() + underline_w, rect.bottom()),
                ],
                Stroke::new(1.0, color),
            );
        }
        if text_w <= width + 1.0 {
            ui.painter().galley(rect.left_top(), galley, color);
            return resp.clicked();
        }
        let gap = 40.0;
        let cycle = text_w + gap;
        let shift = ((ui.input(|i| i.time) * 36.0) % f64::from(cycle)) as f32;
        let painter = ui.painter().with_clip_rect(rect);
        painter.galley(
            egui::pos2(rect.left() - shift, rect.top()),
            galley.clone(),
            color,
        );
        painter.galley(
            egui::pos2(rect.left() - shift + cycle, rect.top()),
            galley,
            color,
        );
        ui.ctx().request_repaint();
        resp.clicked()
    }

    /// Previous / play / next / mode, pinned to the horizontal center of
    /// the player bar (not the column left over after the title).
    fn render_transport(&mut self, ui: &mut egui::Ui, center_x: f32, center_y: f32) {
        let gap = ui.spacing().item_spacing.x;
        let cluster_w = 34.0 + 38.0 + 34.0 + 34.0 + gap * 3.0;
        let rect =
            egui::Rect::from_center_size(egui::pos2(center_x, center_y), vec2(cluster_w, 40.0));
        let mut commands = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let ui = &mut commands;
        let have = self.player.report.is_some() || !self.player.queue.is_empty();
        ui.add_enabled_ui(have, |ui| {
            if icons::button(ui, vec2(34.0, 34.0), icons::previous, "Previous").clicked() {
                let ctx = ui.ctx().clone();
                self.on_prev(&ctx);
            }
            let playing = self
                .player
                .report
                .as_ref()
                .map(|r| r.playing)
                .unwrap_or(false);
            let pause_resp = if playing {
                icons::button(ui, vec2(38.0, 38.0), icons::pause, "Pause")
            } else {
                icons::button(ui, vec2(38.0, 38.0), icons::play, "Play")
            };
            if pause_resp.clicked() {
                let ctx = ui.ctx().clone();
                self.on_play_pause(&ctx);
            }
            if icons::button(ui, vec2(34.0, 34.0), icons::next, "Next").clicked() {
                let ctx = ui.ctx().clone();
                self.on_next(&ctx);
            }
        });
        let badge = if self.settings.loop_one {
            Some("1")
        } else if self.settings.infinite {
            Some("∞")
        } else {
            None
        };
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
        let (mrect, mresp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
        if mresp.hovered() {
            ui.painter()
                .rect_filled(mrect, egui::CornerRadius::from(17.0), c::PANEL2);
        }
        let mode_on = badge.is_some() || self.settings.loop_queue || self.settings.shuffle;
        let mode_color = if mode_on { c::ACCENT2 } else { c::TEXT };
        if self.settings.shuffle {
            icons::shuffle(ui.painter(), mrect, mode_color);
        } else {
            icons::loop_icon(ui.painter(), mrect, mode_color, badge);
        }
        let mresp = mresp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip);
        if mresp.clicked() {
            self.cycle_mode();
        }
        self.draw_transition_button(ui);
    }

    /// Compact player-bar button + popup for quick transition mode & duration switching.
    fn draw_transition_button(&mut self, ui: &mut egui::Ui) {
        let active = self.settings.transition.mode != shell::TransitionMode::Off;
        let tip = if active {
            if self.settings.transition.mode.uses_duration() {
                format!(
                    "Transitions: {} ({}s)",
                    self.settings.transition.mode.label(),
                    self.settings.transition.clamped_duration_ms() / 1000
                )
            } else {
                format!("Transitions: {}", self.settings.transition.mode.label())
            }
        } else {
            "Transitions: off".to_string()
        };
        let (trect, tresp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
        if tresp.hovered() {
            ui.painter()
                .rect_filled(trect, egui::CornerRadius::from(17.0), c::PANEL2);
        }
        let color = if active { c::ACCENT2 } else { c::TEXT };
        icons::transitions(ui.painter(), trect, color);
        let tresp = tresp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip);
        let popup_id = ui.make_persistent_id("player_bar_transitions_popup");
        if tresp.clicked() {
            egui::Popup::toggle_id(ui.ctx(), popup_id);
        }
        egui::Popup::from_response(&tresp)
            .id(popup_id)
            .open_memory(None)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(210.0);
                ui.label(
                    RichText::new("Track Transitions")
                        .size(13.0)
                        .strong()
                        .color(c::TEXT),
                );
                ui.add_space(4.0);
                for &mode in shell::TransitionMode::ALL {
                    let selected = self.settings.transition.mode == mode;
                    if ui
                        .selectable_label(selected, mode.label())
                        .on_hover_text(mode.description())
                        .clicked()
                    {
                        self.settings.transition.mode = mode;
                    }
                }
                if self.settings.transition.mode.uses_duration() {
                    ui.separator();
                    let mut secs = (self.settings.transition.clamped_duration_ms() as f32) / 1000.0;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Duration").size(12.0).color(c::DIM));
                        ui.spacing_mut().slider_width = 110.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut secs, 1.0..=20.0)
                                    .step_by(0.5)
                                    .suffix("s")
                                    .fixed_decimals(1),
                            )
                            .changed()
                        {
                            self.settings.transition.duration_ms = (secs * 1000.0).round() as u32;
                        }
                    });
                }
            });
    }

    /// Open/close the fullscreen overlay. The overlay always covers the
    /// whole viewport; only the `native_fs` setting additionally asks the
    /// window manager for a true OS fullscreen (old `#fsBtn` + `nativeFs`).
    pub fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        if self.fullscreen {
            self.lyrics.arm_scroll();
            // Shed off-screen Browse/Playlists/Queue covers right away so
            // fullscreen starts with only the active track's art resident.
            self.covers.begin_frame();
            if let Some(a) = self.current_art() {
                self.covers.pin(&a, crate::artwork::DYN_PIXEL_SIZE);
            }
            self.covers.trim_to_pinned();
            shell::trim_allocator();
        } else {
            self.fs.release_textures();
            self.covers.trim_to_pinned();
            shell::trim_allocator();
        }
        self.sync_native_fullscreen(ctx);
        ctx.request_repaint();
    }

    /// Called once from `main` with the real egui context. Deliberately
    /// not called by `new`: the headless tests must never touch D-Bus.
    pub fn init_tray(&mut self, ctx: &egui::Context) {
        self.tray.start(ctx, self.settings.tray_icon);
        self.tray.sync(self.tray_snapshot());
    }

    /// Restore/focus the window from the tray (or after disabling the
    /// setting while hidden).
    fn show_window(&mut self, ctx: &egui::Context) {
        self.window_hidden = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    /// Tray menu contents for this tick. Cheap to build; `Tray::sync`
    /// skips the cross-thread update when nothing changed.
    fn tray_snapshot(&self) -> crate::tray::Snapshot {
        let (title, artist, _album) = self.now_meta();
        let now_playing = if title.is_empty() {
            String::new()
        } else if artist.is_empty() {
            title
        } else {
            format!("{title} — {artist}")
        };
        let playing = self.player.report.as_ref().is_some_and(|r| r.playing);
        let songs = self
            .recent
            .songs
            .iter()
            .map(|e| {
                let label = match (&e.title, &e.artist) {
                    (Some(t), Some(a)) if !a.is_empty() => format!("{t} — {a}"),
                    (Some(t), _) => t.clone(),
                    (None, _) => e.id.clone(),
                };
                crate::tray::RecentItem {
                    id: e.id.clone(),
                    label,
                }
            })
            .collect();
        let playlists = self
            .recent
            .playlists
            .iter()
            .map(|p| crate::tray::RecentItem {
                id: p.id.clone(),
                label: if p.name.is_empty() {
                    p.id.clone()
                } else {
                    p.name.clone()
                },
            })
            .collect();
        crate::tray::Snapshot {
            now_playing,
            playing,
            hidden: self.window_hidden,
            songs,
            playlists,
        }
    }

    /// Remember a track that actually started playing. The queue mirror
    /// carries everything needed to replay it later without a fetch.
    pub(crate) fn note_recent_song(&mut self, entry: &MirrorEntry) {
        let song = crate::store::SessionEntry::from(entry);
        if crate::store::push_recent_song(&mut self.recent, song) {
            crate::store::save_recent(&self.recent);
        }
    }

    /// Remember a playlist the user explicitly started from its page.
    pub(crate) fn note_recent_playlist(&mut self, id: &str, name: &str) {
        let item = crate::store::RecentPlaylist {
            id: id.to_owned(),
            name: name.to_owned(),
        };
        if crate::store::push_recent_playlist(&mut self.recent, item) {
            crate::store::save_recent(&self.recent);
        }
    }

    /// One tray menu activation. All the real work happens here on the UI
    /// thread, reusing the same transport actions as the in-app buttons.
    fn handle_tray_command(&mut self, ctx: &egui::Context, cmd: crate::tray::Command) {
        use crate::tray::Command;
        match cmd {
            Command::Show => self.show_window(ctx),
            Command::Minimize => {
                self.window_hidden = true;
                self.motion.release_all();
                self.fs.release_textures();
                self.covers.trim_to_pinned();
                crate::lyric_text::clear_cache();
                shell::trim_allocator();
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.log("minimized to tray");
            }
            Command::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Command::PlayPause => self.on_play_pause(ctx),
            Command::Previous => self.on_prev(ctx),
            Command::Next => self.on_next(ctx),
            Command::PlaySong(id) => {
                let Some(entry) = self
                    .recent
                    .songs
                    .iter()
                    .find(|e| e.id == id)
                    .cloned()
                    .map(crate::store::SessionEntry::into_mirror)
                else {
                    return;
                };
                self.play_queue(ctx, vec![entry], 0);
            }
            Command::PlayPlaylist(id) => {
                if self.tray_playlist.busy() {
                    return;
                }
                let state = self.backend.state.clone();
                let fetch_id = id.clone();
                let rx = self.backend.call(ctx, async move {
                    shell::commands::get_playlist(&state, fetch_id).await
                });
                self.tray_playlist_id = Some(id);
                self.tray_playlist.start(rx);
            }
        }
    }

    /// Drain tray commands and land their results. Runs in `logic`, so it
    /// keeps working while the window is hidden.
    fn tick_tray(&mut self, ctx: &egui::Context) {
        self.tray.set_enabled(ctx, self.settings.tray_icon);
        if !self.settings.tray_icon && self.window_hidden {
            // Never strand a hidden window when the tray is turned off.
            self.show_window(ctx);
        }
        for cmd in self.tray.poll() {
            self.handle_tray_command(ctx, cmd);
        }
        self.tray_playlist.poll();
        if let Some(detail) = self.tray_playlist.value.take() {
            self.tray_playlist_id = None;
            let entries = self.track_entries(&detail.tracks);
            self.play_queue(ctx, entries, 0);
            self.note_recent_playlist(&detail.playlist.id, &detail.playlist.name);
        } else if let Some(err) = self.tray_playlist.error.take() {
            self.log(format!("tray playlist: {err}"));
            // A deleted/private playlist should not stay in the menu
            // forever: drop it so the next click offers the next item.
            if let Some(id) = self.tray_playlist_id.take() {
                let before = self.recent.playlists.len();
                self.recent.playlists.retain(|p| p.id != id);
                if self.recent.playlists.len() != before {
                    crate::store::save_recent(&self.recent);
                }
            }
        }
        self.tray.sync(self.tray_snapshot());
    }

    /// OS fullscreen follows the overlay and the checkbox together.
    fn sync_native_fullscreen(&mut self, ctx: &egui::Context) {
        let want = self.fullscreen && self.settings.native_fs;
        if want == self.native_fs_on {
            return;
        }
        self.native_fs_on = want;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(want));
    }

    /// Leave the overlay (Escape / close button), releasing OS fullscreen
    /// if it was requested.
    pub fn exit_fullscreen(&mut self, ctx: &egui::Context) {
        if !self.fullscreen {
            return;
        }
        self.fullscreen = false;
        self.fs.release_textures();
        self.covers.trim_to_pinned();
        shell::trim_allocator();
        self.sync_native_fullscreen(ctx);
        ctx.request_repaint();
    }

    pub(crate) fn handle_keys(&mut self, ctx: &egui::Context) {
        // A settings row is waiting for its new shortcut. Escape cancels;
        // any other key is validated against the other actions.
        if self.key_capture.is_some() && self.view != View::Settings {
            self.key_capture = None;
            self.key_notice = None;
        }
        if let Some(action) = self.key_capture {
            if Self::pressed_once(ctx, egui::Key::Escape) {
                self.key_capture = None;
                self.key_notice = None;
            } else if let Some(binding) = Self::captured_binding(ctx) {
                match self.settings.bind(action, binding) {
                    Ok(()) => {
                        self.key_capture = None;
                        self.key_notice = None;
                    }
                    Err(other) => {
                        self.key_notice = Some(format!(
                            "That combination is already used by “{}”.",
                            other.label()
                        ));
                    }
                }
            }
            return;
        }

        let typing = ctx.text_edit_focused();
        let any_focus = ctx.egui_wants_keyboard_input();

        let close = self.settings.binding(Action::Close);
        if Self::triggered(ctx, &close, false) {
            if self.catalog.dialog.is_some() {
                self.catalog.dialog = None;
                Self::blur_focused(ctx);
            } else if self.fullscreen {
                self.exit_fullscreen(ctx);
            } else if self.search_history_open {
                self.search_history_open = false;
                Self::blur_focused(ctx);
            } else if typing {
                Self::blur_focused(ctx);
            } else if self.settings.queue_open || self.settings.jam_open {
                self.settings.queue_open = false;
                self.settings.jam_open = false;
            }
            ctx.request_repaint();
            return;
        }
        if self.catalog.dialog.is_some() || typing {
            return;
        }

        let mut hit = false;

        let play = self.settings.binding(Action::PlayPause);
        if !any_focus && Self::triggered(ctx, &play, false) {
            self.on_play_pause(ctx);
            hit = true;
        }

        let previous = self.settings.binding(Action::Previous);
        if Self::triggered(ctx, &previous, true) {
            self.on_prev(ctx);
            hit = true;
        }
        let next = self.settings.binding(Action::Next);
        if Self::triggered(ctx, &next, true) {
            self.on_next(ctx);
            hit = true;
        }

        let seek_back = self.settings.binding(Action::SeekBack);
        if Self::triggered(ctx, &seek_back, true) {
            self.seek_relative(ctx, -10_000);
            hit = true;
        }
        let seek_forward = self.settings.binding(Action::SeekForward);
        if Self::triggered(ctx, &seek_forward, true) {
            self.seek_relative(ctx, 10_000);
            hit = true;
        }

        if !any_focus {
            let up = self.settings.binding(Action::VolumeUp);
            if Self::triggered(ctx, &up, true) {
                self.settings.volume = (self.settings.volume + 5.0).clamp(0.0, 100.0);
                hit = true;
            }
            let down = self.settings.binding(Action::VolumeDown);
            if Self::triggered(ctx, &down, true) {
                self.settings.volume = (self.settings.volume - 5.0).clamp(0.0, 100.0);
                hit = true;
            }
        }

        let mute = self.settings.binding(Action::Mute);
        if Self::triggered(ctx, &mute, false) {
            self.toggle_mute();
            hit = true;
        }
        let shuffle = self.settings.binding(Action::Shuffle);
        if Self::triggered(ctx, &shuffle, false) {
            let on = !self.settings.shuffle;
            self.set_shuffle(on);
            hit = true;
        }
        let repeat = self.settings.binding(Action::Repeat);
        if Self::triggered(ctx, &repeat, false) {
            self.cycle_mode();
            hit = true;
        }

        let fullscreen = self.settings.binding(Action::Fullscreen);
        if Self::triggered(ctx, &fullscreen, false) {
            self.toggle_fullscreen(ctx);
            hit = true;
        }
        // The overlay owns the screen; only transport keys work there.
        if self.fullscreen {
            if hit {
                ctx.request_repaint();
            }
            return;
        }

        let search = self.settings.binding(Action::Search);
        if Self::triggered(ctx, &search, true) {
            self.focus_search(ctx);
            hit = true;
        }

        for (action, view) in [
            (Action::ViewBrowse, View::Browse),
            (Action::ViewPlaylists, View::Playlists),
            (Action::ViewDownloads, View::Downloads),
            (Action::ViewFiles, View::Files),
            (Action::ViewLyrics, View::Lyrics),
            (Action::ViewSettings, View::Settings),
        ] {
            let binding = self.settings.binding(action);
            if Self::triggered(ctx, &binding, true) {
                self.go(view);
                hit = true;
            }
        }

        let queue = self.settings.binding(Action::Queue);
        if Self::triggered(ctx, &queue, false) {
            self.toggle_queue_drawer();
            hit = true;
        }
        let back = self.settings.binding(Action::Back);
        if Self::triggered(ctx, &back, false) {
            self.back();
            hit = true;
        }
        let help = self.settings.binding(Action::Help);
        if Self::triggered(ctx, &help, false) {
            self.catalog.dialog = Some(Dialog::Shortcuts);
            hit = true;
        }
        if hit {
            ctx.request_repaint();
        }
    }

    /// Whether `binding` was pressed this frame.
    fn triggered(ctx: &egui::Context, binding: &Binding, repeat: bool) -> bool {
        ctx.input(|i| {
            i.events.iter().any(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: r,
                    modifiers,
                    ..
                } => {
                    (repeat || !r)
                        && modifiers.command == binding.command
                        && modifiers.alt == binding.alt
                        && binding.keys.iter().any(|k| {
                            key.name() == k
                                && (modifiers.shift && !shift_is_symbol(k)) == binding.shift
                        })
                }
                _ => false,
            })
        })
    }

    /// The first non-repeat key pressed this frame, with its modifiers.
    fn captured_binding(ctx: &egui::Context) -> Option<Binding> {
        ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } => Some(Binding::new(*key, *modifiers)),
                _ => None,
            })
        })
    }

    /// First press only, ignoring OS key repeats.
    fn pressed_once(ctx: &egui::Context, key: egui::Key) -> bool {
        ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: k,
                        pressed: true,
                        repeat: false,
                        ..
                    } if *k == key
                )
            })
        })
    }

    /// Focus the top-bar search field and select whatever is in it.
    fn focus_search(&mut self, ctx: &egui::Context) {
        let id = search_id();
        if let Some(mut state) = egui::widgets::text_edit::TextEditState::load(ctx, id) {
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::select_all_str(
                    &self.search_input,
                )));
            state.store(ctx, id);
        }
        ctx.memory_mut(|m| m.request_focus(id));
    }

    pub(crate) fn blur_focused(ctx: &egui::Context) {
        if let Some(id) = ctx.memory(|m| m.focused()) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
    }

    pub(crate) fn toggle_mute(&mut self) {
        if self.settings.volume > 0.0 {
            self.player.mute_restore = Some(self.settings.volume);
            self.settings.volume = 0.0;
        } else {
            self.settings.volume = self.player.mute_restore.take().unwrap_or(80.0);
        }
    }

    /// Seek by `delta_ms`, clamped to the current track.
    pub(crate) fn seek_relative(&mut self, ctx: &egui::Context, delta_ms: i64) {
        let duration = match &self.player.report {
            Some(r) if r.track_id.is_some() => r.duration_ms,
            _ => self.player.restored.map(|(_, d)| d).unwrap_or(0),
        };
        if duration == 0 {
            return;
        }
        let pos = self.player.clock.est().min(duration);
        let target = (pos as i64 + delta_ms).clamp(0, duration as i64) as u64;
        self.on_seek(ctx, target);
    }
}

impl eframe::App for SonoraApp {
    /// Runs before every frame *and* while the window is hidden (kept
    /// ticking by `tick_player`'s `request_repaint_after`): player status
    /// poll, auth probes, settings autosave. No UI may be shown here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick_player(ctx);
        self.tick_jam(ctx);
        self.note_playlist_visibility();
        self.tick_auth(ctx);
        self.tick_updates(ctx);
        self.tick_library(ctx);
        // Lyrics auto-fetch + name resolutions (track-menu flows).
        self.tick_lyrics(ctx);
        self.tick_resolve();
        // Land finished artwork fetches (and evict past the byte cap)
        // before the views ask for their covers.
        self.covers.pump(ctx);
        // Animated covers: adopt track changes (manifest fetch driver),
        // sweep slots no surface demanded last frame, land decoded frames
        // into textures, and follow playback state. Downloaded tracks are
        // included: the manifest is catalog data, not the saved file, and
        // a transient failure is retried instead of being cached.
        let track = self.now_playing_id();
        let key = track.as_deref().map(|id| self.motion_cache_key(id));
        let album = key
            .as_deref()
            .filter(|k| k.starts_with("a:"))
            .and_then(|_| track.as_deref().and_then(|id| self.motion_album(id)));
        self.motion.note_track(
            ctx,
            &self.backend,
            track.as_deref(),
            key.as_deref(),
            album.as_deref(),
            self.settings.motion_covers,
        );
        let tick_at = std::time::Instant::now();
        self.motion.tick(ctx, self.player.clock.is_playing());
        let tick_ms = tick_at.elapsed().as_secs_f32() * 1000.0;
        self.fs.motion_tick_ms += (tick_ms - self.fs.motion_tick_ms) * 0.1;
        let (pull, copy, upload) = self.motion.perf();
        self.fs.motion_pull_ms = pull;
        self.fs.motion_copy_ms = copy;
        self.fs.motion_upload_ms = upload;
        // Release supersampled lyric glyph textures when no lyric surface is shown.
        let lyrics_open = !self.window_hidden && (self.fullscreen || self.view == View::Lyrics);
        if self.lyrics_surface_open && !lyrics_open {
            crate::lyric_text::clear_cache();
        }
        self.lyrics_surface_open = lyrics_open;

        // Only spin continuous repaints in fullscreen while actually animating
        // (playing dynamic/flow/lyrics or active tween); paused static frames
        // ride the 250ms poll cadence instead of churning OpenGL at monitor Hz.
        if self.fullscreen && self.fullscreen_needs_repaint() {
            ctx.request_repaint();
        }
        self.sync_native_fullscreen(ctx);
        // Last: the snapshot picks up this tick's report, and tray commands
        // reuse the transport state the player tick just settled.
        self.tick_tray(ctx);
        crate::store::save_if_changed(&self.settings, &mut self.settings_saved);
        if self.last_trim.elapsed() >= Duration::from_secs(30) {
            self.last_trim = Instant::now();
            shell::trim_allocator();
        }
    }

    /// Persist the queue mirror + position on shutdown (old persistQueue
    /// on hide/close): the last stretch of the session travels to the
    /// next launch. Then abandon the runtime so teardown never waits on
    /// in-flight decrypt/decode work (the "close hangs, must terminate"
    /// failure — see `Backend::shutdown`).
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tray.shutdown();
        self.persist_now();
        self.backend.shutdown();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.covers.begin_frame();
        self.motion.note_ui_frame();
        // The fullscreen/immersive overlay covers the whole viewport (old
        // `#fsOverlay`/`#imOverlay` at z-index 50, position:fixed inset:0),
        // so it replaces the normal chrome entirely while open. Transport
        // keeps running (backend + MPRIS are independent of the view).
        if self.fullscreen {
            self.render_fullscreen(ui);
            self.handle_keys(ui.ctx());
            return;
        }

        // Order matters: the player bar must span the full window width, so
        // it claims space before the sidebar and top bar.
        self.render_playerbar(ui);
        self.render_sidebar(ui);
        self.render_queue_pane(ui);
        self.render_topbar(ui);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(c::BG)
                    .inner_margin(Margin::symmetric(22, 18)),
            )
            .show(ui, |ui| {
                if self.auth.expired {
                    self.render_auth_banner(ui);
                }
                if self.update_banner_visible() {
                    self.render_update_banner(ui);
                }
                let mut content = egui::ScrollArea::vertical()
                    .id_salt(("view", self.view.clone()))
                    .auto_shrink([false, false]);
                // Focused lyrics follow the current line; the wheel and
                // scrollbar would fight that.
                if self.view == View::Lyrics && self.settings.lyrics_focus {
                    content = content
                        .scroll_source(egui::scroll_area::ScrollSource::NONE)
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                        );
                }
                content.show(ui, |ui| self.render_view(ui));
            });

        self.handle_keys(ui.ctx());
    }
}

// ---------------------------------------------------------------------------

type NavIcon = fn(&egui::Painter, egui::Rect, egui::Color32);

/// Sidebar navigation item: icon plus label, accent2 when active.
fn nav_button(ui: &mut egui::Ui, label: &str, selected: bool, icon: NavIcon) -> egui::Response {
    let (rect, resp) =
        ui.allocate_exact_size(vec2(ui.available_width().max(1.0), 36.0), Sense::click());
    if selected || resp.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::from(8.0), c::PANEL2);
    }
    let color = if selected { c::ACCENT2 } else { c::TEXT };
    let font = if selected {
        fonts::strong_font(14.0)
    } else {
        fonts::body_font(14.0)
    };
    let icon_rect =
        egui::Rect::from_center_size(rect.left_center() + vec2(18.0, 0.0), vec2(18.0, 18.0));
    icon(ui.painter(), icon_rect, color);
    ui.painter().text(
        rect.left_center() + vec2(36.0, 0.0),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        color,
    );
    // Custom-painted text never reaches AccessKit, so name the pill
    // explicitly — otherwise the sidebar is invisible to a screen reader
    // and to `get_by_label` in the UI smoke test.
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .accessible_name(label)
}

/// Hairline separator used between sidebar sections (old `.side-section`).
fn section_line(ui: &egui::Ui) {
    let y = ui.cursor().top() - ui.spacing().item_spacing.y * 0.5;
    let r = ui.max_rect();
    ui.painter().line_segment(
        [Pos2::new(r.left(), y), Pos2::new(r.right(), y)],
        Stroke::new(1.0, c::LINE),
    );
}

#[cfg(test)]
mod tests {
    use super::{default_binding, Action, Binding, ImBg, Settings, SonoraApp};

    #[test]
    fn omitted_update_fields_keep_auto_check_on() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(settings.check_updates);
        assert!(settings.tray_icon);
        assert!(Settings::default().tray_icon);
        assert_eq!(settings.skipped_version, None);
        assert!(Settings::default().check_updates);
        assert!(!settings.queue_open);
        assert!(!Settings::default().queue_open);
        assert!(!settings.notifications);
        assert!(!settings.jam_notify_presence);
        assert!(!Settings::default().jam_notify_presence);
        let jam_on: Settings = serde_json::from_str(r#"{"jam_notify_presence":true}"#).unwrap();
        assert!(jam_on.jam_notify_presence);
        assert_eq!(settings.home_storefront, "");
        assert_eq!(Settings::default().home_storefront, "");
        let pinned: Settings = serde_json::from_str(r#"{"home_storefront":"jp"}"#).unwrap();
        assert_eq!(pinned.home_storefront, "jp");
        assert_eq!(Settings::default().im_bg, ImBg::DynamicBlended);
    }

    #[test]
    fn keybindings_fall_back_and_reject_conflicts() {
        let mut settings = Settings::default();
        assert_eq!(
            settings.binding(Action::PlayPause),
            default_binding(Action::PlayPause)
        );
        let play = default_binding(Action::PlayPause);
        assert!(!play.keys.contains(&"Enter".to_string()));
        assert!(play.keys.contains(&"Space".to_string()));

        let space = Binding {
            keys: vec!["Space".to_string()],
            command: false,
            shift: false,
            alt: false,
        };
        assert_eq!(settings.bind(Action::Mute, space), Err(Action::PlayPause));

        let mute = settings.binding(Action::Mute);
        assert_eq!(settings.bind(Action::PlayPause, mute), Err(Action::Mute));

        let p = Binding {
            keys: vec!["P".to_string()],
            command: false,
            shift: false,
            alt: false,
        };
        assert_eq!(settings.bind(Action::PlayPause, p.clone()), Ok(()));
        assert_eq!(settings.binding(Action::PlayPause), p);

        let json = serde_json::to_string(&settings).unwrap();
        let restored: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.binding(Action::PlayPause), p);

        settings.keys.clear();
        assert_eq!(
            settings.binding(Action::PlayPause),
            default_binding(Action::PlayPause)
        );
    }

    #[test]
    fn sidebar_brand_icon_decodes_the_bundled_png() {
        let ctx = egui::Context::default();
        let icon = SonoraApp::brand_icon(&ctx).expect("bundled icon decodes");
        assert_eq!(icon.size(), [128, 128]);
    }

    #[test]
    fn immersive_background_variants_parse_and_label() {
        let old: ImBg = serde_json::from_str("\"Dynamic\"").unwrap();
        assert_eq!(old, ImBg::Dynamic);
        let blended: ImBg = serde_json::from_str("\"DynamicBlended\"").unwrap();
        assert_eq!(blended, ImBg::DynamicBlended);
        assert_eq!(ImBg::DynamicBlended.label(), "dynamic blended");
    }
}
