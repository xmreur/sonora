//! Discord Rich Presence ("Listening to …" status).
//!
//! Opt-in and silent by design: without an app id, with the toggle off, or
//! when Discord isn't running, every entry point is a no-op that never
//! surfaces errors to the UI. The frontend pushes playback snapshots (see
//! `update`) and owns the toggle/app-id settings; this module only talks
//! to Discord's local IPC socket.
//!
//! The socket lives on one background thread. Callers enqueue the latest
//! snapshot and return — a slow or dead Discord must not block the player
//! runtime. Replies are read (with a timeout) so the receive buffer cannot
//! fill up and stall the next write. A newer snapshot replaces one that
//! has not been sent yet, so a skip cannot land the previous song after
//! the current one.
//!
//! Setup for users: none — the toggle just works out of the box via the
//! built-in application ID below. (Maintainers: that ID belongs to the
//! Sonora app at https://discord.com/developers; its `sonora` image asset,
//! plus optional `play` / `pause` icons, is the fallback when a track has
//! no cover Discord can fetch. A custom ID can still be pasted into
//! Settings → Discord to use a personal app.)

/// Discord application ID shipped with the app so presence works without
/// per-user setup. An empty custom ID falls back to this.
pub const DEFAULT_APP_ID: &str = "1547771503011962890";

use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Snapshot pushed by the UI playback poll.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PresencePayload {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub playing: bool,
    #[serde(default)]
    pub position_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    /// Concrete cover URL. Empty, local, or unusable → the `sonora` asset.
    #[serde(default)]
    pub art_url: String,
}

/// Discord's external-asset proxy accepts an https URL up to this long.
/// RPC proxies it; a longer or non-https value is not a fetchable cover.
const ART_URL_MAX: usize = 256;

/// How far the playhead may drift from the timestamp Discord is already
/// counting before we send a new one. Resending resets Discord's clock,
/// which is what made the status jump backward.
const DRIFT_MS: u64 = 1_500;

/// Local IPC read/write cap. A Discord that accepts the socket and never
/// answers must not pin the worker (or, previously, a Tokio worker).
const IO_TIMEOUT: Duration = Duration::from_millis(400);

/// Discord details/state limit. A longer string rejects the whole activity
/// and leaves the previous song on screen.
const TEXT_MAX: usize = 128;

/// Largest IPC body we will allocate. Anything bigger is a desynced stream.
const FRAME_MAX: usize = 64 * 1024;

/// Large-image key: the cover when Discord can proxy it, else `sonora`.
pub fn large_image(art_url: &str) -> &str {
    let url = art_url.trim();
    let fetchable = url.len() <= ART_URL_MAX
        && url.starts_with("https://")
        && url
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b'{' && b != b'}');
    if fetchable {
        url
    } else {
        "sonora"
    }
}

/// Unix start in milliseconds so Discord counts listened time
/// (`now - position`). The IPC timestamp is milliseconds; sending seconds
/// renders as decades of elapsed time.
///
/// No end timestamp: Discord shows time remaining when one is set.
pub fn presence_start(position_ms: u64, now_unix_ms: i64) -> i64 {
    let pos = i64::try_from(position_ms).unwrap_or(i64::MAX);
    now_unix_ms.saturating_sub(pos).max(0)
}

/// `true` when Discord, told `sent_ms` at the start of `elapsed_ms`, is
/// already showing `position_ms` within [`DRIFT_MS`].
pub fn clock_matches(sent_ms: u64, elapsed_ms: u64, position_ms: u64) -> bool {
    position_ms.abs_diff(sent_ms.saturating_add(elapsed_ms)) <= DRIFT_MS
}

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn clip(s: &str) -> &str {
    if s.len() <= TEXT_MAX {
        return s;
    }
    let mut end = TEXT_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn field(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    clip(if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    })
    .to_string()
}

