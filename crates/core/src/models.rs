use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Artwork {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    /// Catalog album id when the track was loaded with its album. Cover
    /// files and animated-cover manifests key off it so siblings share one.
    #[serde(default)]
    pub album_id: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub artwork: Option<Artwork>,
    #[serde(default)]
    pub isrc: Option<String>,
    /// `attributes.genreNames` (e.g. `["Ambient", "Electronic"]`) — used
    /// for same-genre affinity ranking in autoplay, never shown directly.
    #[serde(default)]
    pub genres: Vec<String>,
    /// DRM-free 30s preview (`attributes.previews[0].url`). Playable without
    /// Widevine — used as a fallback when full-track playback is unavailable.
    #[serde(default)]
    pub preview_url: Option<String>,
    /// No `attributes` object in the API resource: a tombstone for a
    /// removed/region-blocked track. Shown grayed-out, never queued, never
    /// played. (Tracks WITH metadata that the store then rejects are
    /// learned per session instead — see the UI dead-id set.)
    #[serde(default)]
    pub unavailable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Album {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub track_count: Option<u32>,
    #[serde(default)]
    pub artwork: Option<Artwork>,
    /// `attributes.isSingle` — true for single drops (albums endpoint).
    #[serde(default)]
    pub is_single: bool,
    /// `attributes.releaseDate` (`YYYY-MM-DD`) — for newest-first sorting.
    #[serde(default)]
    pub release_date: Option<String>,
    /// Animated cover renditions (HLS), when the album carries motion art.
    /// Only populated on detail fetches with `?extend=editorialVideo`.
    #[serde(default)]
    pub motion: Option<MotionArtwork>,
}

/// Release kind for artist-page grouping (Singles / EPs / Albums).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseKind {
    Single,
    Ep,
    #[default]
    Album,
}

/// Classify an album: `isSingle` (or a lone track) → Single; 2–6 tracks
/// (or a " - EP" suffixed title — Apple exposes no `isEp` flag) → EP;
/// everything else (incl. unknown shape) → Album.
pub fn release_kind(is_single: bool, track_count: Option<u32>, title: &str) -> ReleaseKind {
    if is_single || track_count == Some(1) {
        return ReleaseKind::Single;
    }
    let ep_suffix = title.trim_end().to_ascii_lowercase().ends_with(" - ep");
    if ep_suffix {
        return ReleaseKind::Ep;
    }
    match track_count {
        Some(n) if (2..=6).contains(&n) => ReleaseKind::Ep,
        _ => ReleaseKind::Album,
    }
}

