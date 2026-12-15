//! fastui's own serialisable models (snapshots, history), converted from the core's records.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    /// Base62 id.
    pub id: String,
    pub title: String,
    /// Display string, "A, B".
    pub artists: String,
    pub album: String,
    #[serde(default)]
    pub album_id: Option<String>,
    /// `https://i.scdn.co/image/<hex>`, 640 px when Spotify has it (see `covers`).
    #[serde(default)]
    pub image_url: Option<String>,
    pub duration_ms: u64,
    #[serde(default)]
    pub artist_refs: Vec<ArtistRef>,
}

impl Track {
    pub fn uri(&self) -> String {
        format!("spotify:track:{}", self.id)
    }

    /// Id only, metadata still coming (a big Spotify Connect load sends stubs first).
    pub fn is_stub(&self) -> bool {
        self.title.is_empty()
    }

    /// Title, "…" for a stub.
    pub fn display_title(&self) -> &str {
        if self.is_stub() { "…" } else { &self.title }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    /// Owner username (decides editability).
    pub owner: String,
    /// Display name; empty when unknown (show `owner`).
    #[serde(default)]
    pub owner_name: String,
    #[serde(default)]
    pub image_url: Option<String>,
    pub length: u32,
    #[serde(default)]
    pub collaborative: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artists: String,
    #[serde(default)]
    pub image_url: Option<String>,
    #[serde(default)]
    pub artist_refs: Vec<ArtistRef>,
    #[serde(default)]
    pub year: Option<i32>,
    /// "album", "single", "ep", "compilation"; empty when unknown.
    #[serde(default)]
    pub album_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub image_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumPage {
    pub album: Album,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistPage {
    pub artist: Artist,
    pub biography: Option<String>,
    pub monthly_listeners: Option<u64>,
    pub followed: Option<bool>,
    pub top_tracks: Vec<Track>,
    /// Albums, singles, compilations, newest first.
    pub albums: Vec<Album>,
    pub related: Vec<Artist>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchResults {
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub playlists: Vec<Playlist>,
    pub artists: Vec<Artist>,
}

/// Something playable as a whole: the queue's context and a "recently played" entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "lowercase")]
pub enum ContextRef {
    Playlist(String),
    Album(String),
    Artist(String),
    /// Liked Songs.
    Liked,
    /// Search results or a hand-picked list: no Spotify context uri, autoplay seeds on the last track.
    Search(String),
}

impl ContextRef {
    /// Spotify context uri (autoplay seed, album-gain decision). `username` for Liked Songs.
    pub fn uri(&self, username: Option<&str>) -> Option<String> {
        match self {
            Self::Playlist(id) => Some(format!("spotify:playlist:{id}")),
            Self::Album(id) => Some(format!("spotify:album:{id}")),
            Self::Artist(id) => Some(format!("spotify:artist:{id}")),
            Self::Liked => username.map(|u| format!("spotify:user:{u}:collection")),
            Self::Search(_) => None,
        }
    }

    /// Stable key, like Fastify's `Collection.cacheKey` (`playlist_<id>`, `liked_liked`).
    pub fn key(&self) -> String {
        match self {
            Self::Playlist(id) => format!("playlist_{id}"),
            Self::Album(id) => format!("album_{id}"),
            Self::Artist(id) => format!("artist_{id}"),
            Self::Liked => "liked_liked".into(),
            Self::Search(q) => format!("search_{q}"),
        }
    }

    /// Recorded in played contexts (Home's recently played)? Search results aren't.
    pub fn is_recordable(&self) -> bool {
        !matches!(self, Self::Search(_))
    }
}

/// Header of a recently played context, enough to render a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInfo {
    pub context: ContextRef,
    pub title: String,
    pub subtitle: String,
    #[serde(default)]
    pub image_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayedContext {
    pub info: ContextInfo,
    /// Unix ms.
    pub played_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricLine {
    pub start_ms: u64,
    pub end_ms: Option<u64>,
    pub words: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lyrics {
    /// Line `start_ms` meaningful.
    pub synced: bool,
    pub provider: String,
    pub lines: Vec<LyricLine>,
}

// --- conversions from the core ---

fn refs(r: Vec<fastify_core::ArtistRef>) -> Vec<ArtistRef> {
    r.into_iter().map(|a| ArtistRef { id: a.id, name: a.name }).collect()
}

impl From<fastify_core::TrackInfo> for Track {
    fn from(t: fastify_core::TrackInfo) -> Self {
        Self {
            id: t.id,
            title: t.title,
            artists: t.artists,
            album: t.album,
            album_id: t.album_id,
            image_url: t.image_url,
            duration_ms: t.duration_ms,
            artist_refs: refs(t.artist_refs),
        }
    }
}

impl From<fastify_core::PlaylistInfo> for Playlist {
    fn from(p: fastify_core::PlaylistInfo) -> Self {
        Self {
            id: p.id,
            name: p.name,
            owner: p.owner,
            owner_name: p.owner_name,
            image_url: p.image_url,
            length: p.length,
            collaborative: p.collaborative,
        }
    }
}

impl From<fastify_core::AlbumInfo> for Album {
    fn from(a: fastify_core::AlbumInfo) -> Self {
        Self {
            id: a.id,
            name: a.name,
            artists: a.artists,
            image_url: a.image_url,
            artist_refs: refs(a.artist_refs),
            year: a.year,
            album_type: a.album_type,
        }
    }
}

impl From<fastify_core::ArtistInfo> for Artist {
    fn from(a: fastify_core::ArtistInfo) -> Self {
        Self { id: a.id, name: a.name, image_url: a.image_url }
    }
}

impl From<fastify_core::Lyrics> for Lyrics {
    fn from(l: fastify_core::Lyrics) -> Self {
        Self {
            synced: l.synced,
            provider: l.provider,
            lines: l
                .lines
                .into_iter()
                .map(|x| LyricLine { start_ms: x.start_ms, end_ms: x.end_ms, words: x.words })
                .collect(),
        }
    }
}

impl Playlist {
    pub fn info(&self) -> ContextInfo {
        let by = if self.owner_name.is_empty() { &self.owner } else { &self.owner_name };
        ContextInfo {
            context: ContextRef::Playlist(self.id.clone()),
            title: self.name.clone(),
            subtitle: format!("Playlist · {by}"),
            image_url: self.image_url.clone(),
        }
    }
}

impl Album {
    pub fn info(&self) -> ContextInfo {
        ContextInfo {
            context: ContextRef::Album(self.id.clone()),
            title: self.name.clone(),
            subtitle: format!("Album · {}", self.artists),
            image_url: self.image_url.clone(),
        }
    }
}

impl Artist {
    pub fn info(&self) -> ContextInfo {
        ContextInfo {
            context: ContextRef::Artist(self.id.clone()),
            title: self.name.clone(),
            subtitle: "Artist".into(),
            image_url: self.image_url.clone(),
        }
    }
}

impl ContextInfo {
    pub fn liked() -> Self {
        Self { context: ContextRef::Liked, title: "Liked Songs".into(), subtitle: "Collection · Your favourite songs".into(), image_url: None }
    }
}