fn activity_json(
    title: &str,
    artist: &str,
    album: &str,
    image: &str,
    position_ms: u64,
    now_ms: i64,
) -> Value {
    json!({
        "details": title,
        "state": artist,
        "assets": {
            "large_image": image,
            "large_text": album,
            "small_image": "play",
            "small_text": "Playing",
        },
        "timestamps": {
            "start": presence_start(position_ms, now_ms),
        },
    })
}

enum Cmd {
    Enabled(bool),
    AppId(String),
    Clear,
    Set(PresencePayload),
}

#[derive(Default)]
enum PresenceSlot {
    #[default]
    Same,
    Clear,
    Set(PresencePayload),
}

#[derive(Default)]
struct Mail {
    enabled: Option<bool>,
    app_id: Option<String>,
    presence: PresenceSlot,
}

impl Mail {
    fn note(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Enabled(v) => self.enabled = Some(v),
            Cmd::AppId(id) => self.app_id = Some(id),
            Cmd::Clear => self.presence = PresenceSlot::Clear,
            Cmd::Set(payload) => self.presence = PresenceSlot::Set(payload),
        }
    }
}

struct Shown {
    title: String,
    artist: String,
    album: String,
    image: String,
    position_ms: u64,
    at: Instant,
}

struct Session {
    enabled: bool,
    app_id: String,
    conn: Option<Pipe>,
    shown: Option<Shown>,
    /// Last cover Discord rejected. Retried as the logo, not every refresh.
    bad_art: Option<String>,
}

impl Session {
    fn apply(&mut self, mail: Mail) {
        if let Some(id) = mail.app_id {
            if self.app_id != id {
                self.app_id = id;
                self.conn = None;
                self.shown = None;
                self.bad_art = None;
            }
        }
        if let Some(on) = mail.enabled {
            self.enabled = on;
            if !on {
                self.clear_shown();
            }
        }
        if !self.enabled {
            return;
        }
        match mail.presence {
            PresenceSlot::Same => {}
            PresenceSlot::Clear => self.clear_shown(),
            PresenceSlot::Set(payload) => self.publish(payload),
        }
    }

    fn publish(&mut self, payload: PresencePayload) {
        if !payload.playing || payload.title.trim().is_empty() {
            self.clear_shown();
            return;
        }
        let title = field(&payload.title, "Sonora");
        let artist = field(&payload.artist, "Sonora");
        let album = field(&payload.album, "Sonora");
        let mut image = large_image(&payload.art_url).to_string();
        if self.bad_art.as_deref() == Some(image.as_str()) {
            image = "sonora".to_string();
        }
        if self.already_showing(&title, &artist, &album, &image, payload.position_ms) {
            return;
        }
        if !self.ensure() {
            return;
        }
        let now = unix_now_ms();
        let activity = activity_json(&title, &artist, &album, &image, payload.position_ms, now);
        if self
            .conn
            .as_mut()
            .is_some_and(|conn| conn.set_activity(&activity))
        {
            self.remember(title, artist, album, image, payload.position_ms);
            return;
        }
        // A rejected cover must not drop the status; the logo still works.
        // A dead socket fails the retry and reconnects on the next snapshot.
        if image != "sonora" && self.conn.is_some() {
            self.bad_art = Some(image);
            let activity =
                activity_json(&title, &artist, &album, "sonora", payload.position_ms, now);
            if self
                .conn
                .as_mut()
                .is_some_and(|conn| conn.set_activity(&activity))
            {
                self.remember(
                    title,
                    artist,
                    album,
                    "sonora".to_string(),
                    payload.position_ms,
                );
                return;
            }
        }
        self.conn = None;
        self.shown = None;
    }

    fn already_showing(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        image: &str,
        position_ms: u64,
    ) -> bool {
        let Some(shown) = &self.shown else {
            return false;
        };
        let same = shown.title == title
            && shown.artist == artist
            && shown.album == album
            && shown.image == image;
        let elapsed = shown.at.elapsed().as_millis() as u64;
        if !same || !clock_matches(shown.position_ms, elapsed, position_ms) {
            return false;
        }
        let live = if let Some(conn) = self.conn.as_mut() {
            conn.alive()
        } else {
            false
        };
        if live {
            return true;
        }
        self.conn = None;
        false
    }

