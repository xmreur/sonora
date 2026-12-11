use crate::error::{CoreError, Result};
use crate::models::{
    dedupe_albums, duplicate_track_removals, parse_album_detail, parse_artist_albums_page,
    parse_artist_detail, parse_charts_response, parse_library_catalog_id, parse_library_playlists,
    parse_library_song, parse_lrc, parse_lyrics, parse_motion_artwork, parse_playlist_detail,
    parse_search_response, parse_track_item, pick_best_track_match, sort_albums_newest_first,
    strip_lrc_timestamps, AlbumDetail, ArtistDetail, LibrarySong, Lyrics, MotionArtwork, Playlist,
    PlaylistDetail, SearchResults, Track,
};
use crate::token::TokenProvider;

/// Process-wide cache for idempotent catalog GETs (search, songs, stations,
/// genres, charts…). Autoplay fills fan out over many seeds that repeat the
/// same terms; without this the bursts trip Apple's rate limits (429) and
/// starve foreground searches. Only successful responses are cached.
/// Stored as compact JSON strings (6–10× smaller than `serde_json::Value`
/// ASTs) under both an entry cap and a 4 MB byte ceiling, with expired
/// entries swept on every write.
fn get_cache() -> &'static std::sync::Mutex<CachedGets> {
    static CACHE: std::sync::LazyLock<std::sync::Mutex<CachedGets>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(CachedGets::new()));
    &CACHE
}

/// Shared HTTP client for all Apple Music API and LRCLIB calls. Reusing one
/// client avoids reloading system TLS roots and rebuilding connection pools
/// on every request.
fn shared_api_http() -> &'static reqwest::Client {
    static HTTP: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36")
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(std::time::Duration::from_secs(20))
            .timeout(std::time::Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("shared api http client builds")
    });
    &HTTP
}

const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);
const CACHE_MAX_ENTRIES: usize = 64;
const CACHE_MAX_BYTES: usize = 4 << 20;
const CACHE_MAX_ITEM_BYTES: usize = 1 << 20;

struct CachedGets {
    entries: std::collections::HashMap<String, (std::time::Instant, Box<str>)>,
    order: std::collections::VecDeque<String>,
    total_bytes: usize,
}

impl CachedGets {
    fn new() -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn remove_key(&mut self, key: &str) {
        if let Some((_, raw)) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(raw.len());
        }
    }

    fn sweep_expired(&mut self) {
        let mut keep = std::collections::VecDeque::with_capacity(self.order.len());
        while let Some(k) = self.order.pop_front() {
            let fresh = self
                .entries
                .get(&k)
                .is_some_and(|(at, _)| at.elapsed() < CACHE_TTL);
            if fresh {
                keep.push_back(k);
            } else {
                self.remove_key(&k);
            }
        }
        self.order = keep;
    }

    fn get(&mut self, key: &str) -> Option<serde_json::Value> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|(at, _)| at.elapsed() >= CACHE_TTL);
        if expired {
            self.remove_key(key);
            return None;
        }
        let (_, raw) = self.entries.get(key)?;
        serde_json::from_str(raw).ok()
    }

    fn put(&mut self, key: String, value: &serde_json::Value) {
        let Ok(raw) = serde_json::to_string(value) else {
            return;
        };
        let bytes = raw.len();
        if bytes > CACHE_MAX_ITEM_BYTES {
            return;
        }
        self.sweep_expired();
        if self.entries.contains_key(&key) {
            self.remove_key(&key);
            self.order.retain(|k| k != &key);
        }
        while self.entries.len() >= CACHE_MAX_ENTRIES
            || self.total_bytes.saturating_add(bytes) > CACHE_MAX_BYTES
        {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.remove_key(&old);
        }
        self.order.push_back(key.clone());
        self.total_bytes += bytes;
        self.entries
            .insert(key, (std::time::Instant::now(), raw.into_boxed_str()));
    }
}

fn cached_get(url: &str) -> Option<serde_json::Value> {
    get_cache().lock().ok()?.get(url)
}

fn cached_put(url: &str, value: &serde_json::Value) {
    if let Ok(mut cache) = get_cache().lock() {
        cache.put(url.to_string(), value);
    }
}

/// Only catalog responses are cached — library (`/v1/me/…`) data mutates
/// (playlist edits) and must always be fresh.
fn cacheable_url(url: &str) -> bool {
    url.contains("/v1/catalog/")
}

/// True for transient rate pressure: sleep once, then the caller resends.
async fn backoff_once(status: reqwest::StatusCode, already_retried: bool) -> bool {
    if already_retried {
        return false;
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
    {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        return true;
    }
    false
}

/// Thin wrapper over the Apple Music catalog API.
/// Defaults to `amp-api.music.apple.com` (accepts the shared web-player token
/// when `Origin: https://music.apple.com` is sent); override with
/// [`ApiClient::new_with_base`] for the official `api.music.apple.com`.
/// Catalog calls need only the developer token; `/v1/me/...` also need MUT.
pub struct ApiClient<'a> {
    provider: &'a dyn TokenProvider,
    http: reqwest::Client,
    pub storefront: String,
    pub base: String,
}

/// Guess the catalog storefront from a POSIX locale string
/// (`it_IT.UTF-8` → `it`, `en-US` → `us`, bare `de` → `de`).
/// Returns `None` for `C`/`POSIX`/unparsable so callers fall back to `us`.
pub fn storefront_from_locale(locale: &str) -> Option<String> {
    let lang = locale.split(['.', '@']).next()?.trim();
    if lang.is_empty() {
        return None;
    }
    let parts: Vec<&str> = lang.split(['_', '-']).collect();
    let code = match parts.as_slice() {
        [single] => single,
        [_, region, ..] => region,
        [] => return None,
    };
    if code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic()) {
        Some(code.to_ascii_lowercase())
    } else {
        None
    }
}

/// Storefront from `LC_ALL`/`LANG` (device region hint for logged-out users).
pub fn system_locale_storefront() -> Option<String> {
    for key in ["LC_ALL", "LANG"] {
        if let Ok(v) = std::env::var(key) {
            if let Some(sf) = storefront_from_locale(&v) {
                return Some(sf);
            }
        }
    }
    None
}

/// Search terms for the artist fallback: the full credit first, then the
/// individual collaborators (`&`, `,`, `+`, feat/ft/with/x). A solo search
/// opens neighborhoods the joint credit never returns (e.g. a featured
/// artist's own catalog). Pure helper, unit-tested.
pub fn artist_search_terms(artist: &str) -> Vec<String> {
    let full = artist.trim().to_string();
    if full.is_empty() {
        return Vec::new();
    }
    let mut terms = vec![full.clone()];
    let mut rest = full.clone();
    for sep in [
        " feat. ", " feat ", " ft. ", " ft ", " with ", " x ", "&", ",", "+",
    ] {
        rest = rest
            .split(sep)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    }
    for part in rest.split('\n').map(str::trim) {
        if !part.is_empty() && part != full && !terms.contains(&part.to_string()) {
            terms.push(part.to_string());
        }
    }
    terms
}

/// Merge tracks into `out` (deduped by id) up to `lim`.
fn push_new_tracks(
    out: &mut Vec<Track>,
    seen: &mut std::collections::HashSet<String>,
    tracks: Vec<Track>,
    lim: usize,
) {
    for t in tracks {
        if out.len() >= lim {
            break;
        }
        if seen.insert(t.id.clone()) {
            out.push(t);
        }
    }
}

/// Drop tracks by currently chart-topping artists (opaque-source guard),
/// except artists matching `exempt` (the seed's own credit: a session
/// about a charting artist must still play them). Empty denylist
/// (charts unreachable) passes everything through.
fn without_chart_toppers(tracks: Vec<Track>, denylist: &[String], exempt: &[String]) -> Vec<Track> {
    if denylist.is_empty() {
        return tracks;
    }
    tracks
        .into_iter()
        .filter(|t| {
            !artist_blocked_by_charts(&t.artist, denylist)
                || exempt.iter().any(|e| artist_names_match(&t.artist, e))
        })
        .collect()
}

/// Featured artists parsed from a track title (`… (feat. X & Y)`,
/// `[ft. X]`, `(con X)`). The artist *field* often omits them, yet their
/// solo catalogs are prime in-vibe autoplay territory. Pure, tested.
pub fn featured_artists_from_title(title: &str) -> Vec<String> {
    // Longest prefixes first; all ASCII so slicing stays on char boundaries.
    const PREFIXES: &[&str] = &[
        "featuring.",
        "featuring",
        "feat.",
        "feat",
        "ft.",
        "ft",
        "with",
        "con ",
    ];
    let mut out = Vec::new();
    let mut rest = title.to_string();
    // Bracketed feature tags: "(feat. A & B)", "[ft. A]", "(con A)".
    for (open, close) in [('(', ')'), ('[', ']')] {
        while let (Some(s), Some(e)) = (rest.find(open), rest.find(close)) {
            if e <= s {
                break;
            }
            let inner: String = rest[s + 1..e].chars().collect();
            let low = inner.to_ascii_lowercase();
            for pre in PREFIXES {
                if let Some(names) = low
                    .strip_prefix(pre)
                    .map(|_| inner[pre.len()..].to_string())
                {
                    for part in names.split(['&', ',', '+']) {
                        let p = part.trim().to_string();
                        if !p.is_empty() && !out.contains(&p) {
                            out.push(p);
                        }
                    }
                    break;
                }
            }
            rest.replace_range(s..=e, " ");
        }
    }
    out
}

