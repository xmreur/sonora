//! Discord Rich Presence ("Listening to …" status).
//!
//! Opt-in and silent by design: without an app id, with the toggle off, or
//! when Discord isn't running, every entry point is a no-op that never
//! surfaces errors to the UI. The frontend pushes playback snapshots (see
//! `update`) and owns the toggle/app-id settings; this module only talks
//! to Discord's local IPC socket.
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

use discord_rich_presence::{
    activity::{Activity, Assets, Timestamps},
    DiscordIpc, DiscordIpcClient,
};
use serde::Deserialize;
use std::sync::Mutex;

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

/// Unix start so Discord counts listened time (`now - position`).
/// No end timestamp: Discord shows time remaining when one is set.
pub fn presence_start(position_ms: u64, now_unix: i64) -> i64 {
    (now_unix - (position_ms / 1000) as i64).max(0)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

struct Inner {
    enabled: bool,
    app_id: String,
    client: Option<DiscordIpcClient>,
}

pub struct DiscordManager {
    inner: Mutex<Inner>,
}

impl DiscordManager {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                enabled: false,
                app_id: String::new(),
                client: None,
            }),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.enabled = enabled;
            if !enabled {
                Self::clear_locked(&mut inner);
            }
        }
    }

    pub fn set_app_id(&self, app_id: String) {
        if let Ok(mut inner) = self.inner.lock() {
            let app_id = app_id.trim().to_string();
            if inner.app_id != app_id {
                inner.app_id = app_id;
                // Reconnect lazily with the new id on the next update.
                Self::disconnect_locked(&mut inner);
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            Self::clear_locked(&mut inner);
        }
    }

    /// Push a playback snapshot. Paused/empty states clear the status.
    /// Never fails: IPC errors drop the client (reconnect on next update).
    pub fn update(&self, payload: &PresencePayload) {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let app_id = if inner.app_id.trim().is_empty() {
            DEFAULT_APP_ID.trim()
        } else {
            inner.app_id.trim()
        };
        if !inner.enabled || app_id.is_empty() {
            Self::disconnect_locked(&mut inner);
            return;
        }
        if !payload.playing || payload.title.trim().is_empty() {
            Self::clear_locked(&mut inner);
            return;
        }
        if inner.client.is_none() {
            let id = app_id.to_string();
            let mut client = DiscordIpcClient::new(&id);
            if client.connect().is_err() {
                return; // Discord not running; retry on a later update.
            }
            inner.client = Some(client);
        }
        let now = unix_now();
        let image = large_image(&payload.art_url);
        let Some(client) = inner.client.as_mut() else {
            return;
        };
        if client
            .set_activity(Self::activity(payload, image, now))
            .is_ok()
        {
            return;
        }
        // A rejected cover must not drop the status; the logo still works.
        if image != "sonora"
            && client
                .set_activity(Self::activity(payload, "sonora", now))
                .is_ok()
        {
            return;
        }
        Self::disconnect_locked(&mut inner);
    }

    fn activity<'a>(payload: &'a PresencePayload, image: &'a str, now: i64) -> Activity<'a> {
        let artist = if payload.artist.trim().is_empty() {
            "Sonora"
        } else {
            payload.artist.trim()
        };
        let album = if payload.album.trim().is_empty() {
            "Sonora"
        } else {
            payload.album.trim()
        };
        Activity::new()
            .details(payload.title.trim())
            .state(artist)
            .assets(
                Assets::new()
                    .large_image(image)
                    .large_text(album)
                    .small_image("play")
                    .small_text("Playing"),
            )
            .timestamps(Timestamps::new().start(presence_start(payload.position_ms, now)))
    }

    fn clear_locked(inner: &mut Inner) {
        if let Some(client) = inner.client.as_mut() {
            let _ = client.clear_activity();
        }
    }

    fn disconnect_locked(inner: &mut Inner) {
        if let Some(mut client) = inner.client.take() {
            let _ = client.close();
        }
    }
}

impl Default for DiscordManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_is_listened_offset() {
        // 90s into a track at t=1000 → start 910, Discord shows 1:30 elapsed.
        assert_eq!(presence_start(90_000, 1000), 910);
        assert_eq!(presence_start(5_000, 100), 95);
        // Position past now saturates instead of going negative.
        assert_eq!(presence_start(9_999_000, 10), 0);
    }

    #[test]
    fn disabled_is_noop_without_discord() {
        let m = DiscordManager::new();
        m.update(&PresencePayload {
            title: "T".into(),
            playing: true,
            ..Default::default()
        });
        m.clear();
        // No app id / not enabled and Discord absent: must not panic or block.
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