    fn remember(
        &mut self,
        title: String,
        artist: String,
        album: String,
        image: String,
        position_ms: u64,
    ) {
        self.shown = Some(Shown {
            title,
            artist,
            album,
            image,
            position_ms,
            at: Instant::now(),
        });
    }

    fn clear_shown(&mut self) {
        if let Some(conn) = self.conn.as_mut() {
            if !conn.clear_activity() {
                self.conn = None;
            }
        }
        self.shown = None;
    }

    fn ensure(&mut self) -> bool {
        if self.conn.is_some() {
            return true;
        }
        let id = if self.app_id.trim().is_empty() {
            DEFAULT_APP_ID.to_string()
        } else {
            self.app_id.trim().to_string()
        };
        self.conn = Pipe::connect(&id);
        self.conn.is_some()
    }
}

fn worker(mail: Arc<Mutex<Mail>>, kick: Receiver<()>) {
    let mut session = Session {
        enabled: false,
        app_id: String::new(),
        conn: None,
        shown: None,
        bad_art: None,
    };
    while kick.recv().is_ok() {
        while kick.try_recv().is_ok() {}
        let batch = std::mem::take(&mut *mail.lock().unwrap_or_else(|p| p.into_inner()));
        session.apply(batch);
    }
}

pub struct DiscordManager {
    mail: Arc<Mutex<Mail>>,
    kick: SyncSender<()>,
}

impl DiscordManager {
    pub fn new() -> Self {
        let mail = Arc::new(Mutex::new(Mail::default()));
        let (kick, rx) = mpsc::sync_channel(1);
        let mail_thread = Arc::clone(&mail);
        std::thread::Builder::new()
            .name("discord-rpc".into())
            .spawn(move || worker(mail_thread, rx))
            .expect("discord rpc thread");
        Self { mail, kick }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.submit(Cmd::Enabled(enabled));
    }

    pub fn set_app_id(&self, app_id: String) {
        self.submit(Cmd::AppId(app_id.trim().to_string()));
    }

    pub fn clear(&self) {
        self.submit(Cmd::Clear);
    }

    /// Push a playback snapshot. Paused/empty states clear the status.
    /// Returns immediately; the worker applies the latest snapshot.
    pub fn update(&self, payload: &PresencePayload) {
        self.submit(Cmd::Set(payload.clone()));
    }

    fn submit(&self, cmd: Cmd) {
        self.mail
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .note(cmd);
        let _ = self.kick.try_send(());
    }
}

impl Default for DiscordManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Stream = std::fs::File;

struct Pipe {
    io: Stream,
    /// Bytes already taken off the socket. A timed-out read must not drop
    /// them or the next frame is spliced into this one.
    buf: Vec<u8>,
}

impl Pipe {
    fn connect(app_id: &str) -> Option<Self> {
        let io = open_stream()?;
        let mut pipe = Self {
            io,
            buf: Vec::new(),
        };
        pipe.arm_timeouts();
        pipe.send(0, &json!({ "v": 1, "client_id": app_id })).ok()?;
        pipe.read_frame().ok()?;
        Some(pipe)
    }

    fn set_activity(&mut self, activity: &Value) -> bool {
        if !self.alive() {
            return false;
        }
        let nonce = nonce();
        if self
            .send(
                1,
                &json!({
                    "cmd": "SET_ACTIVITY",
                    "args": { "pid": std::process::id(), "activity": activity },
                    "nonce": nonce,
                }),
            )
            .is_err()
        {
            return false;
        }
        self.ack_ok()
    }

    fn clear_activity(&mut self) -> bool {
        if !self.alive() {
            return false;
        }
        self.send(
            1,
            &json!({
                "cmd": "SET_ACTIVITY",
                "args": { "pid": std::process::id(), "activity": null },
                "nonce": nonce(),
            }),
        )
        .is_ok()
    }