/// Normalize a genre tag for comparison (`Hip-Hop/Rap` ≡ `hiphoprap`).
fn genre_tag_key(name: &str) -> String {
    name.to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// Normalize an artist string for comparison (Unicode-aware: keeps è/à/ù
/// so Italian names survive).
fn artist_key(name: &str) -> String {
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when two artist strings name the same act (either direction
/// contains the other): catches "Guè" inside "Marracash & Guè". The
/// overlapping side must carry a non-generic word longer than 2 chars so
/// bare "the"/"dj"/"de" style tokens don't match everything.
fn artist_names_match(a: &str, b: &str) -> bool {
    const GENERIC: &[&str] = &["the", "dj", "de", "la", "le", "los", "las", "el", "y", "e"];
    let a = artist_key(a);
    let b = artist_key(b);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    if a.len() > b.len() {
        a.contains(&b)
            && b.split(' ')
                .any(|w| w.chars().count() > 2 && !GENERIC.contains(&w))
    } else if b.len() > a.len() {
        b.contains(&a)
            && a.split(' ')
                .any(|w| w.chars().count() > 2 && !GENERIC.contains(&w))
    } else {
        false
    }
}

/// True when `artist` matches a charting artist: catches "Guè" inside
/// "Marracash & Guè" without flagging unrelated names that merely share
/// common words.
pub fn artist_blocked_by_charts(artist: &str, denylist: &[String]) -> bool {
    let a = artist_key(artist);
    if a.is_empty() {
        return false;
    }
    denylist
        .iter()
        .any(|d| !artist_key(d).is_empty() && artist_names_match(artist, d))
}

/// Count of shared genre tags — same-genre affinity for autoplay ranking.
/// Regional mainstream shares nothing with niche seeds, so it sinks.
fn genre_overlap(track_genres: &[String], seed_genres: &[String]) -> usize {
    let seed: Vec<String> = seed_genres.iter().map(|g| genre_tag_key(g)).collect();
    track_genres
        .iter()
        .filter(|g| {
            let k = genre_tag_key(g);
            !k.is_empty() && seed.contains(&k)
        })
        .count()
}

/// First resource id of a `{"data": [...]}` id-mapping response
/// (`…/library` ↔ `…/catalog` lookups). Pure helper, unit-tested.
pub fn parse_single_resource_id(json: &serde_json::Value) -> Option<String> {
    json.get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .and_then(|i| i.get("id"))
        .and_then(|id| id.as_str())
        .map(str::to_string)
}

/// Evenly-spaced seed ids covering the whole playlist (mixed playlists
/// stay mixed), endpoints included so the tail is never starved.
/// Pure helper, unit-tested.
pub fn sample_playlist_seeds(ids: &[String], n: usize) -> Vec<String> {
    if ids.is_empty() || n == 0 {
        return Vec::new();
    }
    if ids.len() <= n {
        return ids.to_vec();
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let idx = i * (ids.len() - 1) / (n - 1);
        out.push(ids[idx].clone());
    }
    out
}

/// LRCLIB lookup with no Apple session. Local files use this directly.
pub async fn fetch_lrclib(artist: &str, title: &str) -> Result<Lyrics> {
    fetch_lrclib_with(shared_api_http(), artist, title).await
}

async fn fetch_lrclib_with(http: &reqwest::Client, artist: &str, title: &str) -> Result<Lyrics> {
    let res = http
        .get("https://lrclib.net/api/get")
        .query(&[("artist_name", artist), ("track_name", title)])
        .header("User-Agent", "apple-music-linux-client/0.1")
        .send()
        .await
        .map_err(|e| CoreError::Http(e.to_string()))?;
    if !res.status().is_success() {
        return Err(CoreError::Http(format!("lrclib: http {}", res.status())));
    }
    let v: serde_json::Value = res
        .json()
        .await
        .map_err(|e| CoreError::Http(e.to_string()))?;
    let synced = v.get("syncedLyrics").and_then(|s| s.as_str()).unwrap_or("");
    let lines = parse_lrc(synced);
    let plain = v
        .get("plainLyrics")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let text = match (plain, lines.is_empty()) {
        (Some(p), _) => p,
        (None, false) => strip_lrc_timestamps(synced),
        (None, true) => String::new(),
    };
    if text.trim().is_empty() {
        return Err(CoreError::Http("lrclib: no lyrics for this song".into()));
    }
    Ok(Lyrics {
        text,
        synced: !lines.is_empty(),
        lines,
        source: String::new(),
    })
}

/// Final order for playlist suggestions: multi-seed agreements first
/// (higher count wins), then round-robin across seeds — position-in-seed
/// before seed index — so ties interleave instead of letting the first
/// seed fill the whole batch. Pure helper, unit-tested.
fn order_playlist_candidates(
    mut scored: Vec<(Track, usize, usize, usize)>,
    lim: usize,
) -> Vec<Track> {
    scored.sort_by_key(|(_, count, seed_idx, pos)| (std::cmp::Reverse(*count), *pos, *seed_idx));
    scored.into_iter().take(lim).map(|(t, _, _, _)| t).collect()
}

impl<'a> ApiClient<'a> {
    pub fn new(provider: &'a dyn TokenProvider, storefront: &str) -> Result<Self> {
        Self::new_with_base(provider, storefront, "https://amp-api.music.apple.com")
    }

    pub fn new_with_base(
        provider: &'a dyn TokenProvider,
        storefront: &str,
        base: &str,
    ) -> Result<Self> {
        Ok(Self {
            provider,
            http: shared_api_http().clone(),
            storefront: storefront.to_string(),
            base: base.to_string(),
        })
    }

    fn catalog_url(&self, path: &str) -> String {
        format!("{}/v1/catalog/{}{}", self.base, self.storefront, path)
    }

    pub fn auth_headers(&self, needs_user: bool) -> Result<reqwest::header::HeaderMap> {
        let dev = self.provider.developer_token()?;
        let mut h = reqwest::header::HeaderMap::new();
        let bearer = format!("Bearer {dev}");
        h.insert(
            reqwest::header::AUTHORIZATION,
            bearer
                .parse()
                .map_err(|e| CoreError::Http(format!("bad token header: {e}")))?,
        );
        // Required by amp-api for web-player tokens; harmless on the official endpoint.
        h.insert(
            reqwest::header::ORIGIN,
            "https://music.apple.com"
                .parse()
                .map_err(|e| CoreError::Http(format!("bad origin header: {e}")))?,
        );
        h.insert(
            reqwest::header::REFERER,
            "https://music.apple.com/"
                .parse()
                .map_err(|e| CoreError::Http(format!("bad referer header: {e}")))?,
        );
        h.insert(
            reqwest::header::ACCEPT,
            "application/json"
                .parse()
                .map_err(|e| CoreError::Http(format!("bad accept header: {e}")))?,
        );
        if needs_user {
            let mut_ = self
                .provider
                .music_user_token()
                .ok_or(CoreError::MissingUserToken)?;
            let parsed: reqwest::header::HeaderValue = mut_
                .parse()
                .map_err(|e| CoreError::Http(format!("bad MUT header: {e}")))?;
            h.insert("Music-User-Token", parsed.clone());
            h.insert("Media-User-Token", parsed);
        }
        Ok(h)
    }

    pub async fn search(&self, term: &str, limit: u8) -> Result<SearchResults> {
        self.search_paged(term, limit, 0).await
    }

    /// `search` with a result-page offset. Starved autoplay passes deeper
    /// pages so fixed windows (station top-N, artist top-25, charts) keep
    /// yielding fresh tracks instead of the same exhausted page.
    pub async fn search_paged(&self, term: &str, limit: u8, offset: u32) -> Result<SearchResults> {
        let url = self.catalog_url("/search");
        let (status, v) = self
            .fetch_cached(
                url,
                false,
                &[
                    ("term", term.to_string()),
                    ("limit", limit.to_string()),
                    ("offset", offset.to_string()),
                    ("types", "songs,albums,playlists,artists".to_string()),
                ],
            )
            .await?;
        if !status.is_success() {
            return Err(CoreError::Http(format!("search: http {}", status)));
        }
        Ok(parse_search_response(&v))
    }

    async fn get_json(&self, url: String, needs_user: bool) -> Result<serde_json::Value> {
        let (status, v) = self.fetch_json(url, needs_user).await?;
        if !status.is_success() {
            return Err(CoreError::Http(format!("api: http {}", status)));
        }
        Ok(v)
    }

    async fn fetch_json(
        &self,
        url: String,
        needs_user: bool,
    ) -> Result<(reqwest::StatusCode, serde_json::Value)> {
        self.fetch_cached(url, needs_user, &[]).await
    }

    /// Cached GET with one 429/503 backoff retry. `query` pairs join the
    /// cache key. Only `/v1/catalog/` successes are cached (library data
    /// mutates); errors are never cached. Mutations must NOT use this.
    async fn fetch_cached(
        &self,
        url: String,
        needs_user: bool,
        query: &[(&str, String)],
    ) -> Result<(reqwest::StatusCode, serde_json::Value)> {
        let mut key = url.clone();
        for (k, v) in query {
            key.push('|');
            key.push_str(k);
            key.push('=');
            key.push_str(v);
        }
        let use_cache = cacheable_url(&url);
        if use_cache {
            if let Some(v) = cached_get(&key) {
                return Ok((reqwest::StatusCode::OK, v));
            }
        }
        let mut retried = false;
        loop {
            let headers = self.auth_headers(needs_user)?;
            let res = self
                .http
                .get(url.clone())
                .headers(headers)
                .query(query)
                .send()
                .await
                .map_err(|e| CoreError::Http(e.to_string()))?;
            let status = res.status();
            if backoff_once(status, retried).await {
                retried = true;
                continue;
            }
            if status.is_success() {
                let v = res
                    .json()
                    .await
                    .map_err(|e| CoreError::Http(e.to_string()))?;
                if use_cache {
                    cached_put(&key, &v);
                }
                return Ok((status, v));
            }
            return Ok((status, serde_json::Value::Null));
        }
    }

    /// Top charts (songs/albums/playlists). Catalog only, no MUT needed.
    pub async fn charts(&self, limit: u8) -> Result<SearchResults> {
        let url = self.catalog_url("/charts");
        let (status, v) = self
            .fetch_cached(
                url,
                false,
                &[
                    ("types", "songs,albums,playlists".to_string()),
                    ("limit", limit.to_string()),
                ],
            )
            .await?;
        if !status.is_success() {
            return Err(CoreError::Http(format!("charts: http {}", status)));
        }
        Ok(parse_charts_response(&v))
    }

    /// Artist, top songs, similar artists, and their albums.
    /// `?include=albums` alone truncates the to-many relationship, which
    /// can hide a brand-new single behind a large back catalog — so the
    /// relationship endpoint is paged as well, merged (deduped), and
    /// sorted newest-first. Views, editorial notes, and header art ride
    /// the same call; a storefront that rejects that query falls back to
    /// albums only.
    pub async fn get_artist(&self, id: &str) -> Result<ArtistDetail> {
        let rich = self.catalog_url(&format!(
            "/artists/{id}?include=albums&views=top-songs,similar-artists&extend=editorialNotes,editorialArtwork"
        ));
        let v = match self.get_json(rich, false).await {
            Ok(v) => v,
            Err(_) => {
                self.get_json(
                    self.catalog_url(&format!("/artists/{id}?include=albums")),
                    false,
                )
                .await?
            }
        };
        let mut detail = parse_artist_detail(&v)
            .ok_or_else(|| CoreError::Http("artist: empty response".into()))?;
        let href = v
            .pointer("/data/0/relationships/albums/href")
            .and_then(|h| h.as_str())
            .map(str::to_string);
        let mut next = Some(
            href.unwrap_or_else(|| self.catalog_url(&format!("/artists/{id}/albums?limit=100"))),
        );
        let mut seen: std::collections::HashSet<String> =
            detail.albums.iter().map(|a| a.id.clone()).collect();
        // Cap pages so a huge catalog can't loop forever (5 × 100).
        for _ in 0..5 {
            let url = match next.take() {
                Some(u) => u,
                None => break,
            };
            let url = if url.starts_with("http") {
                url
            } else {
                format!("{}{}", self.base.trim_end_matches('/'), url)
            };
            let page = match self.fetch_json(url, false).await {
                Ok((status, v)) if status.is_success() => v,
                _ => break,
            };
            let (albums, more) = parse_artist_albums_page(&page);
            if albums.is_empty() && more.is_none() {
                break;
            }
            for a in albums {
                if seen.insert(a.id.clone()) {
                    detail.albums.push(a);
                }
            }
            next = more;
        }
        detail.albums = dedupe_albums(std::mem::take(&mut detail.albums));
        sort_albums_newest_first(&mut detail.albums);
        Ok(detail)
    }

    /// Album + its tracks (`?include=tracks`).
    pub async fn get_album(&self, id: &str) -> Result<AlbumDetail> {
        let v = self
            .get_json(
                self.catalog_url(&format!("/albums/{id}?include=tracks")),
                false,
            )
            .await?;
        parse_album_detail(&v).ok_or_else(|| CoreError::Http("album: empty response".into()))
    }

    /// Animated cover (Apple Motion) for an album (`?extend=editorialVideo`).
    /// `None` when the album carries no motion art — the common case.
    /// Undocumented field, so this stays a separate best-effort call:
    /// list/detail fetches never depend on it.
    pub async fn album_motion_artwork(&self, album_id: &str) -> Result<Option<MotionArtwork>> {
        let v = self
            .get_json(
                self.catalog_url(&format!("/albums/{album_id}?extend=editorialVideo")),
                false,
            )
            .await?;
        Ok(v.get("data")
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .and_then(parse_motion_artwork))
    }

    /// Animated cover for a song, resolved through its album
    /// (`relationships.albums`), plus that album id so callers store one
    /// manifest per album. Library-song ids are mapped to catalog ids
    /// first. Art is `None` when the song/album has no motion art.
    pub async fn song_motion_artwork(
        &self,
        song_id: &str,
    ) -> Result<(Option<String>, Option<MotionArtwork>)> {
        let catalog_id = if Self::is_library_song_id(song_id) {
            self.catalog_id_for_library_song(song_id)
                .await
                .unwrap_or_else(|_| song_id.to_string())
        } else {
            song_id.to_string()
        };
        let song = self.get_song(&catalog_id).await?;
        let album_id = song
            .get("data")
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .and_then(|i| i.get("relationships"))
            .and_then(|r| r.get("albums"))
            .and_then(|a| a.get("data"))
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .and_then(|i| i.get("id"))
            .and_then(|id| id.as_str());
        match album_id {
            Some(id) => {
                let art = self.album_motion_artwork(id).await?;
                Ok((Some(id.to_string()), art))
            }
            None => Ok((None, None)),
        }
    }

    /// Playlist + its tracks. Library ids (`p.…`) hit `/v1/me/...` (needs MUT),
    /// numeric ids hit the catalog.
    pub async fn get_playlist(&self, id: &str) -> Result<PlaylistDetail> {
        let v = if id.starts_with("p.") {
            let url = format!("{}/v1/me/library/playlists/{id}?include=tracks", self.base);
            self.get_json(url, true).await?
        } else {
            self.get_json(
                self.catalog_url(&format!("/playlists/{id}?include=tracks")),
                false,
            )
            .await?
        };
        parse_playlist_detail(&v).ok_or_else(|| CoreError::Http("playlist: empty response".into()))
    }

    /// The user's library playlists (needs MUT).
    pub async fn library_playlists(&self) -> Result<Vec<Playlist>> {
        let url = format!("{}/v1/me/library/playlists?limit=100", self.base);
        let v = self.get_json(url, true).await?;
        Ok(parse_library_playlists(&v))
    }

    /// True when `song_id` exists in this account's catalog storefront.
    pub async fn catalog_song_exists(&self, song_id: &str) -> Result<bool> {
        if song_id.trim().is_empty() {
            return Ok(false);
        }
        let url = reqwest::Url::parse(&self.catalog_url(&format!("/songs/{song_id}")))
            .map_err(|e| CoreError::Http(format!("catalog song url: {e}")))?;
        let (status, _) = self.fetch_url(url, false).await?;
        Ok(status.is_success())
    }

    /// Re-resolve a catalog song id for the user's storefront (search fallback).
    pub async fn resolve_catalog_song_id(
        &self,
        song_id: &str,
        artist: &str,
        title: &str,
    ) -> Result<String> {
        if !song_id.trim().is_empty() && self.catalog_song_exists(song_id).await? {
            return Ok(song_id.to_string());
        }
        let term = format!("{title} {artist}").trim().to_string();
        if term.is_empty() {
            return Ok(song_id.to_string());
        }
        let results = self.search(&term, 10).await?;
        Ok(pick_best_track_match(&results.tracks, title, artist)
            .map(|t| t.id.clone())
            .unwrap_or_else(|| song_id.to_string()))
    }

    /// Line-level lyrics (`/songs/{id}/lyrics`). Often plain text only.
    /// Subscriber-gated: needs the MUT.
    pub async fn get_lyrics(&self, song_id: &str) -> Result<Lyrics> {
        let v = self
            .get_json(self.catalog_url(&format!("/songs/{song_id}/lyrics")), true)
            .await?;
        parse_lyrics(&v)
            .ok_or_else(|| CoreError::Http("lyrics: none published for this song".into()))
    }

    /// Account storefront (e.g. `us`, `it`). Needs MUT.
    pub async fn user_storefront(&self) -> Result<String> {
        let url = format!("{}/v1/me/storefront", self.base.trim_end_matches('/'));
        let v = self.get_json(url, true).await?;
        v.get("data")
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .and_then(|i| i.get("id"))
            .and_then(|id| id.as_str())
            .map(str::to_string)
            .ok_or_else(|| CoreError::Http("storefront: missing id".into()))
    }

    /// BCP-47 tag for `l[lyrics]` (Apple expects `en-US`, not `en-us`).
    fn lyrics_locale_for_storefront(storefront: &str) -> String {
        match storefront.to_ascii_lowercase().as_str() {
            "us" => "en-US".into(),
            "gb" => "en-GB".into(),
            "au" => "en-AU".into(),
            "ca" => "en-CA".into(),
            "it" => "it-IT".into(),
            "de" => "de-DE".into(),
            "fr" => "fr-FR".into(),
            "es" => "es-ES".into(),
            "jp" => "ja-JP".into(),
            "kr" => "ko-KR".into(),
            "cn" => "zh-Hans-CN".into(),
            "tw" => "zh-Hant-TW".into(),
            other => {
                if other.contains('-') {
                    other.to_string()
                } else {
                    format!("{}-{}", other, other.to_uppercase())
                }
            }
        }
    }

    /// Script tag for `l[script]` (`en-Latn`, not bare `Latn`).
    fn lyrics_script_for_storefront(storefront: &str) -> String {
        match storefront.to_ascii_lowercase().as_str() {
            "cn" => "zh-Hans".into(),
            "tw" => "zh-Hant".into(),
            "jp" => "ja-Jpan".into(),
            "kr" => "ko-Hang".into(),
            other => {
                let locale = Self::lyrics_locale_for_storefront(other);
                let lang = locale.split('-').next().unwrap_or("en");
                format!("{}-Latn", lang)
            }
        }
    }

    fn syllable_lyrics_url(&self, song_id: &str, query: &[(&str, &str)]) -> Result<reqwest::Url> {
        let mut url =
            reqwest::Url::parse(&self.catalog_url(&format!("/songs/{song_id}/syllable-lyrics")))
                .map_err(|e| CoreError::Http(format!("syllable url: {e}")))?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(url)
    }

    async fn fetch_url(
        &self,
        url: reqwest::Url,
        needs_user: bool,
    ) -> Result<(reqwest::StatusCode, serde_json::Value)> {
        // Reuse the cached path: Url Display already includes the query.
        self.fetch_cached(url.to_string(), needs_user, &[]).await
    }

    /// Word/syllable-timed TTML (`/songs/{id}/syllable-lyrics`). One amp-api
    /// request with storefront locale; on 404 retries plain `extend=ttmlLocalizations`.
    /// Retries once on 429.
    pub async fn get_syllable_lyrics(&self, song_id: &str) -> Result<Lyrics> {
        let locale = Self::lyrics_locale_for_storefront(&self.storefront);
        let script = Self::lyrics_script_for_storefront(&self.storefront);
        let localized = [
            ("l[lyrics]", locale.as_str()),
            ("l[script]", script.as_str()),
            ("extend", "ttmlLocalizations"),
        ];
        let extend_only = [("extend", "ttmlLocalizations")];

        let parse_syllable = |v: &serde_json::Value| -> Option<Lyrics> {
            parse_lyrics(v).map(|mut lyrics| {
                lyrics.source = "apple-syllable".into();
                lyrics
            })
        };

        let localized_url = self.syllable_lyrics_url(song_id, &localized)?;
        let (status, v) = self.fetch_url(localized_url, true).await?;
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            let retry_url = self.syllable_lyrics_url(song_id, &localized)?;
            let (status2, v2) = self.fetch_url(retry_url, true).await?;
            if status2.is_success() {
                return parse_syllable(&v2)
                    .ok_or_else(|| CoreError::Http("syllable-lyrics: unparsable".into()));
            }
            return Err(CoreError::Http(format!(
                "syllable-lyrics: http {}",
                status2
            )));
        }
        if status.is_success() {
            return parse_syllable(&v)
                .ok_or_else(|| CoreError::Http("syllable-lyrics: unparsable".into()));
        }
        if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::BAD_REQUEST {
            let ext_url = self.syllable_lyrics_url(song_id, &extend_only)?;
            let (status2, v2) = self.fetch_url(ext_url, true).await?;
            if status2.is_success() {
                return parse_syllable(&v2)
                    .ok_or_else(|| CoreError::Http("syllable-lyrics: unparsable (extend)".into()));
            }
            return Err(CoreError::Http(format!(
                "syllable-lyrics: http {}",
                status2
            )));
        }
        Err(CoreError::Http(format!("syllable-lyrics: http {}", status)))
    }

    /// Free fallback lyrics (LRCLIB, no key) with line timings preserved.
    pub async fn get_lyrics_lrclib(&self, artist: &str, title: &str) -> Result<Lyrics> {
        fetch_lrclib_with(&self.http, artist, title).await
    }

    /// True when `id` is a library-song id (`i.…`), not a catalog id.
    pub fn is_library_song_id(id: &str) -> bool {
        id.starts_with("i.")
    }

    /// Playlist track `type` for an id (catalog ids must be resolved before POST).
    pub fn playlist_track_type_for_id(id: &str) -> &'static str {
        if Self::is_library_song_id(id) {
            "library-songs"
        } else {
            "songs"
        }
    }

    /// Add catalog songs to the user's library / favorites (needs MUT).
    /// Explicit user action — never called implicitly by playlist flows.
    pub async fn add_to_library(&self, song_ids: &[String]) -> Result<usize> {
        let catalog_ids: Vec<String> = song_ids
            .iter()
            .filter(|id| !Self::is_library_song_id(id))
            .cloned()
            .collect();
        // Library-song ids are already in the library.
        if catalog_ids.is_empty() {
            return Ok(song_ids.len());
        }
        self.add_catalog_songs_to_library(&catalog_ids).await?;
        Ok(song_ids.len())
    }

    /// Low-level library add used by [`ApiClient::add_to_library`] and by the
    /// playlist fallback path (only after the catalog-only attempt fails).
    async fn add_catalog_songs_to_library(&self, catalog_ids: &[String]) -> Result<()> {
        if catalog_ids.is_empty() {
            return Ok(());
        }
        let headers = self.auth_headers(true)?;
        let url = format!("{}/v1/me/library", self.base.trim_end_matches('/'));
        let ids_param = catalog_ids.join(",");
        let res = self
            .http
            .post(url)
            .headers(headers)
            .query(&[("ids[songs]", ids_param)])
            .body("")
            .send()
            .await
            .map_err(|e| CoreError::Http(e.to_string()))?;
        let status = res.status();
        if status.is_success() {
            return Ok(());
        }
        let detail = Self::http_error_detail(res).await;
        Err(CoreError::Http(format!(
            "add-to-library: http {}{}",
            status, detail
        )))
    }

    /// Map a library-song id (`i.…`) back to its catalog id (needs MUT).
    /// Catalog-only endpoints (stations, song views) 404 on library ids.
    /// Tries both API bases like the mutation paths (MusicKit itself talks
    /// to the official one), then the library resource's own
    /// `playParams.catalogId`, which survives when the mapping endpoint 404s.
    pub async fn catalog_id_for_library_song(&self, library_id: &str) -> Result<String> {
        let mut bases = vec![self.base.trim_end_matches('/').to_string()];
        let official = "https://api.music.apple.com";
        if !bases.iter().any(|b| b == official) {
            bases.push(official.into());
        }
        let mut last_err = format!("catalog-id: no mapping for {library_id}");
        for base in &bases {
            let url = format!(
                "{}/v1/me/library/songs/{library_id}/catalog",
                base.trim_end_matches('/')
            );
            match self.get_json(url, true).await {
                Ok(v) => {
                    if let Some(id) = parse_single_resource_id(&v) {
                        return Ok(id);
                    }
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        // Same bases, full resource: playParams.catalogId (or a catalog
        // relationship) often resolves what /catalog won't.
        for base in &bases {
            let url = format!(
                "{}/v1/me/library/songs/{library_id}",
                base.trim_end_matches('/')
            );
            match self.get_json(url, true).await {
                Ok(v) => {
                    if let Some(id) = parse_library_catalog_id(&v) {
                        return Ok(id);
                    }
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        Err(CoreError::Http(last_err))
    }

    /// Library song fields (needs MUT). Works when the catalog song is gone
    /// (uploads, region-blocked, fuse) — title, album, duration, and artwork
    /// still live on the library resource.
    pub async fn library_song(&self, library_id: &str) -> Result<LibrarySong> {
        let url = format!(
            "{}/v1/me/library/songs/{library_id}",
            self.base.trim_end_matches('/')
        );
        let v = self.get_json(url, true).await?;
        parse_library_song(&v)
            .ok_or_else(|| CoreError::Http(format!("library-song: no attributes for {library_id}")))
    }

    /// `(title, artist)` for a library-song id (needs MUT). Works even when
    /// the catalog mapping is gone (uploads, stale entries) — feeds the
    /// metadata retry that re-finds the song by search.
    pub async fn library_song_attrs(&self, library_id: &str) -> Result<(String, String)> {
        let song = self.library_song(library_id).await?;
        if song.artist.is_empty() {
            return Err(CoreError::Http(format!(
                "library-song: no artist for {library_id}"
            )));
        }
        Ok((song.title, song.artist))
    }

    /// Map a catalog song id to its library-song id (needs MUT + song in library).
    pub async fn library_song_id_for_catalog(&self, catalog_id: &str) -> Result<String> {
        let v = self
            .get_json(
                self.catalog_url(&format!("/songs/{catalog_id}/library")),
                true,
            )
            .await?;
        parse_single_resource_id(&v)
            .ok_or_else(|| CoreError::Http(format!("library-id: no mapping for {catalog_id}")))
    }

    /// Resolve catalog ids to library-song ids for playlist mutation.
    async fn resolve_library_song_ids(&self, song_ids: &[String]) -> Result<Vec<String>> {
        let catalog_ids: Vec<String> = song_ids
            .iter()
            .filter(|id| !Self::is_library_song_id(id))
            .cloned()
            .collect();
        if !catalog_ids.is_empty() {
            self.add_catalog_songs_to_library(&catalog_ids).await?;
            // Apple notes a delay before new library resources are queryable.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }
        let mut resolved = Vec::with_capacity(song_ids.len());
        for id in song_ids {
            if Self::is_library_song_id(id) {
                resolved.push(id.clone());
            } else {
                resolved.push(self.library_song_id_for_catalog(id).await?);
            }
        }
        Ok(resolved)
    }

    async fn post_playlist_tracks(
        &self,
        base: &str,
        playlist_id: &str,
        body: &serde_json::Value,
    ) -> Result<()> {
        let headers = self.auth_headers(true)?;
        let url = format!(
            "{}/v1/me/library/playlists/{playlist_id}/tracks",
            base.trim_end_matches('/')
        );
        let res = self
            .http
            .post(url)
            .headers(headers)
            .json(body)
            .send()
            .await
            .map_err(|e| CoreError::Http(e.to_string()))?;
        let status = res.status();
        if status.is_success() {
            return Ok(());
        }
        let detail = Self::http_error_detail(res).await;
        Err(CoreError::Http(format!(
            "add-to-playlist: http {status}{detail}"
        )))
    }

    /// DELETE variant with an `ids[library-songs]` query and no body —
    /// byte-for-byte what Apple's own web client sends (`&mode=all` is
    /// mandatory; without it amp-api 400s "No mode supplied"). MusicKit
    /// likewise never puts a body on DELETE (params go in the query).
    async fn delete_playlist_tracks_query(
        &self,
        base: &str,
        playlist_id: &str,
        library_ids: &[String],
        mode: &str,
    ) -> Result<()> {
        let headers = self.auth_headers(true)?;
        let url = format!(
            "{}/v1/me/library/playlists/{playlist_id}/tracks",
            base.trim_end_matches('/')
        );
        let res = self
            .http
            .delete(url)
            .headers(headers)
            .query(&[
                ("ids[library-songs]", library_ids.join(",")),
                ("mode", mode.to_string()),
            ])
            .send()
            .await
            .map_err(|e| CoreError::Http(e.to_string()))?;
        let status = res.status();
        if status.is_success() {
            return Ok(());
        }
        let detail = Self::http_error_detail(res).await;
        Err(CoreError::Http(format!("http {status}{detail}")))
    }

    /// Map ids to library-song ids via read-only lookup (no library mutation,
    /// unlike [`ApiClient::resolve_library_song_ids`]). Unmappable ids are
    /// skipped.
    async fn map_to_library_ids_readonly(&self, song_ids: &[String]) -> Vec<String> {
        let mut out = Vec::with_capacity(song_ids.len());
        for id in song_ids {
            if Self::is_library_song_id(id) {
                out.push(id.clone());
            } else if let Ok(mapped) = self.library_song_id_for_catalog(id).await {
                out.push(mapped);
            }
        }
        out
    }

    /// DELETE playlist tracks on every API base until one accepts.
    /// `mode` is `all` (every copy of those ids) or `one` (a single copy).
    async fn try_delete_tracks(
        &self,
        playlist_id: &str,
        song_ids: &[String],
        mode: &str,
    ) -> Result<()> {
        if song_ids.is_empty() {
            return Ok(());
        }
        let mut bases = vec![self.base.trim_end_matches('/').to_string()];
        let official = "https://api.music.apple.com";
        if !bases.iter().any(|b| b == official) {
            bases.push(official.into());
        }
        let library_ids = self.map_to_library_ids_readonly(song_ids).await;
        if library_ids.is_empty() {
            return Err(CoreError::Http(
                "remove-from-playlist: no library ids (songs not in library?)".into(),
            ));
        }
        let mut trail: Vec<String> = Vec::new();
        for base in &bases {
            match self
                .delete_playlist_tracks_query(base, playlist_id, &library_ids, mode)
                .await
            {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let tag = if base.contains("amp-api") {
                        "amp"
                    } else {
                        "official"
                    };
                    trail.push(format!("query@{tag}: {e}"));
                }
            }
        }
        Err(CoreError::Http(format!(
            "remove-from-playlist: failed [{}]",
            trail.join("; ")
        )))
    }

    /// Remove songs from a library playlist (needs MUT). Only library
    /// playlists (`p.…`) are mutable — catalog playlists are read-only.
    /// Sends exactly what Apple's web client sends (`DELETE …/tracks`
    /// with `?ids[library-songs]=…&mode=all`, no body), trying reported
    /// library ids plus read-only-mapped catalog ids across both API
    /// bases. Failures carry a per-attempt trail (`query@base: status`).
    pub async fn remove_from_playlist(
        &self,
        playlist_id: &str,
        song_ids: &[String],
    ) -> Result<usize> {
        if song_ids.is_empty() {
            return Ok(0);
        }
        self.try_delete_tracks(playlist_id, song_ids, "all").await?;
        Ok(song_ids.len())
    }

    /// Drop extra copies of songs already on the playlist, keeping the
    /// first of each. Same-id extras use `mode=one` so the kept row stays
    /// where it is. If Apple rejects `mode=one`, that song is removed and
    /// added back once (it moves to the end).
    pub async fn remove_duplicate_tracks(
        &self,
        playlist_id: &str,
        tracks: &[Track],
    ) -> Result<usize> {
        let plan = duplicate_track_removals(tracks);
        if plan.is_empty() {
            return Ok(0);
        }
        if !plan.remove_all.is_empty() {
            self.remove_from_playlist(playlist_id, &plan.remove_all)
                .await?;
        }
        for (id, extra) in plan.remove_one {
            let mut collapsed = false;
            for _ in 0..extra {
                if self
                    .try_delete_tracks(playlist_id, std::slice::from_ref(&id), "one")
                    .await
                    .is_err()
                {
                    collapsed = true;
                    break;
                }
            }
            if collapsed {
                self.remove_from_playlist(playlist_id, std::slice::from_ref(&id))
                    .await?;
                self.add_to_playlist(playlist_id, &[id]).await?;
            }
        }
        Ok(plan.removed)
    }

    async fn http_error_detail(res: reqwest::Response) -> String {
        let text = res.text().await.unwrap_or_default();
        if text.is_empty() {
            return String::new();
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(errors) = v.get("errors").and_then(|e| e.as_array()) {
                let parts: Vec<String> = errors
                    .iter()
                    .filter_map(|e| {
                        let title = e.get("title").and_then(|t| t.as_str()).unwrap_or("");
                        let detail = e.get("detail").and_then(|d| d.as_str()).unwrap_or("");
                        if !detail.is_empty() {
                            Some(format!("{title}: {detail}"))
                        } else if !title.is_empty() {
                            Some(title.to_string())
                        } else {
                            None
                        }
                    })
                    .collect();
                if !parts.is_empty() {
                    return format!(" ({})", parts.join("; "));
                }
            }
        }
        let trimmed: String = text.chars().take(200).collect();
        if trimmed.is_empty() {
            String::new()
        } else {
            format!(" ({trimmed})")
        }
    }

    /// Add songs to a library playlist (needs MUT).
    /// Catalog-only first so the call never pollutes the user's library /
    /// favorites as a side effect. Only if every catalog attempt fails do we
    /// fall back to resolving library-song ids (which does add to library).
    /// Use [`ApiClient::add_to_library`] for the explicit "Add to favorites" action.
    pub async fn add_to_playlist(&self, playlist_id: &str, song_ids: &[String]) -> Result<usize> {
        if song_ids.is_empty() {
            return Ok(0);
        }
        let catalog_ids: Vec<String> = song_ids
            .iter()
            .filter(|id| !Self::is_library_song_id(id))
            .cloned()
            .collect();

        let mut bases = vec![self.base.trim_end_matches('/').to_string()];
        let official = "https://api.music.apple.com";
        if !bases.iter().any(|b| b == official) {
            bases.push(official.into());
        }

        let mut last_err: Option<CoreError> = None;

        // Pass 1: catalog ids only — no library side effects.
        let mut catalog_bodies: Vec<serde_json::Value> = Vec::new();
        if !catalog_ids.is_empty() {
            catalog_bodies.push(Self::add_tracks_body_with_type(&catalog_ids, "songs"));
        } else {
            catalog_bodies.push(Self::add_tracks_body(song_ids));
        }
        for base in &bases {
            for body in &catalog_bodies {
                match self.post_playlist_tracks(base, playlist_id, body).await {
                    Ok(()) => return Ok(song_ids.len()),
                    Err(e) => last_err = Some(e),
                }
            }
        }

        // Pass 2 (fallback): resolve library-song ids, then retry. This path
        // adds the songs to the library — only reached when catalog POSTs fail.
        let library_ids = self.resolve_library_song_ids(song_ids).await?;
        let library_bodies = vec![
            Self::add_tracks_body(&library_ids),
            Self::add_tracks_body_with_type(&library_ids, "songs"),
        ];
        for base in &bases {
            for body in &library_bodies {
                match self.post_playlist_tracks(base, playlist_id, body).await {
                    Ok(()) => return Ok(song_ids.len()),
                    Err(e) => last_err = Some(e),
                }
            }
        }
        Err(last_err.unwrap_or_else(|| CoreError::Http("add-to-playlist: failed".into())))
    }

    /// Create a library playlist (needs MUT). Returns the new playlist id.
    pub async fn create_playlist(&self, name: &str) -> Result<String> {
        let headers = self.auth_headers(true)?;
        let body = serde_json::json!({ "attributes": { "name": name } });
        let url = format!("{}/v1/me/library/playlists", self.base);
        let res = self
            .http
            .post(url)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| CoreError::Http(e.to_string()))?;
        if !res.status().is_success() {
            return Err(CoreError::Http(format!(
                "create-playlist: http {}",
                res.status()
            )));
        }
        let v: serde_json::Value = res
            .json()
            .await
            .map_err(|e| CoreError::Http(e.to_string()))?;
        v.get("data")
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .and_then(|item| item.get("id"))
            .and_then(|id| id.as_str())
            .map(str::to_string)
            .ok_or_else(|| CoreError::Http("create-playlist: no id returned".into()))
    }

    /// Rename a library playlist (needs MUT). Undocumented sibling of the
    /// create endpoint: `PATCH /v1/me/library/playlists/{id}` with
    /// `{"attributes":{"name":…}}`, mirroring MusicKit's
    /// `LibraryPlaylistCreationRequest` shape. Tries both API bases like the
    /// other mutation paths; failures carry the per-attempt trail.
    pub async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(CoreError::Http("rename-playlist: empty name".into()));
        }
        let headers = self.auth_headers(true)?;
        let body = serde_json::json!({ "attributes": { "name": name } });
        let mut bases = vec![self.base.trim_end_matches('/').to_string()];
        let official = "https://api.music.apple.com";
        if !bases.iter().any(|b| b == official) {
            bases.push(official.into());
        }
        let mut trail: Vec<String> = Vec::new();
        for base in &bases {
            let url = format!(
                "{}/v1/me/library/playlists/{playlist_id}",
                base.trim_end_matches('/')
            );
            let res = self
                .http
                .patch(url)
                .headers(headers.clone())
                .json(&body)
                .send()
                .await
                .map_err(|e| CoreError::Http(e.to_string()))?;
            if res.status().is_success() {
                return Ok(());
            }
            let tag = if base.contains("amp-api") {
                "amp"
            } else {
                "official"
            };
            trail.push(format!(
                "patch@{tag}: {}",
                Self::http_error_detail(res).await
            ));
        }
        Err(CoreError::Http(format!(
            "rename-playlist: failed [{}]",
            trail.join("; ")
        )))
    }

    /// Delete a library playlist (needs MUT). Undocumented: `DELETE
    /// /v1/me/library/playlists/{id}` with no body, mirroring the
    /// query-param-free shape of the tracks DELETE. Same dual-base + trail
    /// pattern as the other mutation paths.
    pub async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        let headers = self.auth_headers(true)?;
        let mut bases = vec![self.base.trim_end_matches('/').to_string()];
        let official = "https://api.music.apple.com";
        if !bases.iter().any(|b| b == official) {
            bases.push(official.into());
        }
        let mut trail: Vec<String> = Vec::new();
        for base in &bases {
            let url = format!(
                "{}/v1/me/library/playlists/{playlist_id}",
                base.trim_end_matches('/')
            );
            let res = self
                .http
                .delete(url)
                .headers(headers.clone())
                .send()
                .await
                .map_err(|e| CoreError::Http(e.to_string()))?;
            if res.status().is_success() {
                return Ok(());
            }
            let tag = if base.contains("amp-api") {
                "amp"
            } else {
                "official"
            };
            trail.push(format!(
                "delete@{tag}: {}",
                Self::http_error_detail(res).await
            ));
        }
        Err(CoreError::Http(format!(
            "delete-playlist: failed [{}]",
            trail.join("; ")
        )))
    }
    /// Flip a library playlist's visibility (`isPublic`) via the same
    /// undocumented `PATCH /v1/me/library/playlists/{id}` shape as rename.
    /// `public=true` publishes (Apple assigns `globalId`, making it
    /// shareable); `false` unpublishes. Dual-base + trail like the other
    /// mutations.
    pub async fn set_playlist_public(&self, playlist_id: &str, public: bool) -> Result<()> {
        let headers = self.auth_headers(true)?;
        let body = serde_json::json!({ "attributes": { "isPublic": public } });
        let mut bases = vec![self.base.trim_end_matches('/').to_string()];
        let official = "https://api.music.apple.com";
        if !bases.iter().any(|b| b == official) {
            bases.push(official.into());
        }
        let mut trail: Vec<String> = Vec::new();
        for base in &bases {
            let url = format!(
                "{}/v1/me/library/playlists/{playlist_id}",
                base.trim_end_matches('/')
            );
            let res = self
                .http
                .patch(url)
                .headers(headers.clone())
                .json(&body)
                .send()
                .await
                .map_err(|e| CoreError::Http(e.to_string()))?;
            if res.status().is_success() {
                return Ok(());
            }
            let tag = if base.contains("amp-api") {
                "amp"
            } else {
                "official"
            };
            trail.push(format!(
                "patch@{tag}: {}",
                Self::http_error_detail(res).await
            ));
        }
        Err(CoreError::Http(format!(
            "set-public: failed [{}]",
            trail.join("; ")
        )))
    }

    /// Share a library playlist: publish it if needed, then re-fetch and
    /// return the public link (`playParams.globalId` → catalog URL).
    /// `storefront` supplies the region (globalIds carry none). Already
    /// public + has `globalId` → returns the link with no PATCH.
    pub async fn share_library_playlist(
        &self,
        playlist_id: &str,
        storefront: &str,
    ) -> Result<String> {
        let detail = self.get_playlist(playlist_id).await?;
        if let Some(url) = detail.playlist.public_share_url(storefront) {
            return Ok(url);
        }
        self.set_playlist_public(playlist_id, true).await?;
        let detail = self.get_playlist(playlist_id).await?;
        detail.playlist.public_share_url(storefront).ok_or_else(|| {
            CoreError::Http("share: published but Apple returned no globalId".into())
        })
    }

    /// Request body for [`ApiClient::add_to_playlist`] (unit-tested shape).
    pub fn add_tracks_body(song_ids: &[String]) -> serde_json::Value {
        serde_json::json!({
            "data": song_ids
                .iter()
                .map(|id| serde_json::json!({
                    "id": id,
                    "type": Self::playlist_track_type_for_id(id)
                }))
                .collect::<Vec<_>>()
        })
    }

    pub fn add_tracks_body_with_type(song_ids: &[String], track_type: &str) -> serde_json::Value {
        serde_json::json!({
            "data": song_ids
                .iter()
                .map(|id| serde_json::json!({ "id": id, "type": track_type }))
                .collect::<Vec<_>>()
        })
    }

    /// Similar / radio tracks for a song (best-effort). Library-song ids
    /// (`i.…`) are mapped to catalog ids first — catalog-only endpoints
    /// 404 on them. Sources merge (station, song views, artist search
    /// incl. collaborators and title features) up to `limit`, skipping
    /// `exclude` (already-queued) ids. `page` offsets the pageable windows
    /// (station/search) so starved callers dig past exhausted pages instead
    /// of re-fetching them. No genre charts: regional tops share nothing
    /// with the vibe and poison autoplay — sources stay relational.
    pub async fn similar_songs(
        &self,
        song_id: &str,
        limit: u8,
        exclude: &std::collections::HashSet<String>,
        page: u32,
    ) -> Result<Vec<Track>> {
        let lim = limit.clamp(1, 25);
        let catalog_id = if Self::is_library_song_id(song_id) {
            self.catalog_id_for_library_song(song_id)
                .await
                .unwrap_or_else(|_| song_id.to_string())
        } else {
            song_id.to_string()
        };
        let mut out: Vec<Track> = Vec::new();
        let mut seen = std::collections::HashSet::from([catalog_id.clone()]);
        seen.extend(exclude.iter().cloned());
        let off = page.saturating_mul(25);
        // Seed credit first: the mainstream guard exempts it, so a session
        // about a charting artist still plays them.
        let (seed_artist, seed_title, seed_genres) = match self.get_song(&catalog_id).await {
            Ok(meta) => {
                let attrs = meta
                    .get("data")
                    .and_then(|d| d.as_array())
                    .and_then(|a| a.first())
                    .and_then(|i| i.get("attributes"));
                (
                    attrs
                        .and_then(|a| a.get("artistName"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    attrs
                        .and_then(|a| a.get("name"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("")
                        .to_string(),
                    attrs
                        .and_then(|a| a.get("genreNames"))
                        .and_then(|g| g.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                )
            }
            Err(_) => (String::new(), String::new(), Vec::new()),
        };
        let mut exempt = artist_search_terms(&seed_artist);
        for feat in featured_artists_from_title(&seed_title) {
            if !exempt.contains(&feat) {
                exempt.push(feat);
            }
        }
        // Mainstream guard for the opaque sources (station, `similar`
        // view): drop tracks by currently chart-topping artists unless the
        // seed's own credit names them. Explicit sources below (same
        // artist, searched terms) stay unfiltered.
        let denylist = self.chart_topping_artists().await;
        // Personal radio station seeded by this song.
        let station_url = self.catalog_url(&format!("/stations?filter[identity]=s.{catalog_id}"));
        if let Ok(v) = self.get_json(station_url, false).await {
            if let Some(station_id) = v
                .get("data")
                .and_then(|d| d.as_array())
                .and_then(|a| a.first())
                .and_then(|s| s.get("id"))
                .and_then(|id| id.as_str())
            {
                let tracks_url = self.catalog_url(&format!(
                    "/stations/{station_id}/tracks?limit={lim}&offset={off}"
                ));
                if let Ok(tv) = self.get_json(tracks_url, false).await {
                    let tracks: Vec<Track> = tv
                        .get("data")
                        .and_then(|d| d.as_array())
                        .map(|arr| arr.iter().map(parse_track_item).collect())
                        .unwrap_or_default();
                    let tracks = without_chart_toppers(tracks, &denylist, &exempt);
                    push_new_tracks(&mut out, &mut seen, tracks, lim as usize);
                }
            }
        }
        // More from the same artist via song views (`similar` is Apple's
        // broad graph, so it gets the same mainstream guard).
        if out.len() < lim as usize {
            let views_url =
                self.catalog_url(&format!("/songs/{catalog_id}?views=more-by-artist,similar"));
            if let Ok(v) = self.get_json(views_url, false).await {
                if let Some(item) = v
                    .get("data")
                    .and_then(|d| d.as_array())
                    .and_then(|a| a.first())
                {
                    for key in ["more-by-artist", "similar"] {
                        if out.len() >= lim as usize {
                            break;
                        }
                        let tracks: Vec<Track> = item
                            .get("views")
                            .and_then(|views| views.get(key))
                            .and_then(|view| view.get("data"))
                            .and_then(|d| d.as_array())
                            .map(|arr| arr.iter().map(parse_track_item).collect())
                            .unwrap_or_default();
                        let tracks = if key == "similar" {
                            without_chart_toppers(tracks, &denylist, &exempt)
                        } else {
                            tracks
                        };
                        push_new_tracks(&mut out, &mut seen, tracks, lim as usize);
                    }
                }
            }
        }
        // Artist catalog via search: full credit, each collaborator solo,
        // then featured artists parsed from the seed title itself (the
        // artist field often omits them, yet their catalogs are prime
        // in-vibe territory). Metadata already fetched above for the
        // mainstream-guard exemptions.
        if out.len() < lim as usize
            && (!seed_artist.is_empty() || !seed_title.is_empty() || !seed_genres.is_empty())
        {
            let mut terms = artist_search_terms(&seed_artist);
            for feat in featured_artists_from_title(&seed_title) {
                if !terms.contains(&feat) {
                    terms.push(feat);
                }
            }
            // Cap terms: each is a backend call and fills fan out over
            // many seeds — unbounded terms burst into rate limits (429).
            for term in terms.into_iter().take(5) {
                if out.len() >= lim as usize {
                    break;
                }
                if let Ok(res) = self.search_paged(&term, 25, off).await {
                    push_new_tracks(&mut out, &mut seen, res.tracks, lim as usize);
                }
            }
            // Same-genre affinity on the merged pool (stable: source
            // priority survives ties). Same-scene tracks lead; regional
            // mainstream sharing no tags with the seed sinks.
            if !seed_genres.is_empty() {
                out.sort_by_key(|t| std::cmp::Reverse(genre_overlap(&t.genres, &seed_genres)));
            }
        }
        if out.is_empty() {
            return Err(CoreError::Http("similar: none found for this song".into()));
        }
        Ok(out)
    }

    /// Apple-Music-style "Suggested" tracks for a playlist page: fan out
    /// over evenly-spaced seeds covering the whole playlist (so mixed
    /// playlists yield mixed suggestions). Candidates named by several
    /// seeds rank first; ties round-robin across seeds so no single seed
    /// can fill the batch alone. `exclude` is the playlist itself (plus
    /// anything already suggested); `page` offsets the pageable backend
    /// windows for Refresh.
    pub async fn playlist_recommendations(
        &self,
        seed_ids: &[String],
        limit: u8,
        exclude: &std::collections::HashSet<String>,
        page: u32,
    ) -> Result<Vec<Track>> {
        let lim = limit.clamp(1, 25) as usize;
        // Rotate the seed window per page so Refresh explores new slices
        // of large playlists instead of re-querying the same head seeds.
        let rotated: Vec<String> = if seed_ids.is_empty() {
            Vec::new()
        } else {
            let shift = (page as usize * 3) % seed_ids.len();
            seed_ids
                .iter()
                .cycle()
                .skip(shift)
                .take(seed_ids.len())
                .cloned()
                .collect()
        };
        let seeds = sample_playlist_seeds(&rotated, 6);
        if seeds.is_empty() {
            return Err(CoreError::Http(
                "playlist: no tracks to base suggestions on".into(),
            ));
        }
        let mut seen: std::collections::HashSet<String> = exclude.clone();
        seen.extend(seeds.iter().cloned());
        // (track, seed-agreement count, first-seed index, position in that seed's batch)
        let mut scored: Vec<(Track, usize, usize, usize)> = Vec::new();
        let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (si, seed) in seeds.iter().enumerate() {
            let per_seed_exclude = seen.clone();
            let batch = match self.similar_songs(seed, 25, &per_seed_exclude, page).await {
                Ok(b) => b,
                Err(_) => continue,
            };
            for (pi, t) in batch.into_iter().enumerate() {
                if !seen.insert(t.id.clone()) {
                    if let Some(&i) = index.get(&t.id) {
                        scored[i].1 += 1;
                    }
                    continue;
                }
                index.insert(t.id.clone(), scored.len());
                scored.push((t, 1, si, pi));
                if seen.len() >= exclude.len() + seeds.len() + lim * 4 {
                    break;
                }
            }
            if seen.len() >= exclude.len() + seeds.len() + lim * 4 {
                break;
            }
        }
        if scored.is_empty() {
            return Err(CoreError::Http(
                "suggestions: none found for this playlist".into(),
            ));
        }
        Ok(order_playlist_candidates(scored, lim))
    }

    /// Artist names currently topping the songs charts (mainstream guard).
    /// Cached upstream; empty when the charts call fails (fail-open keeps
    /// autoplay working, just unguarded).
    async fn chart_topping_artists(&self) -> Vec<String> {
        let url = self.catalog_url("/charts?types=songs&limit=100");
        let Ok(v) = self.get_json(url, false).await else {
            return Vec::new();
        };
        parse_charts_response(&v)
            .tracks
            .into_iter()
            .filter_map(|t| {
                let a = t.artist.trim().to_string();
                (!a.is_empty()).then_some(a)
            })
            .collect()
    }

    pub async fn get_song(&self, id: &str) -> Result<serde_json::Value> {
        let url = self.catalog_url(&format!("/songs/{id}"));
        let (status, v) = self.fetch_cached(url, false, &[]).await?;
        if !status.is_success() {
            return Err(CoreError::Http(format!("song: http {}", status)));
        }
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::EnvTokenProvider;

    #[test]
    fn storefront_from_locale_parses() {
        assert_eq!(storefront_from_locale("it_IT.UTF-8"), Some("it".into()));
        assert_eq!(storefront_from_locale("en_US"), Some("us".into()));
        assert_eq!(storefront_from_locale("en-US"), Some("us".into()));
        assert_eq!(storefront_from_locale("fr_FR@euro"), Some("fr".into()));
        assert_eq!(storefront_from_locale("de"), Some("de".into()));
        assert_eq!(storefront_from_locale("C.UTF-8"), None);
        assert_eq!(storefront_from_locale("C"), None);
        assert_eq!(storefront_from_locale("POSIX"), None);
        assert_eq!(storefront_from_locale(""), None);
    }

    #[test]
    fn parses_single_resource_id() {
        let v = serde_json::json!({"data": [{"id": "123", "type": "songs"}]});
        assert_eq!(parse_single_resource_id(&v).as_deref(), Some("123"));
        assert_eq!(parse_single_resource_id(&serde_json::json!({})), None);
        assert_eq!(
            parse_single_resource_id(&serde_json::json!({"data": []})),
            None
        );
    }

    #[test]
    fn genre_overlap_scores_affinity() {
        let seed = vec!["Ambient".to_string(), "Electronic".to_string()];
        assert_eq!(
            genre_overlap(&["Ambient".to_string(), "Electronic".to_string()], &seed),
            2
        );
        assert_eq!(genre_overlap(&["Hip-Hop/Rap".to_string()], &seed), 0);
        assert_eq!(genre_overlap(&[], &seed), 0);
        assert_eq!(genre_overlap(&["ambient".to_string()], &seed), 1);
    }

    #[test]
    fn artist_terms_split_collaborators() {
        assert_eq!(
            artist_search_terms("Rafilù, Hosawa & Silent Bob"),
            vec![
                "Rafilù, Hosawa & Silent Bob",
                "Rafilù",
                "Hosawa",
                "Silent Bob"
            ]
        );
        assert_eq!(
            artist_search_terms("Il Ghost feat. Silent Bob"),
            vec!["Il Ghost feat. Silent Bob", "Il Ghost", "Silent Bob"]
        );
        assert_eq!(artist_search_terms("Uzi Lvke"), vec!["Uzi Lvke"]);
        assert_eq!(artist_search_terms(""), Vec::<String>::new());
        // "and" is not a separator (Simon and Garfunkel stay whole).
        assert_eq!(
            artist_search_terms("Simon and Garfunkel"),
            vec!["Simon and Garfunkel"]
        );
    }

    #[test]
    fn playlist_seeds_sample_evenly() {
        let ids: Vec<String> = (0..10).map(|i| format!("t{i}")).collect();
        assert_eq!(
            sample_playlist_seeds(&ids, 5),
            vec!["t0", "t2", "t4", "t6", "t9"]
        );
        assert_eq!(sample_playlist_seeds(&ids, 0), Vec::<String>::new());
        assert_eq!(sample_playlist_seeds(&[], 5), Vec::<String>::new());
        let few = vec!["a".to_string(), "b".to_string()];
        assert_eq!(sample_playlist_seeds(&few, 6), few);
    }

    #[test]
    fn playlist_candidates_interleave_across_seeds() {
        fn track(id: &str) -> Track {
            Track {
                id: id.into(),
                ..Default::default()
            }
        }
        // Two seeds, all counts tied: round-robin, not seed-0-fill.
        let scored = vec![
            (track("a0"), 1, 0, 0),
            (track("a1"), 1, 0, 1),
            (track("a2"), 1, 0, 2),
            (track("b0"), 1, 1, 0),
            (track("b1"), 1, 1, 1),
            (track("b2"), 1, 1, 2),
        ];
        let out = order_playlist_candidates(scored, 4);
        let ids: Vec<&str> = out.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["a0", "b0", "a1", "b1"]);
        // Multi-seed agreement still outranks everything.
        let scored = vec![
            (track("a0"), 1, 0, 0),
            (track("solo"), 3, 1, 5),
            (track("b0"), 1, 1, 0),
        ];
        let out = order_playlist_candidates(scored, 3);
        let ids: Vec<&str> = out.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids[0], "solo");
    }

    #[test]
    fn title_features_parse() {
        assert_eq!(
            featured_artists_from_title("Potevamo (feat. Emis Killa)"),
            vec!["Emis Killa"]
        );
        assert_eq!(
            featured_artists_from_title("Autostrada Del Sole (feat. Massimo Pericolo & Crookers)"),
            vec!["Massimo Pericolo", "Crookers"]
        );
        assert_eq!(
            featured_artists_from_title("DOMANI [ft. Crookers]"),
            vec!["Crookers"]
        );
        assert_eq!(
            featured_artists_from_title("Plain Title (Remastered)"),
            Vec::<String>::new()
        );
        assert_eq!(
            featured_artists_from_title("No Brackets"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn get_cache_roundtrip_and_cap() {
        let k = |i: u64| format!("sonora-test-cap-{i}");
        for i in 0..350u64 {
            cached_put(&k(i), &serde_json::json!({"n": i}));
        }
        // Cap enforced.
        let len = get_cache().lock().unwrap().entries.len();
        assert!(len <= 300, "cache capped, got {len}");
        // Misses return None.
        assert_eq!(cached_get("sonora-test-cap-missing-xyz"), None);
    }

    #[test]
    fn chart_blocker_matches_charting_artists() {
        let dl = vec![
            "Marracash & Guè".to_string(),
            "Taylor Swift".to_string(),
            "Shiva & ANNA".to_string(),
        ];
        assert!(artist_blocked_by_charts("Marracash", &dl));
        assert!(artist_blocked_by_charts("Guè", &dl));
        assert!(artist_blocked_by_charts("Taylor Swift", &dl));
        assert!(artist_blocked_by_charts("ANNA", &dl));
        assert!(!artist_blocked_by_charts("Silent Bob & Sick Budd", &dl));
        assert!(!artist_blocked_by_charts("Emis Killa", &dl));
        assert!(!artist_blocked_by_charts("", &dl));
        assert!(!artist_blocked_by_charts("Anyone", &[]));
    }

    fn track_named(id: &str, artist: &str) -> Track {
        Track {
            id: id.into(),
            artist: artist.into(),
            ..Default::default()
        }
    }

    #[test]
    fn chart_filter_exempts_seed_credit() {
        let dl = vec!["Geolier".to_string(), "Marracash & Guè".to_string()];
        let exempt = vec!["Geolier".to_string()];
        let tracks = vec![
            track_named("1", "Geolier"),
            track_named("2", "Geolier & Shiva"),
            track_named("3", "Marracash"),
            track_named("4", "Silent Bob"),
        ];
        let out = without_chart_toppers(tracks, &dl, &exempt);
        let ids: Vec<&str> = out.iter().map(|t| t.id.as_str()).collect();
        // Seed artist (and collabs naming them) survive; unrelated topper gone.
        assert_eq!(ids, vec!["1", "2", "4"]);
    }

    #[test]
    fn artist_names_match_handles_variants() {
        assert!(artist_names_match("Guè", "Marracash & Guè"));
        assert!(artist_names_match("Silent Bob", "Silent Bob & Sick Budd"));
        assert!(!artist_names_match("Emis Killa", "Silent Bob & Sick Budd"));
        assert!(!artist_names_match("", "Anyone"));
        assert!(!artist_names_match("DJ", "DJ Khaled feat. Anyone"));
    }

    #[test]
    fn headers_require_dev_token() {
        let p = EnvTokenProvider::new("DEFINITELY_NOT_SET_XYZ");
        let c = ApiClient::new(&p, "us").unwrap();
        assert!(matches!(
            c.auth_headers(false),
            Err(CoreError::MissingDeveloperToken)
        ));
    }

    #[test]
    fn catalog_url_shape() {
        let p = EnvTokenProvider::new("X");
        let c = ApiClient::new(&p, "us").unwrap();
        assert_eq!(
            c.catalog_url("/search"),
            "https://amp-api.music.apple.com/v1/catalog/us/search"
        );
        let c2 = ApiClient::new_with_base(&p, "us", "https://api.music.apple.com").unwrap();
        assert_eq!(
            c2.catalog_url("/search"),
            "https://api.music.apple.com/v1/catalog/us/search"
        );
    }

    #[test]
    fn add_tracks_body_shape() {
        let ids = vec!["i.abc".to_string(), "i.def".to_string()];
        let b = ApiClient::add_tracks_body(&ids);
        assert_eq!(b["data"][0]["type"], "library-songs");
        assert_eq!(b["data"][1]["id"], "i.def");
    }

    #[test]
    fn playlist_track_type_classifies_ids() {
        assert_eq!(
            ApiClient::playlist_track_type_for_id("i.x"),
            "library-songs"
        );
        assert_eq!(ApiClient::playlist_track_type_for_id("123456"), "songs");
        assert!(ApiClient::is_library_song_id("i.abc"));
        assert!(!ApiClient::is_library_song_id("123456"));
        let catalog = ApiClient::add_tracks_body_with_type(&["9".into()], "songs");
        assert_eq!(catalog["data"][0]["type"], "songs");
        assert_eq!(catalog["data"][0]["id"], "9");
    }

    #[test]
    fn lyrics_locale_tags_are_bcp47() {
        assert_eq!(ApiClient::lyrics_locale_for_storefront("us"), "en-US");
        assert_eq!(ApiClient::lyrics_script_for_storefront("us"), "en-Latn");
        assert_eq!(ApiClient::lyrics_locale_for_storefront("it"), "it-IT");
        assert_eq!(ApiClient::lyrics_script_for_storefront("it"), "it-Latn");
    }

    #[tokio::test]
    async fn remove_empty_is_noop() {
        std::env::set_var("TEST_DEV_TOKEN_RM", "dummy");
        let p = EnvTokenProvider::new("TEST_DEV_TOKEN_RM");
        let c = ApiClient::new(&p, "us").unwrap();
        assert_eq!(c.remove_from_playlist("p.x", &[]).await.unwrap(), 0);
        std::env::remove_var("TEST_DEV_TOKEN_RM");
    }

    #[test]
    fn headers_include_origin_for_amp_api() {
        std::env::set_var("TEST_DEV_TOKEN_XYZ", "dummy");
        let p = EnvTokenProvider::new("TEST_DEV_TOKEN_XYZ");
        let c = ApiClient::new(&p, "us").unwrap();
        let h = c.auth_headers(false).unwrap();
        assert_eq!(
            h.get(reqwest::header::ORIGIN).unwrap(),
            "https://music.apple.com"
        );
        std::env::remove_var("TEST_DEV_TOKEN_XYZ");
    }

    #[tokio::test]
    async fn rename_empty_name_rejected() {
        std::env::set_var("TEST_DEV_TOKEN_RN", "dummy");
        let p = EnvTokenProvider::new("TEST_DEV_TOKEN_RN");
        let c = ApiClient::new(&p, "us").unwrap();
        assert!(c.rename_playlist("p.x", "   ").await.is_err());
        std::env::remove_var("TEST_DEV_TOKEN_RN");
    }

    #[test]
    fn cached_gets_enforces_entry_and_byte_caps() {
        let mut cache = CachedGets::new();
        for i in 0..(CACHE_MAX_ENTRIES + 10) {
            cache.put(format!("k{i}"), &serde_json::json!({"i": i}));
        }
        assert!(cache.entries.len() <= CACHE_MAX_ENTRIES);
        assert!(cache.get("k0").is_none(), "oldest entries evicted");
        assert_eq!(
            cache.get(&format!("k{}", CACHE_MAX_ENTRIES + 9)),
            Some(serde_json::json!({"i": CACHE_MAX_ENTRIES + 9}))
        );
        // Oversized single items are skipped instead of blowing the budget.
        let huge = serde_json::json!({ "blob": "x".repeat(CACHE_MAX_ITEM_BYTES + 16) });
        cache.put("huge".into(), &huge);
        assert!(cache.get("huge").is_none());
        assert!(cache.total_bytes <= CACHE_MAX_BYTES);
    }
}