/// Newest-first by `releaseDate` (`YYYY-MM-DD` sorts lexicographically);
/// undated releases sink to the bottom, order otherwise stable.
pub fn sort_albums_newest_first(albums: &mut [Album]) {
    albums.sort_by(|a, b| match (&a.release_date, &b.release_date) {
        (Some(x), Some(y)) => y.cmp(x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Playlist {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub track_count: Option<u32>,
    #[serde(default)]
    pub artwork: Option<Artwork>,
    /// Curator / description blurb when the API provides one.
    #[serde(default)]
    pub description: Option<String>,
    /// `attributes.canEdit` — `Some(true)` for user-created library playlists,
    /// `Some(false)` for Apple-curated ones, `None` when the API omits it.
    /// Callers treat `None` as "unknown, let the server decide".
    #[serde(default)]
    pub can_edit: Option<bool>,
    /// `attributes.playParams.globalId` — the catalog id Apple assigns a
    /// library playlist once it is public (absent while private). Backs
    /// [`Playlist::public_share_url`]; see the `Get a Library Playlist` docs.
    #[serde(default)]
    pub global_id: Option<String>,
    /// `attributes.isPublic` — `None` when the API omits it (catalog items).
    #[serde(default)]
    pub is_public: Option<bool>,
    /// Shareable `music.apple.com` link. Library items resolve via
    /// [`Playlist::public_share_url`] (needs `global_id`); catalog items via
    /// their `/v1/catalog/…` href. `None` means not shareable yet (private
    /// library playlist — publish first).
    #[serde(default)]
    pub share_url: Option<String>,
}

impl Playlist {
    /// Shareable link for a library playlist: `globalId` is a catalog id, so
    /// it addresses like any catalog playlist. Needs the caller's storefront
    /// (globalIds carry no region). `None` while private — either no
    /// `globalId` yet, or `isPublic: false` with a stale `globalId` Apple
    /// kept returning after unpublish.
    pub fn public_share_url(&self, storefront: &str) -> Option<String> {
        if self.is_public == Some(false) {
            return None;
        }
        let gid = self.global_id.as_deref()?;
        if gid.is_empty() || storefront.is_empty() {
            return None;
        }
        Some(format!(
            "https://music.apple.com/{storefront}/playlist/{gid}"
        ))
    }
}
/// How to delete extra copies of songs that appear more than once.
/// The first occurrence of each song is kept.
///
/// Two tracks are the same song when they share a library/catalog id, an
/// ISRC, or a title and artist (case-insensitive).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DuplicateRemoval {
    /// Ids to delete in full (`mode=all`). The kept row uses a different id.
    pub remove_all: Vec<String>,
    /// `(id, copies)` — delete that many single occurrences of `id`
    /// (`mode=one`), leaving the first one in place.
    pub remove_one: Vec<(String, usize)>,
    /// Playlist rows this plan removes.
    pub removed: usize,
}

impl DuplicateRemoval {
    pub fn is_empty(&self) -> bool {
        self.removed == 0
    }
}

fn identity_keys(track: &Track) -> Vec<String> {
    let mut keys = Vec::new();
    if !track.id.is_empty() {
        keys.push(format!("id:{}", track.id));
    }
    if let Some(isrc) = track
        .isrc
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        keys.push(format!("isrc:{}", isrc.to_ascii_lowercase()));
    }
    let title = track.title.trim().to_lowercase();
    if !title.is_empty() {
        let artist = track.artist.trim().to_lowercase();
        keys.push(format!("name:{title}\u{0}{artist}"));
    }
    keys
}

fn find_root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn union_root(parent: &mut [usize], a: usize, b: usize) {
    let ra = find_root(parent, a);
    let rb = find_root(parent, b);
    if ra != rb {
        parent[rb] = ra;
    }
}

/// Plan a duplicate-track removal. Rows that cannot be addressed (no id)
/// are left in place.
pub fn duplicate_track_removals(tracks: &[Track]) -> DuplicateRemoval {
    if tracks.len() < 2 {
        return DuplicateRemoval::default();
    }
    let mut parent: Vec<usize> = (0..tracks.len()).collect();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, track) in tracks.iter().enumerate() {
        for key in identity_keys(track) {
            if let Some(prev) = seen.insert(key, i) {
                union_root(&mut parent, prev, i);
            }
        }
    }
    let mut groups: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
    for i in 0..tracks.len() {
        groups.entry(find_root(&mut parent, i)).or_default().push(i);
    }
    let mut remove_all: Vec<String> = Vec::new();
    let mut one_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut removed = 0usize;
    for mut idxs in groups.into_values() {
        idxs.sort_unstable();
        let keeper = idxs[0];
        let keeper_id = tracks[keeper].id.as_str();
        for i in idxs.into_iter().skip(1) {
            let id = tracks[i].id.as_str();
            if id.is_empty() {
                continue;
            }
            removed += 1;
            if id == keeper_id {
                *one_counts.entry(id.to_string()).or_default() += 1;
            } else if !remove_all.iter().any(|existing| existing == id) {
                remove_all.push(id.to_string());
            }
        }
    }
    remove_all.sort();
    let mut remove_one: Vec<(String, usize)> = one_counts.into_iter().collect();
    remove_one.sort_by(|a, b| a.0.cmp(&b.0));
    DuplicateRemoval {
        remove_all,
        remove_one,
        removed,
    }
}

/// Shareable `music.apple.com` link for a catalog playlist `href`
/// (`/v1/catalog/{sf}/playlists/{id}`). `None` for library hrefs
/// (`/v1/me/...`) and anything unparseable. Pure helper, unit-tested.
pub fn catalog_share_url(href: Option<&str>) -> Option<String> {
    let rest = href?.strip_prefix("/v1/catalog/")?;
    let (storefront, tail) = rest.split_once('/')?;
    let id = tail.strip_prefix("playlists/")?;
    if storefront.is_empty() || id.is_empty() || id.contains('/') {
        return None;
    }
    Some(format!(
        "https://music.apple.com/{storefront}/playlist/{id}"
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlbumDetail {
    pub album: Album,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PlaylistDetail {
    pub playlist: Playlist,
    #[serde(default)]
    pub tracks: Vec<Track>,
    /// `true` when this detail was rebuilt from a saved offline snapshot.
    /// Missing tracks are kept as unavailable rows so the original order
    /// stays visible; only downloaded rows can be queued.
    #[serde(default)]
    pub offline: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SearchResults {
    #[serde(default)]
    pub tracks: Vec<Track>,
    #[serde(default)]
    pub albums: Vec<Album>,
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub artists: Vec<Artist>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Artist {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub artwork: Option<Artwork>,
    /// Wide editorial still for the header (`subscriptionHero` and the
    /// other full-bleed crops). Search hits usually omit it.
    #[serde(default)]
    pub banner: Option<Artwork>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ArtistDetail {
    pub artist: Artist,
    #[serde(default)]
    pub albums: Vec<Album>,
    /// `views["top-songs"]` — most-played catalog songs. Empty when this
    /// storefront has no chart for the artist.
    #[serde(default)]
    pub top_songs: Vec<Track>,
    /// `views["similar-artists"]`.
    #[serde(default)]
    pub similar: Vec<Artist>,
    /// Plain-text `editorialNotes` (`short`, else tags stripped from `standard`).
    #[serde(default)]
    pub editorial: Option<String>,
}

fn artwork_from_api(a: &serde_json::Value) -> Option<Artwork> {
    let url = a.get("url").and_then(|s| s.as_str()).unwrap_or("").trim();
    if url.is_empty() {
        return None;
    }
    Some(Artwork {
        url: url.to_string(),
        width: a.get("width").and_then(|n| n.as_u64()).map(|n| n as u32),
        height: a.get("height").and_then(|n| n.as_u64()).map(|n| n as u32),
    })
}

/// Playlist art: the normal `artwork` object, else the first entry of
/// `editorialArtwork` (a map of named crops). User-uploaded covers live
/// in one of those; an empty `url` is not art.
fn playlist_artwork(attrs: Option<&serde_json::Value>) -> Option<Artwork> {
    let attrs = attrs?;
    if let Some(art) = attrs.get("artwork").and_then(artwork_from_api) {
        return Some(art);
    }
    let editorial = attrs.get("editorialArtwork")?.as_object()?;
    editorial.values().find_map(artwork_from_api)
}

/// Animated cover art (Apple Motion): HLS video renditions from the
/// undocumented `attributes.editorialVideo` catalog field (only returned
/// with `?extend=editorialVideo`, and only some albums carry it).
/// `None` everywhere else — static artwork always wins by default.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MotionArtwork {
    /// Square (1:1) motion art — now-playing tile / player bar.
    #[serde(default)]
    pub square_hls: Option<String>,
    /// Tall (3:4) motion art — fullscreen / expanded views.
    #[serde(default)]
    pub tall_hls: Option<String>,
    /// Small square rendition (`motionDetailSquare` only, no fallback) —
    /// cheap enough for the small now-playing tile.
    #[serde(default)]
    pub square_small_hls: Option<String>,
}

/// Animated cover for one catalog resource object
/// (`{attributes: {editorialVideo: {...}}}`).
/// Square prefers `motionSquareVideo1x1` over `motionDetailSquare`; tall
/// prefers `motionTallVideo3x4` over `motionDetailTall` (each `{video: url}`).
/// `None` when no rendition is present — the common case. Pure, tested.
pub fn parse_motion_artwork(item: &serde_json::Value) -> Option<MotionArtwork> {
    let ev = item.get("attributes")?.get("editorialVideo")?;
    fn video_url(ev: &serde_json::Value, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| {
            ev.get(*k)?
                .get("video")?
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    }
    let square_hls = video_url(ev, &["motionSquareVideo1x1", "motionDetailSquare"]);
    let tall_hls = video_url(ev, &["motionTallVideo3x4", "motionDetailTall"]);
    let square_small_hls = video_url(ev, &["motionDetailSquare"]);
    if square_hls.is_none() && tall_hls.is_none() {
        return None;
    }
    Some(MotionArtwork {
        square_hls,
        tall_hls,
        square_small_hls,
    })
}

/// Parse one song resource object (`{id, attributes: {...}}`) into [`Track`].
pub fn parse_track_item(item: &serde_json::Value) -> Track {
    let attrs = item.get("attributes");
    Track {
        id: item
            .get("id")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        title: attrs
            .and_then(|a| a.get("name"))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        artist: attrs
            .and_then(|a| a.get("artistName"))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        album: attrs
            .and_then(|a| a.get("albumName"))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        album_id: None,
        duration_ms: attrs
            .and_then(|a| a.get("durationInMillis"))
            .and_then(|n| n.as_u64()),
        artwork: attrs
            .and_then(|a| a.get("artwork"))
            .and_then(artwork_from_api),
        isrc: attrs
            .and_then(|a| a.get("isrc"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        genres: attrs
            .and_then(|a| a.get("genreNames"))
            .and_then(|g| g.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        preview_url: attrs
            .and_then(|a| a.get("previews"))
            .and_then(|p| p.as_array())
            .and_then(|arr| arr.first())
            .and_then(|p| p.get("url"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        unavailable: attrs.is_none(),
    }
}

pub fn parse_album_item(item: &serde_json::Value) -> Album {
    let attrs = item.get("attributes");
    Album {
        id: item
            .get("id")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        title: attrs
            .and_then(|a| a.get("name"))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        artist: attrs
            .and_then(|a| a.get("artistName"))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        track_count: attrs
            .and_then(|a| a.get("trackCount"))
            .and_then(|n| n.as_u64())
            .map(|n| n as u32),
        artwork: attrs
            .and_then(|a| a.get("artwork"))
            .and_then(artwork_from_api),
        is_single: attrs
            .and_then(|a| a.get("isSingle"))
            .and_then(|b| b.as_bool())
            .unwrap_or(false),
        release_date: attrs
            .and_then(|a| a.get("releaseDate"))
            .and_then(|s| s.as_str())
            .map(str::to_string),
        // Motion art only comes through the detail parser (`extend=editorialVideo`).
        motion: None,
    }
}

/// Wide header still. The artist page prefers the subscription hero, then
/// the other full-bleed crops. Brand logos are not headers.
fn editorial_banner(attrs: Option<&serde_json::Value>) -> Option<Artwork> {
    let map = attrs?.get("editorialArtwork")?.as_object()?;
    const KEYS: &[&str] = &[
        "subscriptionHero",
        "bannerUber",
        "centeredFullscreenBackground",
        "storeFlowcase",
    ];
    KEYS.iter()
        .find_map(|key| map.get(*key).and_then(artwork_from_api))
}

pub fn parse_artist_item(item: &serde_json::Value) -> Artist {
    let attrs = item.get("attributes");
    Artist {
        id: item
            .get("id")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        name: attrs
            .and_then(|a| a.get("name"))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        genres: attrs
            .and_then(|a| a.get("genreNames"))
            .and_then(|g| g.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        artwork: attrs
            .and_then(|a| a.get("artwork"))
            .and_then(artwork_from_api),
        banner: editorial_banner(attrs),
    }
}

pub fn parse_playlist_item(item: &serde_json::Value) -> Playlist {
    let attrs = item.get("attributes");
    Playlist {
        id: item
            .get("id")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        name: attrs
            .and_then(|a| a.get("name").or_else(|| a.get("title")))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_string(),
        track_count: attrs
            .and_then(|a| a.get("trackCount"))
            .and_then(|n| n.as_u64())
            .map(|n| n as u32),
        artwork: playlist_artwork(attrs),
        description: attrs
            .and_then(|a| a.get("description"))
            .and_then(|d| d.get("standard").or_else(|| d.get("short")))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        can_edit: attrs
            .and_then(|a| a.get("canEdit"))
            .and_then(|b| b.as_bool()),
        global_id: attrs
            .and_then(|a| a.get("playParams"))
            .and_then(|p| p.get("globalId"))
            .and_then(|g| g.as_str())
            .map(str::to_string),
        is_public: attrs
            .and_then(|a| a.get("isPublic"))
            .and_then(|b| b.as_bool()),
        share_url: catalog_share_url(item.get("href").and_then(|s| s.as_str())),
    }
}

/// Item objects inside search/chart nodes, which look like either
/// `{"data": [...]}` or `[{"chart": ..., "data": [...]}, ...]`.
fn items_in(node: &serde_json::Value) -> Vec<&serde_json::Value> {
    if let Some(arr) = node.get("data").and_then(|d| d.as_array()) {
        return arr.iter().collect();
    }
    if let Some(arr) = node.as_array() {
        let mut out = Vec::new();
        for entry in arr {
            if let Some(data) = entry.get("data").and_then(|d| d.as_array()) {
                out.extend(data.iter());
            }
        }
        return out;
    }
    Vec::new()
}

/// Tracks inside `relationships.tracks.data` (album/playlist detail).
pub fn parse_relationship_tracks(item: &serde_json::Value) -> Vec<Track> {
    item.get("relationships")
        .and_then(|r| r.get("tracks"))
        .and_then(|t| t.get("data"))
        .and_then(|d| d.as_array())
        .map(|arr| arr.iter().map(parse_track_item).collect())
        .unwrap_or_default()
}

/// Normalize a user search term: collapse whitespace, strip wrapping
/// punctuation (leading dots break Apple's tokenizer: `.diedlonely`
/// matches worse than `diedlonely`). Pure, unit-tested.
pub fn normalize_search_term(term: &str) -> String {
    let collapsed = term.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_matches(|c: char| ".'\"“”‘’`-".contains(c))
        .trim()
        .to_string()
}

/// Lowercase alphanumeric token stream for relevance comparison.
fn relevance_key(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Relevance rank of a result name against the query (lower is better):
/// exact → prefix → whole-word → substring → no match.
fn relevance_score(name: &str, term: &str) -> u8 {
    let n = relevance_key(name);
    let t = relevance_key(term);
    if t.is_empty() {
        return 4;
    }
    if n == t {
        return 0;
    }
    if n.starts_with(&t) {
        return 1;
    }
    if n.split(' ').any(|w| w == t || w.starts_with(&t)) {
        return 2;
    }
    if n.contains(&t) {
        return 3;
    }
    4
}

/// Whether client-side relevance ranking applies to a query. Short
/// queries (artist/title names) suffer Apple's fuzzy strays; long
/// phrase-like queries are usually lyric snippets, which Apple already
/// blends in a good order (title hits, then lyric hits) — and reranking
/// those by title/artist would bury the very lyric matches sought.
pub fn should_rank_results(term: &str) -> bool {
    term.split_whitespace().count() < 4
}

/// Re-rank search results by textual relevance to the query (stable:
/// Apple's order survives ties). Puts exact artist/title hits above
/// fuzzy strays like a Coldplay song for a `.diedlonely` query.
pub fn rank_search_results(results: &mut SearchResults, term: &str) {
    results
        .tracks
        .sort_by_key(|t| relevance_score(&t.title, term).min(relevance_score(&t.artist, term)));
    results
        .albums
        .sort_by_key(|a| relevance_score(&a.title, term).min(relevance_score(&a.artist, term)));
    results
        .playlists
        .sort_by_key(|p| relevance_score(&p.name, term));
    results
        .artists
        .sort_by_key(|a| relevance_score(&a.name, term));
}

/// Merge two searches (dedupe by id per section, original order wins).
/// Used to union the raw and normalized query so punctuation cleanup
/// can only add hits, never lose them.
pub fn merge_search_results(mut a: SearchResults, b: SearchResults) -> SearchResults {
    for t in b.tracks {
        if !a.tracks.iter().any(|x| x.id == t.id) {
            a.tracks.push(t);
        }
    }
    for al in b.albums {
        if !a.albums.iter().any(|x| x.id == al.id) {
            a.albums.push(al);
        }
    }
    for p in b.playlists {
        if !a.playlists.iter().any(|x| x.id == p.id) {
            a.playlists.push(p);
        }
    }
    for ar in b.artists {
        if !a.artists.iter().any(|x| x.id == ar.id) {
            a.artists.push(ar);
        }
    }
    a
}

/// Parse `GET /v1/catalog/{storefront}/search` response into our models.
/// Only depends on documented Apple Music API shape, no network needed.
pub fn parse_search_response(json: &serde_json::Value) -> SearchResults {
    let mut out = SearchResults::default();
    let results = match json.get("results") {
        Some(r) => r,
        None => return out,
    };
    if let Some(songs) = results.get("songs") {
        out.tracks = items_in(songs)
            .iter()
            .map(|i| parse_track_item(i))
            .collect();
    }
    if let Some(albums) = results.get("albums") {
        out.albums = items_in(albums)
            .iter()
            .map(|i| parse_album_item(i))
            .collect();
    }
    if let Some(pls) = results.get("playlists") {
        out.playlists = items_in(pls)
            .iter()
            .map(|i| parse_playlist_item(i))
            .collect();
    }
    if let Some(artists) = results.get("artists") {
        out.artists = items_in(artists)
            .iter()
            .map(|i| parse_artist_item(i))
            .collect();
    }
    out
}

/// Parse `GET /v1/catalog/{storefront}/charts` (same item shapes as search,
/// nested under chart objects).
pub fn parse_charts_response(json: &serde_json::Value) -> SearchResults {
    parse_search_response(json)
}

/// Parse album detail (`?include=tracks`): first `data` entry + its tracks.
/// Carries `editorialVideo` through when the fetch used `extend=editorialVideo`.
pub fn parse_album_detail(json: &serde_json::Value) -> Option<AlbumDetail> {
    let item = json.get("data")?.as_array()?.first()?;
    let mut album = parse_album_item(item);
    album.motion = parse_motion_artwork(item);
    let mut tracks = parse_relationship_tracks(item);
    // One still per album: siblings paint the album artwork (one thumb
    // file, one texture) and carry the id motion covers are keyed by.
    if !album.id.is_empty() {
        for track in &mut tracks {
            track.album_id = Some(album.id.clone());
            if album.artwork.is_some() {
                track.artwork = album.artwork.clone();
            }
        }
    }
    Some(AlbumDetail { album, tracks })
}

/// `attributes.editorialNotes` as one plain paragraph. `short` wins;
/// `standard` is HTML and loses its tags.
fn editorial_plain(attrs: Option<&serde_json::Value>) -> Option<String> {
    let notes = attrs?.get("editorialNotes")?;
    let raw = notes
        .get("short")
        .and_then(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| notes.get("standard").and_then(|s| s.as_str()))?;
    let spaced = raw
        .replace("<br>", " ")
        .replace("<br/>", " ")
        .replace("<br />", " ")
        .replace("</p>", " ")
        .replace("<p>", " ")
        .replace("</div>", " ")
        .replace("&nbsp;", " ")
        .replace("&#160;", " ");
    let text = strip_xml_tags(&spaced);
    (!text.is_empty()).then_some(text)
}

fn view_slice<'a>(item: &'a serde_json::Value, name: &str) -> &'a [serde_json::Value] {
    item.get("views")
        .and_then(|views| views.get(name))
        .and_then(|view| view.get("data"))
        .and_then(|data| data.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Parse artist detail (`?include=albums`, optional `views` and
/// `editorialNotes`): first `data` entry, its albums, top songs, and
/// similar artists. Apple sometimes repeats an album inside the
/// relationship, so ids are deduped here (first occurrence wins); the
/// paged fetch in `get_artist` dedupes against this list as well.
pub fn parse_artist_detail(json: &serde_json::Value) -> Option<ArtistDetail> {
    let item = json.get("data")?.as_array()?.first()?;
    let albums: Vec<Album> = item
        .get("relationships")
        .and_then(|r| r.get("albums"))
        .and_then(|t| t.get("data"))
        .and_then(|d| d.as_array())
        .map(|arr| arr.iter().map(parse_album_item).collect())
        .unwrap_or_default();
    let top_songs = view_slice(item, "top-songs")
        .iter()
        .map(parse_track_item)
        .filter(|t| !t.id.is_empty() && !t.unavailable)
        .collect();
    let similar = view_slice(item, "similar-artists")
        .iter()
        .map(parse_artist_item)
        .filter(|a| !a.id.is_empty() && !a.name.is_empty())
        .collect();
    Some(ArtistDetail {
        artist: parse_artist_item(item),
        albums: dedupe_albums(albums),
        top_songs,
        similar,
        editorial: editorial_plain(item.get("attributes")),
    })
}

/// Drop repeat album entries, preserving order. Exact id repeats collapse
/// (first wins); Apple also lists the same release under different ids
/// (e.g. format variants sharing title/artist/track-count/single flag) —
/// those collapse too, keeping the newest dated entry. Genuine variants
/// (deluxe title suffixes, differing track counts, single vs album) survive.
/// Items without an id or title are always kept.
pub fn dedupe_albums(albums: Vec<Album>) -> Vec<Album> {
    fn norm(s: &str) -> String {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    }
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    // content key -> index in `out`, so a newer identical repeat replaces the older.
    let mut seen_content: std::collections::HashMap<(String, String, Option<u32>, bool), usize> =
        std::collections::HashMap::new();
    let mut out: Vec<Album> = Vec::with_capacity(albums.len());
    for a in albums {
        if !a.id.is_empty() && !seen_ids.insert(a.id.clone()) {
            continue;
        }
        let title = norm(&a.title);
        if !title.is_empty() {
            let key = (title, norm(&a.artist), a.track_count, a.is_single);
            if let Some(&idx) = seen_content.get(&key) {
                if a.release_date > out[idx].release_date {
                    out[idx] = a;
                }
                continue;
            }
            seen_content.insert(key, out.len());
        }
        out.push(a);
    }
    out
}

/// One page of `GET /v1/catalog/{storefront}/artists/{id}/albums`:
/// album items plus the top-level `next` page URL, if any.
pub fn parse_artist_albums_page(json: &serde_json::Value) -> (Vec<Album>, Option<String>) {
    let albums = json
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| arr.iter().map(parse_album_item).collect())
        .unwrap_or_default();
    let next = json
        .get("next")
        .and_then(|n| n.as_str())
        .map(str::to_string);
    (albums, next)
}

/// Parse playlist detail (`?include=tracks`): first `data` entry + its tracks.
pub fn parse_playlist_detail(json: &serde_json::Value) -> Option<PlaylistDetail> {
    let item = json.get("data")?.as_array()?.first()?;
    Some(PlaylistDetail {
        playlist: parse_playlist_item(item),
        tracks: parse_relationship_tracks(item),
        offline: false,
    })
}

/// Parse `GET /v1/me/library/playlists`.
pub fn parse_library_playlists(json: &serde_json::Value) -> Vec<Playlist> {
    json.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| arr.iter().map(parse_playlist_item).collect())
        .unwrap_or_default()
}

/// One timed lyric word (milliseconds from track start).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct LyricWord {
    pub ms: u64,
    #[serde(default)]
    pub end_ms: Option<u64>,
    pub text: String,
}

/// One timed lyric line (milliseconds from track start).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct LyricLine {
    pub ms: u64,
    #[serde(default)]
    pub end_ms: Option<u64>,
    pub text: String,
    #[serde(default)]
    pub words: Vec<LyricWord>,
    /// Background / parenthetical vocal (`ttm:role="x-bg"`).
    #[serde(default)]
    pub bg: bool,
    /// Singer agent id from TTML (`ttm:agent="v1"`).
    #[serde(default)]
    pub agent: Option<String>,
}

/// Lyrics payload: plain display text plus optional line timings
/// (line-level from LRCLIB; Apple TTML may include word-level spans).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Lyrics {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub lines: Vec<LyricLine>,
    #[serde(default)]
    pub synced: bool,
    /// Debug hint: `apple-syllable`, `apple-line`, `lrclib-graft`, `lrclib`, `plain`.
    #[serde(default)]
    pub source: String,
}

/// Total timed word/syllable spans across all lines.
pub fn lyrics_word_count(lyrics: &Lyrics) -> usize {
    lyrics.lines.iter().map(|l| l.words.len()).sum()
}

/// Lines that contain more than one timed span (karaoke-style).
pub fn lyrics_karaoke_lines(lyrics: &Lyrics) -> usize {
    lyrics.lines.iter().filter(|l| l.words.len() > 1).count()
}

/// Strict title+artist match for identity fallback (stale library ids):
/// both sides must agree — no blind first-hit fallback like
/// [`pick_best_track_match`].
pub fn track_matches(title: &str, artist: &str, candidate: &Track) -> bool {
    let title_l = title.trim().to_lowercase();
    let artist_l = artist.trim().to_lowercase();
    if title_l.is_empty() || artist_l.is_empty() {
        return false;
    }
    let tt = candidate.title.to_lowercase();
    let ta = candidate.artist.to_lowercase();
    let title_ok = tt == title_l || tt.contains(&title_l) || title_l.contains(&tt);
    let artist_ok = ta.contains(&artist_l)
        || artist_l.contains(&ta)
        || artist_l
            .split(" feat")
            .next()
            .is_some_and(|a| ta.contains(a.trim()));
    title_ok && artist_ok
}

/// Catalog id hiding inside a library-song resource: `playParams.catalogId`
/// first, then a `catalog` relationship. Pure, unit-tested.
pub fn parse_library_catalog_id(v: &serde_json::Value) -> Option<String> {
    let data = v.get("data")?;
    let item = if let Some(arr) = data.as_array() {
        arr.first()?
    } else if data.is_object() {
        data
    } else {
        return None;
    };
    if let Some(id) = item
        .pointer("/attributes/playParams/catalogId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_string());
    }
    item.pointer("/relationships/catalog/data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .and_then(|e| e.get("id"))
        .and_then(|id| id.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Fields a library-song resource can fill in when the catalog song is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySong {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
    pub artwork_url: Option<String>,
}

/// Library song from a `/v1/me/library/songs/{id}` resource.
/// Field names differ across library resource types, so both the catalog
/// (`name`/`artistName`) and library (`title`/`artist`) variants are read.
/// Title is required; the rest can be empty.
pub fn parse_library_song(v: &serde_json::Value) -> Option<LibrarySong> {
    let data = v.get("data")?;
    let item = if let Some(arr) = data.as_array() {
        arr.first()?
    } else if data.is_object() {
        data
    } else {
        return None;
    };
    let attrs = item.get("attributes")?;
    let str_field = |keys: &[&str]| {
        keys.iter()
            .filter_map(|k| attrs.get(k))
            .filter_map(|v| v.as_str())
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_string)
    };
    Some(LibrarySong {
        title: str_field(&["name", "title"])?,
        artist: str_field(&["artistName", "artist"]).unwrap_or_default(),
        album: str_field(&["albumName", "album"]).unwrap_or_default(),
        duration_ms: attrs
            .get("durationInMillis")
            .and_then(|d| d.as_u64())
            .unwrap_or(0),
        artwork_url: attrs
            .get("artwork")
            .and_then(artwork_from_api)
            .map(|art| art.url),
    })
}

/// `(title, artist)` from a library song. Both must be present — this is
/// the metadata-retry shape, which cannot search on a blank artist.
pub fn parse_library_song_attrs(v: &serde_json::Value) -> Option<(String, String)> {
    let song = parse_library_song(v)?;
    if song.artist.is_empty() {
        None
    } else {
        Some((song.title, song.artist))
    }
}

/// Pick the best catalog search hit for lyrics / id resolution.
pub fn pick_best_track_match<'a>(
    tracks: &'a [Track],
    title: &str,
    artist: &str,
) -> Option<&'a Track> {
    let title_l = title.trim().to_lowercase();
    let artist_l = artist.trim().to_lowercase();
    for t in tracks {
        let tt = t.title.to_lowercase();
        let ta = t.artist.to_lowercase();
        let title_ok =
            title_l.is_empty() || tt == title_l || tt.contains(&title_l) || title_l.contains(&tt);
        let artist_ok = artist_l.is_empty()
            || ta.contains(&artist_l)
            || artist_l.contains(&ta)
            || artist_l
                .split(" feat")
                .next()
                .is_some_and(|a| ta.contains(a.trim()));
        if title_ok && artist_ok {
            return Some(t);
        }
    }
    tracks.first()
}

/// Parse `[mm:ss.xx]` timestamp tags. A line may carry several leading tags
/// (same text at each time); metadata tags (`[ar:…]`, `[ti:…]`) end parsing
/// for that line. Returns lines sorted by time.
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    for line in lrc.lines() {
        let mut rest = line.trim_start();
        let mut times = Vec::new();
        let mut meta = false;
        loop {
            if !rest.starts_with('[') {
                break;
            }
            let Some(close) = rest.find(']') else { break };
            let tag = &rest[1..close];
            match parse_lrc_tag(tag) {
                Some(ms) => times.push(ms),
                None => {
                    // Non-timestamp tag: metadata line, ignore whole line.
                    meta = true;
                    break;
                }
            }
            rest = rest[close + 1..].trim_start();
        }
        if meta || times.is_empty() {
            continue;
        }
        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        for ms in times {
            out.push(LyricLine {
                ms,
                end_ms: None,
                text: text.to_string(),
                words: Vec::new(),
                bg: false,
                agent: None,
            });
        }
    }
    out.sort_by_key(|l| l.ms);
    out
}

fn parse_lrc_tag(tag: &str) -> Option<u64> {
    // mm:ss[.xx[x]]
    let (mm, rest) = tag.split_once(':')?;
    if mm.len() != 2 || !mm.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (ss, frac) = match rest.split_once('.') {
        Some((s, f)) => (s, f),
        None => (rest, ""),
    };
    if ss.len() != 2 || !ss.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac.is_empty() && (frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let minutes: u64 = mm.parse().ok()?;
    let seconds: u64 = ss.parse().ok()?;
    let millis: u64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        3 => frac.parse::<u64>().ok()?,
        _ => return None,
    };
    Some((minutes * 60 + seconds) * 1000 + millis)
}

/// Strip `[mm:ss.xx]` (and `[mm:ss]`) timestamp tags from LRC text.
/// Non-timestamp tags like `[ar:Someone]` are kept.
pub fn strip_lrc_timestamps(lrc: &str) -> String {
    let mut out = String::new();
    for line in lrc.lines() {
        let mut s = line.to_string();
        while let Some(open) = s.find('[') {
            let close = match s[open..].find(']') {
                Some(r) => open + r,
                None => break,
            };
            // `[` and `]` are ASCII, so byte indices are char boundaries.
            let tag = &s[open + 1..close];
            let b = tag.as_bytes();
            let is_ts = b.len() >= 4
                && b[0].is_ascii_digit()
                && b[1].is_ascii_digit()
                && b.get(2) == Some(&b':');
            if is_ts {
                s.replace_range(open..=close, "");
            } else {
                break;
            }
        }
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(trimmed);
        }
    }
    out
}

/// Build a [`Lyrics`] value from a TTML document string.
pub fn lyrics_from_ttml_str(ttml: &str) -> Option<Lyrics> {
    let s = ttml.trim();
    if s.is_empty() || !looks_like_ttml(s) {
        return None;
    }
    let lines = parse_ttml(s);
    let text = if lines.is_empty() {
        strip_xml_tags(s)
    } else {
        lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    if text.is_empty() {
        return None;
    }
    Some(Lyrics {
        text,
        synced: !lines.is_empty(),
        lines,
        source: String::new(),
    })
}

/// Best-effort lyrics extraction from a song-lyrics response.
/// Prefers TTML (timed `<p begin>` lines) so the UI can highlight.
/// `None` means "no lyrics here".
fn lyrics_from_ttml_value(v: &serde_json::Value) -> Option<Lyrics> {
    if let Some(s) = v.as_str() {
        return lyrics_from_ttml_str(s);
    }
    if let Some(map) = v.as_object() {
        let mut best: Option<Lyrics> = None;
        for val in map.values() {
            if let Some(lyrics) = lyrics_from_ttml_value(val) {
                let score = lyrics_word_count(&lyrics);
                let best_score = best.as_ref().map(lyrics_word_count).unwrap_or(0);
                if score >= best_score {
                    best = Some(lyrics);
                }
            }
        }
        return best;
    }
    None
}

fn scan_attrs_for_ttml(attrs: &serde_json::Value) -> Option<Lyrics> {
    let mut best: Option<Lyrics> = None;
    if let Some(obj) = attrs.as_object() {
        for (key, val) in obj {
            if !key.to_ascii_lowercase().contains("ttml") {
                continue;
            }
            if let Some(lyrics) = lyrics_from_ttml_value(val) {
                let score = lyrics_word_count(&lyrics);
                let best_score = best.as_ref().map(lyrics_word_count).unwrap_or(0);
                if score >= best_score {
                    best = Some(lyrics);
                }
            }
        }
    }
    best
}

pub fn parse_lyrics(json: &serde_json::Value) -> Option<Lyrics> {
    let item = json.get("data")?.as_array()?.first()?;
    let attrs = item.get("attributes")?;
    if let Some(lyrics) = scan_attrs_for_ttml(attrs) {
        return Some(lyrics);
    }
    for key in ["text", "lyrics", "content"] {
        if let Some(s) = attrs.get(key).and_then(|v| v.as_str()) {
            let s = s.trim();
            if s.is_empty() {
                continue;
            }
            if let Some(lyrics) = lyrics_from_ttml_str(s) {
                return Some(lyrics);
            }
            return Some(Lyrics {
                text: s.to_string(),
                lines: Vec::new(),
                synced: false,
                source: String::new(),
            });
        }
    }
    None
}

fn looks_like_ttml(s: &str) -> bool {
    let t = s.trim_start();
    t.starts_with('<')
        && (find_bytes_ci(t, b"<p").is_some()
            || find_bytes_ci(t, b"<tt").is_some()
            || t.to_ascii_lowercase().contains("ttml"))
}

fn find_bytes_ci(hay: &str, pat: &[u8]) -> Option<usize> {
    if pat.is_empty() {
        return None;
    }
    let hay_b = hay.as_bytes();
    hay_b.windows(pat.len()).position(|w| {
        w.iter()
            .zip(pat.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    })
}

/// Next opening `<span` (not `</span>`) from the start of `hay`.
fn find_next_open_span(hay: &str) -> Option<usize> {
    let bytes = hay.as_bytes();
    let mut pos = 0usize;
    while pos < hay.len() {
        let rel = find_bytes_ci(&hay[pos..], b"<span")?;
        let abs = pos + rel;
        if abs > 0 && bytes[abs - 1] == b'/' {
            pos = abs + 5;
            continue;
        }
        return Some(rel);
    }
    None
}

/// Line- and word-level timings from Apple TTML (`<p begin="…">` with optional `<span>` words).
pub fn parse_ttml(ttml: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < ttml.len() {
        let Some(rel) = find_bytes_ci(&ttml[i..], b"<p") else {
            break;
        };
        let start = i + rel;
        let after_p = start + 2;
        let Some(gt) = ttml[after_p..].find('>') else {
            break;
        };
        let tag = &ttml[after_p..after_p + gt];
        let content_at = after_p + gt + 1;
        if tag.ends_with('/') {
            i = content_at;
            continue;
        }
        let Some(end_rel) = find_bytes_ci(&ttml[content_at..], b"</p>") else {
            break;
        };
        let inner = &ttml[content_at..content_at + end_rel];
        i = content_at + end_rel + 4;
        if let Some(ms) = ttml_attr(tag, "begin").and_then(|b| parse_ttml_time(&b)) {
            let end_ms = ttml_attr(tag, "end").and_then(|b| parse_ttml_time(&b));
            let bg = ttml_attr_ci(tag, "role").as_deref() == Some("x-bg");
            let agent = ttml_attr_ci(tag, "agent");
            let words = parse_ttml_words(inner, ms, end_ms);
            let text = if words.is_empty() {
                strip_xml_tags(inner)
            } else {
                join_word_texts(&words)
            };
            if text.is_empty() {
                continue;
            }
            out.push(LyricLine {
                ms,
                end_ms,
                text,
                words,
                bg,
                agent,
            });
        }
    }
    out.sort_by_key(|l| l.ms);
    out
}

/// Join timed span texts in order.
///
/// Apple puts the space between words in the spans themselves (a trailing
/// space on the last syllable, or a space text node). Syllables of one
/// word are adjacent spans with no space (`o` + `ther`), so none is inserted.
fn join_word_texts(words: &[LyricWord]) -> String {
    let mut out = String::new();
    for w in words {
        out.push_str(&w.text);
    }
    out
}

/// Word spans inside a TTML `<p>` (plain text chunks + nested `<span begin/end>`).
fn parse_ttml_words(inner: &str, p_begin: u64, p_end: Option<u64>) -> Vec<LyricWord> {
    // No inner spans: leave `words` empty. The line text is the paragraph,
    // and the painter treats that as a solid active line instead of a
    // one-word karaoke sweep that never fills.
    collect_ttml_words(inner, p_begin, p_end)
}

fn collect_ttml_words(s: &str, default_ms: u64, default_end: Option<u64>) -> Vec<LyricWord> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut pending = String::new();
    let mut cursor = default_ms;

    while i < s.len() {
        let Some(rel) = find_next_open_span(&s[i..]) else {
            pending.push_str(&strip_xml_tags_preserve(&s[i..]));
            break;
        };
        let abs = i + rel;
        pending.push_str(&strip_xml_tags_preserve(&s[i..abs]));
        let after_span = abs + 5;
        let Some(gt) = s[after_span..].find('>') else {
            break;
        };
        let tag = &s[after_span..after_span + gt];
        let content_start = after_span + gt + 1;
        if tag.ends_with('/') {
            i = content_start;
            continue;
        }
        let Some(close_rel) = find_matching_close_span(&s[content_start..]) else {
            break;
        };
        let span_body = &s[content_start..content_start + close_rel];
        i = content_start + close_rel + 7;

        let nested = find_next_open_span(span_body).is_some();
        let span_begin = ttml_attr(tag, "begin").and_then(|b| parse_ttml_time(&b));
        let span_end = ttml_attr(tag, "end").and_then(|b| parse_ttml_time(&b));

        if nested && span_begin.is_none() {
            let mut inner_words = collect_ttml_words(span_body, cursor, default_end);
            if !pending.is_empty() {
                if let Some(first) = inner_words.first_mut() {
                    first.text = format!("{}{}", pending, first.text);
                }
                pending.clear();
            }
            out.extend(inner_words);
            if let Some(last) = out.last() {
                cursor = last.end_ms.unwrap_or(last.ms);
            }
            continue;
        }

        if !pending.is_empty() {
            let pre_begin = span_begin.or(Some(default_ms));
            out.push(LyricWord {
                ms: default_ms,
                end_ms: pre_begin,
                text: pending.clone(),
            });
            pending.clear();
        }

        let text = if nested {
            join_word_texts(&collect_ttml_words(
                span_body,
                span_begin.unwrap_or(cursor),
                span_end.or(default_end),
            ))
        } else {
            strip_xml_tags_preserve(span_body)
        };
        if text.is_empty() {
            continue;
        }
        let ms = span_begin.unwrap_or(cursor);
        let end = span_end;
        cursor = end.unwrap_or(ms);
        out.push(LyricWord {
            ms,
            end_ms: end,
            text,
        });
    }

    // Trailing text after a real span stays a word. A paragraph with no
    // spans at all must not become one synthetic word — that disables the
    // solid active-line style and never fills.
    if !pending.is_empty() && !out.is_empty() {
        out.push(LyricWord {
            ms: cursor,
            end_ms: default_end,
            text: pending,
        });
    }
    out
}

/// Index of the `</span>` that closes the span whose content begins at `s`.
fn find_matching_close_span(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = 0;
    while i < s.len() {
        let close_rel = find_bytes_ci(&s[i..], b"</span>");
        let open_rel = find_next_open_span(&s[i..]);
        let handle_close = match (close_rel, open_rel) {
            (Some(c), Some(o)) => c <= o,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return None,
        };
        if handle_close {
            let rel = close_rel.expect("close_rel");
            depth -= 1;
            if depth == 0 {
                return Some(i + rel);
            }
            i += rel + 7;
        } else {
            let rel = open_rel.expect("open_rel");
            depth += 1;
            i += rel + 5;
        }
    }
    None
}

fn ttml_attr_ci(tag: &str, name: &str) -> Option<String> {
    let needle = name.to_ascii_lowercase();
    let lower = tag.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(i) = lower[search_from..].find(&needle) {
        let abs = search_from + i;
        let after = tag.get(abs + needle.len()..)?;
        let rest = after.trim_start();
        if !rest.starts_with('=') {
            search_from = abs + 1;
            continue;
        }
        let rest = rest[1..].trim_start();
        let q = rest.chars().next()?;
        if q != '"' && q != '\'' {
            search_from = abs + 1;
            continue;
        }
        let rest = &rest[q.len_utf8()..];
        let end = rest.find(q)?;
        return Some(rest[..end].to_string());
    }
    None
}

fn ttml_attr(tag: &str, name: &str) -> Option<String> {
    let key = format!("{name}=");
    let i = tag.find(&key)?;
    let rest = tag.get(i + key.len()..)?;
    let q = rest.chars().next()?;
    if q != '"' && q != '\'' {
        return None;
    }
    let rest = &rest[q.len_utf8()..];
    let end = rest.find(q)?;
    Some(rest[..end].to_string())
}

/// TTML `begin`: `12.5`, `12.5s`, `00:12.34`, `0:00:12.340`.
fn parse_ttml_time(raw: &str) -> Option<u64> {
    let s = raw.trim().trim_end_matches('s').trim();
    if s.is_empty() {
        return None;
    }
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        let (hours, minutes, sec) = match parts.as_slice() {
            [m, sec] => (0u64, m.parse::<u64>().ok()?, *sec),
            [h, m, sec] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *sec),
            _ => return None,
        };
        let seconds: f64 = sec.parse().ok()?;
        Some(((hours * 3600 + minutes * 60) as f64 * 1000.0 + seconds * 1000.0).round() as u64)
    } else {
        let seconds: f64 = s.parse().ok()?;
        Some((seconds * 1000.0).round() as u64)
    }
}

fn strip_xml_tags(s: &str) -> String {
    decode_basic_entities(collapse_ws(&strip_xml_raw(s)))
}

/// Strip tags but keep interior spacing (for TTML word chunks).
fn strip_xml_tags_preserve(s: &str) -> String {
    decode_basic_entities(strip_xml_raw(s))
}

fn strip_xml_raw(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !space && !out.is_empty() {
                out.push(' ');
                space = true;
            }
        } else {
            space = false;
            out.push(c);
        }
    }
    out.trim().to_string()
}

fn decode_basic_entities(s: String) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_search_terms() {
        assert_eq!(normalize_search_term(".diedlonely"), "diedlonely");
        assert_eq!(normalize_search_term("  spaced   out  "), "spaced out");
        assert_eq!(normalize_search_term("\"quoted\""), "quoted");
        assert_eq!(normalize_search_term("blink-182"), "blink-182");
        assert_eq!(normalize_search_term(""), "");
    }

    #[test]
    fn ranks_exact_hits_above_fuzzy_strays() {
        let mut r = SearchResults::default();
        r.tracks.push(Track {
            id: "cold".into(),
            title: "Adventure of a Lifetime".into(),
            artist: "Coldplay".into(),
            ..Default::default()
        });
        r.tracks.push(Track {
            id: "exact".into(),
            title: "Bipolar".into(),
            artist: ".diedlonely".into(),
            ..Default::default()
        });
        r.artists.push(Artist {
            id: "a1".into(),
            name: "Some Tribute Band".into(),
            ..Default::default()
        });
        r.artists.push(Artist {
            id: "a9".into(),
            name: ".diedlonely".into(),
            ..Default::default()
        });
        rank_search_results(&mut r, ".diedlonely");
        assert_eq!(r.tracks[0].id, "exact");
        assert_eq!(r.tracks[1].id, "cold");
        assert_eq!(r.artists[0].id, "a9");
    }

    #[test]
    fn merges_searches_without_dupes() {
        let mut a = SearchResults::default();
        a.tracks.push(Track {
            id: "1".into(),
            ..Default::default()
        });
        let mut b = SearchResults::default();
        b.tracks.push(Track {
            id: "1".into(),
            ..Default::default()
        });
        b.tracks.push(Track {
            id: "2".into(),
            ..Default::default()
        });
        let m = merge_search_results(a, b);
        let ids: Vec<&str> = m.tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["1", "2"]);
    }

    #[test]
    fn ranking_applies_to_names_not_lyric_phrases() {
        assert!(should_rank_results(".diedlonely"));
        assert!(should_rank_results("Silent Bob"));
        assert!(!should_rank_results("e non so piu chi sei te"));
    }

    #[test]
    fn parses_search_response() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"results":{"songs":{"data":[{"id":"1","attributes":{"name":"T","artistName":"A","albumName":"Al","durationInMillis":200000}}]},"albums":{"data":[]},"playlists":{"data":[]}}}"#,
        )
        .unwrap();
        let r = parse_search_response(&v);
        assert_eq!(r.tracks.len(), 1);
        assert_eq!(r.tracks[0].title, "T");
        assert!(r.tracks[0].preview_url.is_none());
    }

    #[test]
    fn parses_track_genres() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"results":{"songs":{"data":[{"id":"1","attributes":{"name":"T","genreNames":["Ambient","Electronic"]}}]}}}"#,
        )
        .unwrap();
        let r = parse_search_response(&v);
        assert_eq!(
            r.tracks[0].genres,
            vec!["Ambient".to_string(), "Electronic".to_string()]
        );
        let v2: serde_json::Value = serde_json::from_str(
            r#"{"results":{"songs":{"data":[{"id":"2","attributes":{"name":"U"}}]}}}"#,
        )
        .unwrap();
        assert!(parse_search_response(&v2).tracks[0].genres.is_empty());
    }

    #[test]
    fn parses_preview_url() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"results":{"songs":{"data":[{"id":"9","attributes":{"name":"T","previews":[{"url":"https://example.invalid/p.m4a"}]}}]},"albums":{"data":[]},"playlists":{"data":[]}}}"#,
        )
        .unwrap();
        let r = parse_search_response(&v);
        assert_eq!(
            r.tracks[0].preview_url.as_deref(),
            Some("https://example.invalid/p.m4a")
        );
    }

    #[test]
    fn parses_charts_shape() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"results":{"songs":[{"chart":"most-played","data":[{"id":"1","attributes":{"name":"Hit"}}]}]}}"#,
        )
        .unwrap();
        let r = parse_charts_response(&v);
        assert_eq!(r.tracks.len(), 1);
        assert_eq!(r.tracks[0].title, "Hit");
    }

    #[test]
    fn parses_album_detail() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"a1","attributes":{"name":"Al","artistName":"Ar"},"relationships":{"tracks":{"data":[{"id":"t1","attributes":{"name":"Song"}}]}}}]}"#,
        )
        .unwrap();
        let d = parse_album_detail(&v).unwrap();
        assert_eq!(d.album.title, "Al");
        assert_eq!(d.tracks.len(), 1);
        assert_eq!(d.tracks[0].id, "t1");
        assert_eq!(d.tracks[0].album_id.as_deref(), Some("a1"));
    }

    #[test]
    fn album_tracks_share_the_album_still() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"a1","attributes":{"name":"Al","artwork":{"url":"https://x/{w}x{h}bb.jpg","width":1000,"height":1000}},"relationships":{"tracks":{"data":[{"id":"t1","attributes":{"name":"One","artwork":{"url":"https://x/track.jpg","width":100,"height":100}}},{"id":"t2","attributes":{"name":"Two"}}]}}}]}"#,
        )
        .unwrap();
        let d = parse_album_detail(&v).unwrap();
        assert_eq!(
            d.tracks[0].artwork.as_ref().map(|a| a.url.as_str()),
            Some("https://x/{w}x{h}bb.jpg")
        );
        assert_eq!(d.tracks[0].artwork, d.tracks[1].artwork);
        assert_eq!(d.tracks[1].album_id.as_deref(), Some("a1"));
    }

    #[test]
    fn parses_motion_artwork_prefers_primary_keys() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"attributes":{"editorialVideo":{
                "motionSquareVideo1x1":{"video":"https://example.invalid/sq.m3u8"},
                "motionDetailSquare":{"video":"https://example.invalid/sq-detail.m3u8"},
                "motionDetailTall":{"video":"https://example.invalid/tall.m3u8"}
            }}}"#,
        )
        .unwrap();
        let m = parse_motion_artwork(&v).expect("motion");
        assert_eq!(
            m.square_hls.as_deref(),
            Some("https://example.invalid/sq.m3u8")
        );
        assert_eq!(
            m.tall_hls.as_deref(),
            Some("https://example.invalid/tall.m3u8")
        );
        // Fallbacks when the primary keys are absent.
        let v2: serde_json::Value = serde_json::from_str(
            r#"{"attributes":{"editorialVideo":{
                "motionDetailSquare":{"video":"https://example.invalid/sq2.m3u8"}
            }}}"#,
        )
        .unwrap();
        let m2 = parse_motion_artwork(&v2).expect("motion fallback");
        assert_eq!(
            m2.square_hls.as_deref(),
            Some("https://example.invalid/sq2.m3u8")
        );
        assert!(m2.tall_hls.is_none());
        // Small square is the detail-only rendition, no fallback upward.
        assert_eq!(
            m.square_small_hls.as_deref(),
            Some("https://example.invalid/sq-detail.m3u8")
        );
        assert_eq!(
            m2.square_small_hls.as_deref(),
            Some("https://example.invalid/sq2.m3u8")
        );
        // No editorialVideo (or empty) → None, static art wins.
        assert!(parse_motion_artwork(&serde_json::json!({"attributes": {}})).is_none());
        assert!(parse_motion_artwork(&serde_json::json!({})).is_none());
        assert!(parse_motion_artwork(
            &serde_json::json!({"attributes": {"editorialVideo": {"motionSquareVideo1x1": {}}}}
            )
        )
        .is_none());
    }

    #[test]
    fn parses_artists_and_detail() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"results":{"artists":{"data":[{"id":"a9","attributes":{"name":"Singer","genreNames":["Pop"]}}]}}}"#,
        )
        .unwrap();
        let r = parse_search_response(&v);
        assert_eq!(r.artists.len(), 1);
        assert_eq!(r.artists[0].genres, vec!["Pop".to_string()]);
        let d: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"a9","attributes":{"name":"Singer"},"relationships":{"albums":{"data":[{"id":"al1","attributes":{"name":"Hits"}}]}}}]}"#,
        )
        .unwrap();
        let det = parse_artist_detail(&d).unwrap();
        assert_eq!(det.albums.len(), 1);
        assert_eq!(det.albums[0].title, "Hits");
    }

    #[test]
    fn artist_detail_dedupes_repeat_albums() {
        let d: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"a9","attributes":{"name":"Singer"},"relationships":{"albums":{"data":[
                {"id":"al1","attributes":{"name":"Hits"}},
                {"id":"al1","attributes":{"name":"Hits"}},
                {"id":"al2","attributes":{"name":"More"}}
            ]}}}]}"#,
        )
        .unwrap();
        let det = parse_artist_detail(&d).unwrap();
        let ids: Vec<&str> = det.albums.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["al1", "al2"]);
    }

    #[test]
    fn artist_detail_reads_views_and_editorial() {
        let d: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"a9","attributes":{"name":"Singer","editorialNotes":{"short":"  Plain note  ","standard":"<p>Ignored</p>"}},"relationships":{"albums":{"data":[{"id":"al1","attributes":{"name":"Hits"}}]}},"views":{"top-songs":{"data":[{"id":"t1","attributes":{"name":"Song","artistName":"Singer","albumName":"Hits"}}]},"similar-artists":{"data":[{"id":"a2","attributes":{"name":"Other","genreNames":["Pop"]}}]}}}]}"#,
        )
        .unwrap();
        let det = parse_artist_detail(&d).unwrap();
        assert_eq!(det.editorial.as_deref(), Some("Plain note"));
        assert_eq!(det.top_songs.len(), 1);
        assert_eq!(det.top_songs[0].title, "Song");
        assert_eq!(det.top_songs[0].album, "Hits");
        assert_eq!(det.similar.len(), 1);
        assert_eq!(det.similar[0].name, "Other");
        assert_eq!(det.albums.len(), 1);

        let html: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"a9","attributes":{"name":"Singer","editorialNotes":{"standard":"<p>Born in Oslo.</p><p>Plays &amp; sings.</p>"}},"views":{"top-songs":{"data":[{"id":"","attributes":{}}]}}}]}"#,
        )
        .unwrap();
        let det = parse_artist_detail(&html).unwrap();
        assert_eq!(
            det.editorial.as_deref(),
            Some("Born in Oslo. Plays & sings.")
        );
        assert!(det.top_songs.is_empty());
        assert!(det.similar.is_empty());
        assert!(det.artist.banner.is_none());
    }

    #[test]
    fn artist_banner_prefers_subscription_hero() {
        let d: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"a9","attributes":{"name":"Singer","artwork":{"url":"https://x/sq.jpg","width":1000,"height":1000},"editorialArtwork":{"brandLogo":{"url":"https://x/logo.jpg","width":200,"height":80},"subscriptionHero":{"url":"https://x/hero.jpg","width":4320,"height":1800}}}}]}"#,
        )
        .unwrap();
        let det = parse_artist_detail(&d).unwrap();
        assert_eq!(
            det.artist.banner.as_ref().map(|a| a.url.as_str()),
            Some("https://x/hero.jpg")
        );
        assert_eq!(
            det.artist.artwork.as_ref().map(|a| a.url.as_str()),
            Some("https://x/sq.jpg")
        );
    }

    #[test]
    fn dedupes_same_release_under_different_ids() {
        // Beatles-style: identical title/artist/count, distinct ids.
        let mk = |id: &str, title: &str, tc: u32, date: &str| Album {
            id: id.into(),
            title: title.into(),
            artist: "The Beatles".into(),
            track_count: Some(tc),
            release_date: Some(date.into()),
            ..Default::default()
        };
        let out = dedupe_albums(vec![
            mk("old", "Anthology 1", 60, "1995-11-20"),
            mk("new", "Anthology 1", 60, "1995-11-20"),
            mk("dlx", "Anthology 1 (Deluxe)", 70, "2020-01-01"),
            mk("ep", "Anthology 1", 5, "1995-11-20"),
        ]);
        // Repeat collapses (first kept on date tie); deluxe + EP differ, survive.
        let ids: Vec<&str> = out.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["old", "dlx", "ep"]);
        // Newer dated repeat replaces the older entry.
        let out2 = dedupe_albums(vec![
            mk("old", "Hits", 10, "2000-01-01"),
            mk("new", "Hits", 10, "2020-01-01"),
        ]);
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].id, "new");
    }

    #[test]
    fn parses_library_playlists() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"p.1","type":"library-playlists","attributes":{"name":"Mine","canEdit":true}}]}"#,
        )
        .unwrap();
        let pls = parse_library_playlists(&v);
        assert_eq!(pls.len(), 1);
        assert_eq!(pls[0].name, "Mine");
        assert_eq!(pls[0].can_edit, Some(true));
        assert!(pls[0].share_url.is_none());
    }

    #[test]
    fn catalog_playlist_share_url() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"pl.u-abc","href":"/v1/catalog/us/playlists/pl.u-abc","attributes":{"name":"Top"}}]}"#,
        )
        .unwrap();
        let pls = parse_library_playlists(&v);
        assert_eq!(
            pls[0].share_url.as_deref(),
            Some("https://music.apple.com/us/playlist/pl.u-abc")
        );
        assert_eq!(pls[0].can_edit, None);
        assert_eq!(pls[0].global_id, None);
        assert!(catalog_share_url(None).is_none());
        assert!(catalog_share_url(Some("/v1/me/library/playlists/p.1")).is_none());
        assert!(catalog_share_url(Some("/v1/catalog/us/albums/x")).is_none());
    }

    #[test]
    fn library_playlist_global_id_share() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"p.1","href":"/v1/me/library/playlists/p.1","attributes":{"name":"Mine","canEdit":true,"isPublic":true,"playParams":{"id":"p.1","kind":"playlist","isLibrary":true,"globalId":"pl.cb4d1c09a2df4230a78d0395fe1f8fde"}}}]}"#,
        )
        .unwrap();
        let pls = parse_library_playlists(&v);
        assert_eq!(pls[0].is_public, Some(true));
        assert_eq!(
            pls[0].public_share_url("us").as_deref(),
            Some("https://music.apple.com/us/playlist/pl.cb4d1c09a2df4230a78d0395fe1f8fde")
        );
        // Private (no globalId) has no link yet — the share flow publishes first.
        let mut priv_pl = pls[0].clone();
        priv_pl.global_id = None;
        priv_pl.is_public = Some(false);
        assert!(priv_pl.public_share_url("us").is_none());
        assert!(priv_pl.public_share_url("").is_none());
        // Stale globalId after unpublish (isPublic false) is also unshareable:
        // the link would 404, so gate on the flag, not just the id.
        let mut stale = pls[0].clone();
        stale.is_public = Some(false);
        assert!(stale.global_id.is_some());
        assert!(stale.public_share_url("us").is_none());
    }

    #[test]
    fn strips_lrc_timestamps() {
        let lrc = "[00:12.34] hello\n[01:02] world\n[ar:Someone] kept\nplain";
        assert_eq!(
            strip_lrc_timestamps(lrc),
            "hello\nworld\n[ar:Someone] kept\nplain"
        );
    }

    #[test]
    fn parses_lrc_timestamps() {
        let lrc = "[00:12.34] hello\n[01:02] world\n[ar:x] skip\n[00:05.00][00:06.00] twice";
        let lines = parse_lrc(lrc);
        assert_eq!(
            lines,
            vec![
                LyricLine {
                    ms: 5000,
                    end_ms: None,
                    text: "twice".into(),
                    words: vec![],
                    bg: false,
                    agent: None
                },
                LyricLine {
                    ms: 6000,
                    end_ms: None,
                    text: "twice".into(),
                    words: vec![],
                    bg: false,
                    agent: None
                },
                LyricLine {
                    ms: 12340,
                    end_ms: None,
                    text: "hello".into(),
                    words: vec![],
                    bg: false,
                    agent: None
                },
                LyricLine {
                    ms: 62000,
                    end_ms: None,
                    text: "world".into(),
                    words: vec![],
                    bg: false,
                    agent: None
                },
            ]
        );
    }

    #[test]
    fn parses_lyrics_text() {
        let v = serde_json::json!({"data":[{"attributes":{"text":"line1\nline2"}}]});
        let lyrics = parse_lyrics(&v).expect("text lyrics");
        assert_eq!(lyrics.text, "line1\nline2");
        assert!(lyrics.lines.is_empty());
        let empty = serde_json::json!({"data":[]});
        assert!(parse_lyrics(&empty).is_none());
    }

    #[test]
    fn parses_apple_ttml_timings() {
        let ttml = r#"<?xml version="1.0"?><tt xmlns="http://www.w3.org/ns/ttml"><body>
            <p begin="0.064" end="4.314">I been <span begin="1.200" end="3.800">waiting</span></p>
            <p begin="00:04.314">(yeah, yeah)</p>
            <p begin="0:00:08.5">last</p>
        </body></tt>"#;
        let lines = parse_ttml(ttml);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].ms, 64);
        assert_eq!(lines[0].end_ms, Some(4314));
        assert_eq!(lines[0].text, "I been waiting");
        assert_eq!(lines[0].words.len(), 2);
        assert_eq!(lines[0].words[0].ms, 64);
        assert_eq!(lines[0].words[0].end_ms, Some(1200));
        assert_eq!(lines[0].words[0].text, "I been ");
        assert_eq!(lines[0].words[1].ms, 1200);
        assert_eq!(lines[0].words[1].end_ms, Some(3800));
        assert_eq!(lines[0].words[1].text, "waiting");
        assert_eq!(lines[1].ms, 4314);
        assert_eq!(lines[1].text, "(yeah, yeah)");
        assert!(lines[1].words.is_empty());
        assert_eq!(lines[2].ms, 8500);
        let v = serde_json::json!({"data":[{"attributes":{"ttml": ttml}}]});
        let lyrics = parse_lyrics(&v).expect("ttml lyrics");
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines.len(), 3);
        assert_eq!(lyrics.lines[0].ms, 64);
        assert!(!lyrics.lines[0].words.is_empty());
    }

    #[test]
    fn nested_xbg_spans_keep_inner_timings() {
        let inner = r#"<span ttm:role="x-bg"><span begin="10.0" end="10.5">(I </span><span begin="10.5" end="11.0">might)</span></span>"#;
        let words = parse_ttml_words(inner, 0, Some(12000));
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].ms, 10000);
        assert_eq!(words[0].text, "(I ");
        assert_eq!(words[1].ms, 10500);
        assert_eq!(words[1].text, "might)");
        assert!(
            words[0].ms >= 10000,
            "bg word must not inherit parent begin"
        );
    }

    #[test]
    fn parses_ttml_agent_on_line() {
        let ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body>
            <p begin="1.0" ttm:agent="v1">left line</p>
            <p begin="2.0" ttm:agent="v2">right line</p>
        </body></tt>"#;
        let lines = parse_ttml(ttml);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].agent.as_deref(), Some("v1"));
        assert_eq!(lines[1].agent.as_deref(), Some("v2"));
    }

    #[test]
    fn keeps_syllables_of_one_word_together() {
        let inner = r#"<span begin="0.0" end="0.2">Need </span><span begin="0.2" end="0.4">each </span><span begin="0.4" end="0.55">o</span><span begin="0.55" end="0.8">ther</span>"#;
        let words = parse_ttml_words(inner, 0, Some(800));
        assert_eq!(words.len(), 4);
        assert_eq!(join_word_texts(&words), "Need each other");
    }

    #[test]
    fn parses_ttml_localizations_map() {
        let ttml =
            r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><p begin="1.0">hi</p></body></tt>"#;
        let v = serde_json::json!({
            "data": [{"attributes": {"ttmlLocalizations": {"en-US": ttml}}}]
        });
        let lyrics = parse_lyrics(&v).expect("localized ttml");
        assert!(lyrics.synced);
        assert_eq!(lyrics.lines.len(), 1);
        assert_eq!(lyrics.lines[0].ms, 1000);
    }

    #[test]
    fn pick_best_track_match_prefers_title_and_artist() {
        let tracks = vec![
            Track {
                id: "1".into(),
                title: "Other".into(),
                artist: "X".into(),
                ..Default::default()
            },
            Track {
                id: "2".into(),
                title: "Secondhand".into(),
                artist: "Justine Skye".into(),
                ..Default::default()
            },
        ];
        let hit = pick_best_track_match(&tracks, "Secondhand", "Justine Skye feat. Rema");
        assert_eq!(hit.map(|t| t.id.as_str()), Some("2"));
    }

    #[test]
    fn empty_without_results() {
        let v = serde_json::json!({});
        assert!(parse_search_response(&v).tracks.is_empty());
    }

    #[test]
    fn tombstone_track_parses_unavailable() {
        // Removed/region-blocked playlist entries carry no attributes.
        let t = parse_track_item(&serde_json::json!({"id": "dead1", "type": "songs"}));
        assert_eq!(t.id, "dead1");
        assert!(t.unavailable);
        // Normal entries are playable.
        let t = parse_track_item(
            &serde_json::json!({"id": "1", "attributes": {"name": "T", "artistName": "A"}}),
        );
        assert!(!t.unavailable);
        assert_eq!(t.title, "T");
    }

    #[test]
    fn track_matches_requires_both_sides() {
        let t = Track {
            id: "2".into(),
            title: "Secondhand".into(),
            artist: "Justine Skye".into(),
            ..Default::default()
        };
        assert!(track_matches("Secondhand", "Justine Skye", &t));
        assert!(track_matches("secondhand", "justine skye feat. rema", &t));
        assert!(!track_matches("Secondhand", "Someone Else", &t));
        assert!(!track_matches("Other Song", "Justine Skye", &t));
        assert!(!track_matches("", "Justine Skye", &t));
        assert!(!track_matches("Secondhand", "", &t));
    }

    #[test]
    fn library_song_attrs_reads_both_variants() {
        let v = serde_json::json!({"data": [{"attributes": {
            "name": "N",
            "artistName": "A",
            "albumName": "Album",
            "durationInMillis": 180000,
            "artwork": {"url": "https://example/{w}x{h}.jpg"}
        }}]});
        assert_eq!(
            parse_library_song_attrs(&v),
            Some(("N".to_string(), "A".to_string()))
        );
        assert_eq!(
            parse_library_song(&v),
            Some(LibrarySong {
                title: "N".into(),
                artist: "A".into(),
                album: "Album".into(),
                duration_ms: 180000,
                artwork_url: Some("https://example/{w}x{h}.jpg".into()),
            })
        );
        let v = serde_json::json!({"data": [{"attributes": {"title": "T", "artist": "B"}}]});
        assert_eq!(
            parse_library_song_attrs(&v),
            Some(("T".to_string(), "B".to_string()))
        );
        assert_eq!(parse_library_song_attrs(&serde_json::json!({})), None);
        let v = serde_json::json!({"data": [{"attributes": {"name": "  ", "artistName": "A"}}]});
        assert_eq!(parse_library_song_attrs(&v), None);
        assert!(parse_library_song(&v).is_none());
    }

    #[test]
    fn library_catalog_id_prefers_play_params() {
        let v = serde_json::json!({"data": [{
            "id": "i.abc",
            "attributes": {"playParams": {"id": "i.abc", "kind": "song", "catalogId": "1811922756"}},
            "relationships": {"catalog": {"data": [{"id": "999", "type": "songs"}]}},
        }]});
        assert_eq!(parse_library_catalog_id(&v).as_deref(), Some("1811922756"));
        // Relationship fallback when playParams lacks catalogId.
        let v = serde_json::json!({"data": [{
            "attributes": {"playParams": {"id": "i.abc", "kind": "song"}},
            "relationships": {"catalog": {"data": [{"id": "424242", "type": "songs"}]}},
        }]});
        assert_eq!(parse_library_catalog_id(&v).as_deref(), Some("424242"));
        // Single-object (non-array) data shape also parses.
        let v = serde_json::json!({"data": {
            "attributes": {"playParams": {"catalogId": "777"}},
        }});
        assert_eq!(parse_library_catalog_id(&v).as_deref(), Some("777"));
        assert_eq!(parse_library_catalog_id(&serde_json::json!({})), None);
        assert_eq!(
            parse_library_catalog_id(&serde_json::json!({"data": [{"attributes": {}}]})),
            None
        );
    }

    #[test]
    fn parses_album_single_flag_and_release_date() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"id":"s1","attributes":{"name":"Fresh Drop","artistName":"Singer","isSingle":true,"releaseDate":"2026-09-04","trackCount":1}}"#,
        )
        .unwrap();
        let a = parse_album_item(&v);
        assert!(a.is_single);
        assert_eq!(a.release_date.as_deref(), Some("2026-09-04"));
        assert_eq!(
            release_kind(a.is_single, a.track_count, &a.title),
            ReleaseKind::Single
        );
    }

    #[test]
    fn release_kind_classifies_eps_and_albums() {
        use ReleaseKind::{Album as L, Ep, Single as S};
        assert_eq!(release_kind(false, Some(1), "Lone"), S);
        assert_eq!(release_kind(false, Some(4), "Short One"), Ep);
        assert_eq!(release_kind(false, None, "Something - EP"), Ep);
        assert_eq!(release_kind(false, Some(12), "Long Play"), L);
        assert_eq!(release_kind(false, None, "Mystery"), L);
        assert_eq!(release_kind(true, Some(3), "Multi-track single"), S);
    }

    #[test]
    fn sorts_albums_newest_first() {
        let mut albums = vec![
            Album {
                id: "old".into(),
                release_date: Some("2020-01-01".into()),
                ..Default::default()
            },
            Album {
                id: "undated".into(),
                ..Default::default()
            },
            Album {
                id: "new".into(),
                release_date: Some("2026-09-04".into()),
                ..Default::default()
            },
        ];
        sort_albums_newest_first(&mut albums);
        let ids: Vec<&str> = albums.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["new", "old", "undated"]);
    }

    #[test]
    fn parses_artist_albums_page_with_next() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"data":[{"id":"al1","attributes":{"name":"Hits","isSingle":false}}],"next":"/v1/catalog/us/artists/a9/albums?offset=100"}"#,
        )
        .unwrap();
        let (albums, next) = parse_artist_albums_page(&v);
        assert_eq!(albums.len(), 1);
        assert!(!albums[0].is_single);
        assert_eq!(
            next.as_deref(),
            Some("/v1/catalog/us/artists/a9/albums?offset=100")
        );
        let (empty, none) = parse_artist_albums_page(&serde_json::json!({}));
        assert!(empty.is_empty() && none.is_none());
    }

    fn song(id: &str, title: &str, artist: &str) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artist: artist.into(),
            ..Track::default()
        }
    }

    #[test]
    fn duplicate_removal_keeps_the_first_copy() {
        let tracks = vec![
            song("a", "Alpha", "Ada"),
            song("b", "Beta", "Bea"),
            song("a", "Alpha", "Ada"),
            song("c", "Alpha", "Ada"),
            song("a", "Alpha", "Ada"),
        ];
        let plan = duplicate_track_removals(&tracks);
        assert_eq!(plan.removed, 3);
        assert_eq!(plan.remove_all, vec!["c".to_string()]);
        assert_eq!(plan.remove_one, vec![("a".into(), 2)]);
    }

    #[test]
    fn duplicate_removal_matches_isrc_across_ids() {
        let mut first = song("i.1", "Song", "Artist");
        first.isrc = Some("USABC2400001".into());
        let mut second = song("i.2", "Song (Remaster)", "Someone Else");
        second.isrc = Some("usabc2400001".into());
        let plan = duplicate_track_removals(&[first, second, song("i.3", "Other", "Artist")]);
        assert_eq!(plan.removed, 1);
        assert_eq!(plan.remove_all, vec!["i.2".to_string()]);
        assert!(plan.remove_one.is_empty());
    }

    #[test]
    fn duplicate_removal_ignores_different_artists() {
        let tracks = vec![
            song("a", "Dreams", "Fleetwood Mac"),
            song("b", "Dreams", "Other"),
        ];
        assert!(duplicate_track_removals(&tracks).is_empty());
    }
}
