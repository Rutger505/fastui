//! Serialisable models: the core's, and fastui's own (snapshots) converted from core records.

use serde::{Deserialize, Serialize};

pub use fastify_core::playback::history::RecentContext as PlayedContext;
pub use fastify_core::playback::model::{ContextInfo, ContextRef};
pub use fastify_core::{ArtistRef, TrackInfo as Track};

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
            artist_refs: a.artist_refs,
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
    /// Stand-in row while the name is still being looked up; openable by id already.
    pub fn placeholder(id: &str) -> Self {
        Artist { id: id.to_string(), name: String::new(), image_url: None }
    }

    pub fn is_placeholder(&self) -> bool {
        self.name.is_empty()
    }

    pub fn info(&self) -> ContextInfo {
        ContextInfo {
            context: ContextRef::Artist(self.id.clone()),
            title: if self.is_placeholder() { format!("… {}", self.id) } else { self.name.clone() },
            subtitle: if self.is_placeholder() { "Artist · loading".into() } else { "Artist".into() },
            image_url: self.image_url.clone(),
        }
    }
}