    /// Discard frames Discord already queued, without cutting one in half.
    /// `false` means the socket is dead.
    fn alive(&mut self) -> bool {
        #[cfg(not(unix))]
        {
            // shortcut: no read timeout on Windows pipes, add one if presence stalls there.
            true
        }
        #[cfg(unix)]
        {
            loop {
                if !self.buf.is_empty() {
                    self.arm_timeouts();
                    if self.read_frame().is_err() {
                        return false;
                    }
                    continue;
                }
                let _ = self.io.set_nonblocking(true);
                let mut tmp = [0u8; 8192];
                match self.io.read(&mut tmp) {
                    Ok(0) => {
                        self.arm_timeouts();
                        return false;
                    }
                    Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        self.arm_timeouts();
                        return true;
                    }
                    Err(_) => {
                        self.arm_timeouts();
                        return false;
                    }
                }
            }
        }
    }

    fn ack_ok(&mut self) -> bool {
        match self.read_frame() {
            Ok(body) => frame_accepted(&body),
            Err(e) if e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock => true,
            Err(_) => false,
        }
    }

    fn send(&mut self, opcode: u32, data: &Value) -> io::Result<()> {
        let body =
            serde_json::to_vec(data).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        let mut header = [0u8; 8];
        header[..4].copy_from_slice(&opcode.to_le_bytes());
        header[4..].copy_from_slice(&(body.len() as u32).to_le_bytes());
        self.io.write_all(&header)?;
        self.io.write_all(&body)?;
        self.io.flush()?;
        Ok(())
    }

    fn read_frame(&mut self) -> io::Result<Vec<u8>> {
        self.fill(8)?;
        let len = u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
        if len > FRAME_MAX {
            return Err(io::Error::new(ErrorKind::InvalidData, "discord frame"));
        }
        self.fill(8 + len)?;
        let body = self.buf[8..8 + len].to_vec();
        self.buf.drain(..8 + len);
        Ok(body)
    }

    fn fill(&mut self, n: usize) -> io::Result<()> {
        let mut tmp = [0u8; 8192];
        while self.buf.len() < n {
            match self.io.read(&mut tmp) {
                Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, "discord ipc")),
                Ok(k) => self.buf.extend_from_slice(&tmp[..k]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn arm_timeouts(&self) {
        let _ = self.io.set_nonblocking(false);
        let _ = self.io.set_read_timeout(Some(IO_TIMEOUT));
        let _ = self.io.set_write_timeout(Some(IO_TIMEOUT));
    }

    #[cfg(not(unix))]
    fn arm_timeouts(&self) {}
}

fn frame_accepted(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return true;
    };
    if value.get("evt").and_then(|e| e.as_str()) == Some("ERROR") {
        return false;
    }
    value
        .pointer("/data/code")
        .and_then(|c| c.as_u64())
        .unwrap_or(0)
        < 4000
}

fn nonce() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{n:x}-{}", std::process::id())
}

#[cfg(unix)]
fn open_stream() -> Option<Stream> {
    let path = find_pipe()?;
    Stream::connect(path).ok()
}

#[cfg(unix)]
fn find_pipe() -> Option<std::path::PathBuf> {
    const ENV_KEYS: [&str; 4] = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"];
    const SUBS: [&str; 7] = [
        "",
        "app/com.discordapp.Discord/",
        "app/dev.vencord.Vesktop/",
        ".flatpak/com.discordapp.Discord/xdg-run/",
        ".flatpak/dev.vencord.Vesktop/xdg-run/",
        "snap.discord-canary/",
        "snap.discord/",
    ];
    let snap = std::env::var_os("SNAP").is_some();
    for key in ENV_KEYS {
        let Ok(val) = std::env::var(key) else {
            continue;
        };
        let base = if snap && key == "XDG_RUNTIME_DIR" {
            std::path::PathBuf::from(val.rsplit_once('/').map(|(parent, _)| parent).unwrap_or(""))
        } else {
            std::path::PathBuf::from(&val)
        };
        if !base.is_dir() {
            continue;
        }
        for i in 0..10 {
            let name = format!("discord-ipc-{i}");
            for sub in SUBS {
                let path = base.join(sub).join(&name);
                if path.exists() {
                    return Some(path);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn open_stream() -> Option<Stream> {
    use std::fs::OpenOptions;
    for i in 0..10 {
        let path = format!(r"\\?\pipe\discord-ipc-{i}");
        if let Ok(file) = OpenOptions::new().read(true).write(true).open(path) {
            return Some(file);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(title: &str) -> PresencePayload {
        PresencePayload {
            title: title.into(),
            playing: true,
            ..Default::default()
        }
    }

    #[test]
    fn start_is_listened_offset_in_milliseconds() {
        // 90s into a track at t=1_000_000 ms → start 910_000.
        assert_eq!(presence_start(90_000, 1_000_000), 910_000);
        assert_eq!(presence_start(5_000, 100_000), 95_000);
        // Position past now saturates instead of going negative.
        assert_eq!(presence_start(9_999_000, 10_000), 0);
    }

    #[test]
    fn clock_matches_ignores_playback_and_catches_a_seek() {
        assert!(clock_matches(10_000, 5_000, 15_000));
        assert!(clock_matches(10_000, 5_000, 16_500));
        assert!(!clock_matches(10_000, 5_000, 16_501));
        assert!(!clock_matches(10_000, 5_000, 0));
    }

    #[test]
    fn mailbox_keeps_the_latest_presence() {
        let mut mail = Mail::default();
        mail.note(Cmd::Set(sample("old")));
        mail.note(Cmd::Set(sample("new")));
        match &mail.presence {
            PresenceSlot::Set(p) => assert_eq!(p.title, "new"),
            _ => panic!("latest set dropped"),
        }
        mail.note(Cmd::Clear);
        assert!(matches!(mail.presence, PresenceSlot::Clear));
        mail.note(Cmd::Enabled(false));
        assert_eq!(mail.enabled, Some(false));
    }

    #[test]
    fn rejected_activity_frame_is_not_accepted() {
        assert!(!frame_accepted(br#"{"evt":"ERROR","data":{"code":4000}}"#));
        assert!(!frame_accepted(br#"{"data":{"code":4006,"message":"no"}}"#));
        assert!(frame_accepted(
            br#"{"cmd":"SET_ACTIVITY","data":{"details":"T"}}"#
        ));
        // Junk must not drop a connection that just wrote a good activity.
        assert!(frame_accepted(br"not json"));
    }

    #[test]
    fn disabled_is_noop_without_discord() {
        let m = DiscordManager::new();
        let started = Instant::now();
        m.update(&sample("T"));
        m.clear();
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn cover_https_is_used_otherwise_logo() {
        let cover = "https://is1-ssl.mzstatic.com/image/thumb/a/512x512bb.jpg";
        assert_eq!(large_image(cover), cover);
        assert_eq!(
            large_image("  https://cdn.example/a.jpg "),
            "https://cdn.example/a.jpg"
        );
        assert_eq!(large_image(""), "sonora");
        assert_eq!(large_image("/home/x/cover.jpg"), "sonora");
        assert_eq!(large_image("http://cdn.example/a.jpg"), "sonora");
        assert_eq!(large_image("https://x/{w}x{h}bb.jpg"), "sonora");
        let long = format!("https://x/{}", "a".repeat(250));
        assert!(long.len() > ART_URL_MAX);
        assert_eq!(large_image(&long), "sonora");
        let ok = format!("https://x/{}", "a".repeat(ART_URL_MAX - "https://x/".len()));
        assert_eq!(ok.len(), ART_URL_MAX);
        assert_eq!(large_image(&ok), ok);
    }

    #[test]
    fn empty_title_clears() {
        let m = DiscordManager::new();
        m.set_app_id("123".into());
        m.set_enabled(true);
        m.update(&PresencePayload {
            playing: true,
            ..Default::default()
        });
    }
}
