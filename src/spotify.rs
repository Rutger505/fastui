//! Service layer over the core for the TUI: cache-first library reads (memory + JSON snapshots
//! in `~/.cache/fastui/library`, so startup renders instantly; refresh in the background),
//! search, likes, lyrics, autoplay, covers. Never the Web API (api.spotify.com always 429s).
//!
//! Pattern: `cached_x()` returns the last snapshot without I/O beyond one file read (None/empty
//! when never fetched); `x().await` fetches, stores the snapshot, returns it.

use std::any::Any;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use fastify_core::FastifyCore;
use librespot_oauth::OAuthClientBuilder;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::{debug, info, warn};

use crate::covers::{COVERS_LIMIT_BYTES, Covers};
use crate::history::{ContextHistory, PlayHistory, merge_played};
use crate::models::{
    Album, AlbumPage, Artist, ArtistPage, ContextInfo, ContextRef, Lyrics, PlayedContext, Playlist, SearchResults, Track,
};
use crate::paths::Paths;
use crate::queue::AutoplayRequest;
use crate::store;

/// Spotify desktop client id (login5/client-token work with it; see fastify's AGENTS.md).
pub const CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
/// The desktop client id accepts loopback redirects; same port as fastify-probe.
pub const REDIRECT: &str = "http://127.0.0.1:8898/login";

/// Snapshots: one JSON file per key, plus a typed in-memory copy.
struct Snapshots {
    dir: PathBuf,
    mem: Mutex<HashMap<String, Arc<dyn Any + Send + Sync>>>,
}

impl Snapshots {
    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    fn get<T: DeserializeOwned + Clone + Send + Sync + 'static>(&self, key: &str) -> Option<T> {
        if let Some(v) = self.mem.lock().unwrap_or_else(|p| p.into_inner()).get(key)
            && let Some(t) = v.downcast_ref::<T>()
        {
            return Some(t.clone());
        }
        let t: T = store::read_json(&self.path(key))?;
        self.mem.lock().unwrap_or_else(|p| p.into_inner()).insert(key.to_string(), Arc::new(t.clone()));
        Some(t)
    }

    fn put<T: Serialize + Send + Sync + 'static>(&self, key: &str, value: T) {
        if let Err(e) = store::write_json(&self.path(key), &value) {
            warn!("saving snapshot {key} failed: {e:#}");
        }
        self.mem.lock().unwrap_or_else(|p| p.into_inner()).insert(key.to_string(), Arc::new(value));
    }
}

pub struct Spotify {
    core: Arc<FastifyCore>,
    snaps: Snapshots,
    pub history: PlayHistory,
    pub played: ContextHistory,
    pub covers: Covers,
}

/// Create the core with fastui's dirs: credentials + key store in the data dir, audio in
/// `<cache>/audio`.
pub fn open_core(paths: &Paths, audio_cache_mb: u64) -> Result<Arc<FastifyCore>> {
    let core = FastifyCore::new(
        paths.data_dir.to_string_lossy().into_owned(),
        paths.cache_dir.to_string_lossy().into_owned(),
        audio_cache_mb * 1024 * 1024,
    )
    .context("starting the Spotify core")?;
    Ok(core)
}

/// OAuth in the browser (xdg-open; the URL is printed too), then a librespot login that stores
/// reusable credentials in the data dir. Returns the username.
pub async fn login(core: &Arc<FastifyCore>) -> Result<String> {
    let client = OAuthClientBuilder::new(CLIENT_ID, REDIRECT, vec!["streaming"])
        .open_in_browser()
        .with_custom_message("<h1>fastui is logged in</h1><p>You can close this tab.</p>")
        .build()
        .context("building the OAuth client")?;
    info!("login: waiting for the browser OAuth redirect on {REDIRECT}");
    let token = client.get_access_token_async().await.context("OAuth login")?;
    let user = core.clone().login(token.access_token).await.context("Spotify login with the OAuth token")?;
    info!("logged in as {user}, credentials stored");
    Ok(user)
}

impl Spotify {
    pub fn new(core: Arc<FastifyCore>, paths: &Paths) -> Result<Self> {
        let covers = Covers::new(paths.covers_dir())?;
        Ok(Self {
            core,
            snaps: Snapshots { dir: paths.snapshots_dir(), mem: Default::default() },
            history: PlayHistory::load(paths.history_file()),
            played: ContextHistory::load(paths.played_contexts_file()),
            covers,
        })
    }

    pub fn core(&self) -> &Arc<FastifyCore> {
        &self.core
    }

    pub fn has_credentials(&self) -> bool {
        self.core.has_stored_credentials()
    }

    /// Trim the cover cache in the background (call once at startup on the runtime).
    pub fn prune_covers(&self) {
        let covers = self.covers.clone();
        tokio::task::spawn_blocking(move || covers.prune(COVERS_LIMIT_BYTES));
    }

    /// Connect with stored credentials (cheap when connected). Remembers the username.
    pub async fn connect(&self) -> Result<String> {
        let t = Instant::now();
        let user = self.core.clone().connect().await.context("connecting to Spotify")?;
        debug!("session ready in {} ms", t.elapsed().as_millis());
        if self.cached_username().as_deref() != Some(&user) {
            info!("session user {user}");
            self.snaps.put("username", user.clone());
        }
        Ok(user)
    }

    pub fn cached_username(&self) -> Option<String> {
        self.snaps.get("username")
    }

    // --- recently played contexts ---

    /// Last remote list merged with our own played contexts.
    pub fn cached_recent(&self) -> Vec<PlayedContext> {
        merge_played(liked_mirrors_as_liked(self.snaps.get("recent_remote").unwrap_or_default()), self.played.items())
    }

    /// Spotify's recently-played (any device) with headers, merged with our own.
    pub async fn recent(&self) -> Result<Vec<PlayedContext>> {
        let t = Instant::now();
        let remote = self.core.clone().recently_played().await.context("recently played")?;
        let playlist_ids: Vec<String> = remote.iter().filter(|c| c.kind == "playlist").map(|c| c.id.clone()).collect();
        let album_ids: Vec<String> = remote.iter().filter(|c| c.kind == "album").map(|c| c.id.clone()).collect();
        let (playlists, albums) = tokio::join!(
            self.core.clone().playlist_infos(playlist_ids),
            self.core.clone().albums(album_ids)
        );
        let mut headers: HashMap<String, ContextInfo> = HashMap::new();
        match playlists {
            Ok(ps) => headers.extend(ps.into_iter().map(|p| (format!("playlist_{}", p.id), Playlist::from(p).info()))),
            Err(e) => warn!("recent: playlist headers failed: {e}"),
        }
        match albums {
            Ok(al) => headers.extend(al.into_iter().map(|a| (format!("album_{}", a.id), Album::from(a).info()))),
            Err(e) => warn!("recent: album headers failed: {e}"),
        }
        let total = remote.len();
        let list: Vec<PlayedContext> = remote
            .into_iter()
            .filter_map(|c| {
                // Liked Songs needs no header; artists and other collections aren't returned
                // by the core yet.
                let info = if c.kind == "liked" { Some(ContextInfo::liked()) } else { headers.get(&format!("{}_{}", c.kind, c.id)).cloned() };
                if info.is_none() {
                    debug!("recent: no header for {} {}, left out", c.kind, c.id);
                }
                Some(PlayedContext { info: info?, played_at: c.last_played_ms })
            })
            .collect();
        debug!("recent: {}/{total} contexts with headers in {} ms", list.len(), t.elapsed().as_millis());
        let list = liked_mirrors_as_liked(list);
        self.snaps.put("recent_remote", list.clone());
        Ok(merge_played(list, self.played.items()))
    }

    // --- library ---

    pub fn cached_liked(&self) -> Option<Vec<Track>> {
        self.snaps.get("liked")
    }

    pub async fn liked(&self) -> Result<Vec<Track>> {
        let t = Instant::now();
        let list: Vec<Track> = self.core.clone().liked_tracks().await.context("liked songs")?;
        debug!("liked: {} tracks in {} ms", list.len(), t.elapsed().as_millis());
        self.snaps.put("liked", list.clone());
        Ok(list)
    }

    pub fn cached_playlists(&self) -> Option<Vec<Playlist>> {
        self.snaps.get("playlists")
    }

    /// The rootlist (library playlists, in Spotify's order).
    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        let t = Instant::now();
        let list: Vec<Playlist> = self.core.clone().playlists().await.context("playlists")?.into_iter().map(Playlist::from).collect();
        debug!("playlists: {} in {} ms", list.len(), t.elapsed().as_millis());
        self.snaps.put("playlists", list.clone());
        Ok(list)
    }

    pub fn cached_saved_albums(&self) -> Option<Vec<Album>> {
        self.snaps.get("albums")
    }

    pub async fn saved_albums(&self) -> Result<Vec<Album>> {
        let t = Instant::now();
        let list: Vec<Album> = self.core.clone().saved_albums().await.context("saved albums")?.into_iter().map(Album::from).collect();
        debug!("saved albums: {} in {} ms", list.len(), t.elapsed().as_millis());
        self.snaps.put("albums", list.clone());
        Ok(list)
    }

    /// "Made for you" (Daily Mixes, Discover Weekly, ...).
    pub fn cached_made_for_you(&self) -> Option<Vec<Playlist>> {
        self.snaps.get("made_for_you")
    }

    pub async fn made_for_you(&self) -> Result<Vec<Playlist>> {
        let list: Vec<Playlist> = self.core.clone().made_for_you().await.context("made for you")?.into_iter().map(Playlist::from).collect();
        self.snaps.put("made_for_you", list.clone());
        Ok(list)
    }

    pub fn cached_followed_artists(&self) -> Option<Vec<Artist>> {
        self.snaps.get("artists")
    }

    /// Followed artists, most recently followed first. The core only lists ids; names/images
    /// come from the artist page (cached per artist, so only new follows cost a lookup).
    /// While lookups run, `progress` gets the list so far with placeholders for pending ids.
    pub async fn followed_artists(&self, progress: &(dyn Fn(Vec<Artist>) + Send + Sync)) -> Result<Vec<Artist>> {
        let t = Instant::now();
        let ids = self.core.clone().followed_artist_ids().await.context("followed artists")?;
        let mut found: HashMap<String, Option<Artist>> = self
            .cached_followed_artists()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.id.clone(), Some(a)))
            .collect();
        let missing: Vec<String> = ids.iter().filter(|id| !found.contains_key(*id)).cloned().collect();
        if !missing.is_empty() {
            info!("followed artists: looking up {} of {} names", missing.len(), ids.len());
            progress(followed_list(&ids, &found));
        }
        // 4 at a time: artist pages are a few requests each.
        for chunk in missing.chunks(4) {
            let pages = futures_util::future::join_all(chunk.iter().map(|id| self.artist(id))).await;
            for (id, page) in chunk.iter().zip(pages) {
                let artist = page.map(|p| p.artist).inspect_err(|e| warn!("followed artist {id}: header failed, left out: {e:#}")).ok();
                found.insert(id.clone(), artist);
            }
            progress(followed_list(&ids, &found));
        }
        let list = followed_list(&ids, &found);
        debug!("followed artists: {} ({} looked up) in {} ms", list.len(), missing.len(), t.elapsed().as_millis());
        self.snaps.put("artists", list.clone());
        Ok(list)
    }

    // --- pages ---

    pub fn cached_playlist(&self, id: &str) -> Option<Vec<Track>> {
        self.snaps.get(&format!("playlist_{id}"))
    }

    pub async fn playlist(&self, id: &str) -> Result<Vec<Track>> {
        let t = Instant::now();
        let list: Vec<Track> = self
            .core
            .clone()
            .playlist_tracks(id.to_string())
            .await
            .with_context(|| format!("playlist {id}"))?;
        debug!("playlist {id}: {} tracks in {} ms", list.len(), t.elapsed().as_millis());
        self.snaps.put(&format!("playlist_{id}"), list.clone());
        Ok(list)
    }

    /// First tracks of a playlist for its cover mosaic, no network: the full playlist snapshot
    /// (`true`) or the last [`Self::playlist_cover_tracks`] one (`false`).
    pub fn cached_playlist_cover_tracks(&self, id: &str) -> Option<(Vec<Track>, bool)> {
        if let Some(t) = self.cached_playlist(id) {
            return Some((t, true));
        }
        self.snaps.get(&format!("playlist_cover_{id}")).map(|t| (t, false))
    }

    /// The playlist's first four tracks (cheaper than the whole playlist), for its cover mosaic.
    pub async fn playlist_cover_tracks(&self, id: &str) -> Result<Vec<Track>> {
        let t = Instant::now();
        let list: Vec<Track> = self
            .core
            .clone()
            .playlist_cover_tracks(id.to_string())
            .await
            .with_context(|| format!("playlist {id} cover tracks"))?;
        debug!("playlist {id}: {} cover tracks in {} ms", list.len(), t.elapsed().as_millis());
        self.snaps.put(&format!("playlist_cover_{id}"), list.clone());
        Ok(list)
    }

    pub fn cached_album(&self, id: &str) -> Option<AlbumPage> {
        self.snaps.get(&format!("album_{id}"))
    }

    pub async fn album(&self, id: &str) -> Result<AlbumPage> {
        let p = self.core.clone().album(id.to_string()).await.with_context(|| format!("album {id}"))?;
        let page = AlbumPage { album: p.album.into(), tracks: p.tracks };
        self.snaps.put(&format!("album_{id}"), page.clone());
        Ok(page)
    }

    pub fn cached_artist(&self, id: &str) -> Option<ArtistPage> {
        self.snaps.get(&format!("artist_{id}"))
    }

    pub async fn artist(&self, id: &str) -> Result<ArtistPage> {
        let p = self.core.clone().artist(id.to_string()).await.with_context(|| format!("artist {id}"))?;
        let page = ArtistPage {
            artist: Artist { id: p.id, name: p.name, image_url: p.image_url },
            biography: p.biography,
            monthly_listeners: p.monthly_listeners,
            followed: p.followed,
            top_tracks: p.top_tracks,
            albums: p.albums.into_iter().map(Album::from).collect(),
            related: p.related.into_iter().map(Artist::from).collect(),
        };
        self.snaps.put(&format!("artist_{id}"), page.clone());
        Ok(page)
    }

    /// Tracks of any context (for playing it).
    pub async fn context_tracks(&self, ctx: &ContextRef) -> Result<Vec<Track>> {
        match ctx {
            ContextRef::Playlist(id) => self.playlist(id).await,
            ContextRef::Album(id) => Ok(self.album(id).await?.tracks),
            ContextRef::Artist(id) => Ok(self.artist(id).await?.top_tracks),
            ContextRef::Liked => self.liked().await,
            ContextRef::Search(q) => Ok(self.search(q).await?.tracks),
        }
    }

    pub fn cached_context_tracks(&self, ctx: &ContextRef) -> Option<Vec<Track>> {
        match ctx {
            ContextRef::Playlist(id) => self.cached_playlist(id),
            ContextRef::Album(id) => self.cached_album(id).map(|p| p.tracks),
            ContextRef::Artist(id) => self.cached_artist(id).map(|p| p.top_tracks),
            ContextRef::Liked => self.cached_liked(),
            ContextRef::Search(_) => None,
        }
    }

    // --- search, likes, lyrics, autoplay ---

    /// Tracks (context-resolve) and albums/playlists/artists (pathfinder), concurrently. A
    /// failing half is logged and left empty.
    pub async fn search(&self, query: &str) -> Result<SearchResults> {
        let t = Instant::now();
        let (tracks, catalog) = tokio::join!(
            self.core.clone().search_tracks(query.to_string()),
            self.core.clone().search_catalog(query.to_string())
        );
        let mut out = SearchResults::default();
        let tracks_err = match tracks {
            Ok(t) => {
                out.tracks = t;
                None
            }
            Err(e) => Some(e),
        };
        let catalog_err = match catalog {
            Ok(c) => {
                out.albums = c.albums.into_iter().map(Album::from).collect();
                out.playlists = c.playlists.into_iter().map(Playlist::from).collect();
                out.artists = c.artists.into_iter().map(Artist::from).collect();
                None
            }
            Err(e) => Some(e),
        };
        match (tracks_err, catalog_err) {
            (Some(a), Some(b)) => return Err(anyhow::anyhow!("search failed: tracks: {a}; catalog: {b}")),
            (Some(e), None) => warn!("search tracks failed: {e}"),
            (None, Some(e)) => warn!("search catalog failed: {e}"),
            (None, None) => {}
        }
        debug!(
            "search: {} tracks, {} albums, {} playlists, {} artists in {} ms",
            out.tracks.len(),
            out.albums.len(),
            out.playlists.len(),
            out.artists.len(),
            t.elapsed().as_millis()
        );
        Ok(out)
    }

    /// Whether the track is in Liked Songs, by the last snapshot.
    pub fn is_liked(&self, track_id: &str) -> bool {
        self.cached_liked().is_some_and(|l| l.iter().any(|t| t.id == track_id))
    }

    /// Like/unlike; the Liked snapshot is updated right away.
    pub async fn set_liked(&self, track: &Track, liked: bool) -> Result<()> {
        self.core
            .clone()
            .set_liked(vec![track.id.clone()], liked)
            .await
            .with_context(|| format!("{} {}", if liked { "like" } else { "unlike" }, track.id))?;
        info!("{} {}", if liked { "liked" } else { "unliked" }, track.id);
        let mut list = self.cached_liked().unwrap_or_default();
        list.retain(|t| t.id != track.id);
        if liked {
            list.insert(0, track.clone());
        }
        self.snaps.put("liked", list);
        Ok(())
    }

    pub async fn playlist_add(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.core
            .clone()
            .playlist_add(playlist_id.to_string(), vec![track_id.to_string()])
            .await
            .with_context(|| format!("add {track_id} to playlist {playlist_id}"))?;
        info!("added {track_id} to playlist {playlist_id}");
        Ok(())
    }

    /// Removes one row: the `occurrence`-th copy (0-based) of the track.
    pub async fn playlist_remove(&self, playlist_id: &str, track_id: &str, occurrence: u32) -> Result<()> {
        self.core
            .clone()
            .playlist_remove(playlist_id.to_string(), track_id.to_string(), occurrence)
            .await
            .with_context(|| format!("remove {track_id} from playlist {playlist_id}"))?;
        info!("removed {track_id} (copy {occurrence}) from playlist {playlist_id}");
        Ok(())
    }

    pub async fn playlist_create(&self, name: &str) -> Result<String> {
        let id = self.core.clone().playlist_create(name.to_string()).await.with_context(|| format!("create playlist {name:?}"))?;
        info!("created playlist {id} {name:?}");
        Ok(id)
    }

    pub async fn playlist_rename(&self, playlist_id: &str, name: &str) -> Result<()> {
        self.core
            .clone()
            .playlist_rename(playlist_id.to_string(), name.to_string())
            .await
            .with_context(|| format!("rename playlist {playlist_id}"))?;
        info!("renamed playlist {playlist_id} to {name:?}");
        Ok(())
    }

    /// Delete an own playlist, unfollow someone else's. Returns whether it was own.
    pub async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<bool> {
        let own = self
            .core
            .clone()
            .remove_from_library(playlist_id.to_string())
            .await
            .with_context(|| format!("remove playlist {playlist_id} from the library"))?;
        info!("{} playlist {playlist_id}", if own { "deleted" } else { "unfollowed" });
        Ok(own)
    }

    pub async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        self.core
            .clone()
            .set_album_saved(album_id.to_string(), saved)
            .await
            .with_context(|| format!("{} album {album_id}", if saved { "save" } else { "unsave" }))?;
        info!("{} album {album_id}", if saved { "saved" } else { "unsaved" });
        Ok(())
    }

    pub async fn set_artist_followed(&self, artist_id: &str, follow: bool) -> Result<()> {
        let core = self.core.clone();
        let r = if follow { core.follow_artist(artist_id.to_string()).await } else { core.unfollow_artist(artist_id.to_string()).await };
        r.with_context(|| format!("{} artist {artist_id}", if follow { "follow" } else { "unfollow" }))?;
        info!("{} artist {artist_id}", if follow { "followed" } else { "unfollowed" });
        Ok(())
    }

    /// Which of these playlists contain the track, fresh from the server.
    pub async fn playlists_containing(&self, playlist_ids: Vec<String>, track_id: &str) -> Result<Vec<String>> {
        let n = playlist_ids.len();
        let t = Instant::now();
        let ids = self
            .core
            .clone()
            .playlists_containing(playlist_ids, track_id.to_string())
            .await
            .with_context(|| format!("playlists containing {track_id}"))?;
        debug!("{track_id} is in {} of {n} playlists ({} ms)", ids.len(), t.elapsed().as_millis());
        Ok(ids)
    }

    /// Lyrics (word/line synced when available); None when no provider has them. The core
    /// caches per track on disk, so a hit needs no session.
    pub async fn lyrics(&self, track_id: &str) -> Result<Option<Lyrics>> {
        let l = self.core.clone().lyrics(track_id.to_string()).await.with_context(|| format!("lyrics {track_id}"))?;
        Ok(l.map(Lyrics::from))
    }

    /// Recommendations to append when the queue runs out.
    pub async fn autoplay(&self, req: &AutoplayRequest) -> Result<Vec<Track>> {
        let t = Instant::now();
        let list: Vec<Track> = self
            .core
            .clone()
            .autoplay(req.seed.clone(), req.recent_track_ids.clone())
            .await
            .with_context(|| format!("autoplay after {}", req.seed))?;
        info!("autoplay {}: +{} tracks in {} ms", req.seed, list.len(), t.elapsed().as_millis());
        Ok(list)
    }

    /// Track metadata by id, in order.
    pub async fn tracks(&self, ids: Vec<String>) -> Result<Vec<Track>> {
        self.core.clone().tracks(ids).await.context("track metadata")
    }
}

/// `ids` in order: known artists, a placeholder for ids not looked up yet, failed lookups left out.
fn followed_list(ids: &[String], found: &HashMap<String, Option<Artist>>) -> Vec<Artist> {
    ids.iter()
        .filter_map(|id| match found.get(id) {
            Some(a) => a.clone(),
            None => Some(Artist::placeholder(id)),
        })
        .collect()
}

/// Spotify-generated copy of Liked Songs (`37i9dQZF1F…`, Liked Songs art; shows up in recently
/// played when played from some devices): becomes Liked Songs itself, one row per context.
fn liked_mirrors_as_liked(list: Vec<PlayedContext>) -> Vec<PlayedContext> {
    let mut out: Vec<PlayedContext> = Vec::with_capacity(list.len());
    for mut p in list {
        if matches!(p.info.context, ContextRef::Playlist(_)) && p.info.image_url.as_deref().is_some_and(|u| u.contains("/liked-songs/")) {
            debug!("recent: {:?} has the Liked Songs art, shown as Liked Songs", p.info.context);
            p.info = ContextInfo::liked();
        }
        if out.iter().any(|o| o.info.context == p.info.context) {
            continue;
        }
        out.push(p);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artist(id: &str) -> Artist {
        Artist { id: id.into(), name: format!("name {id}"), image_url: None }
    }

    #[test]
    fn followed_list_keeps_order_with_placeholders_and_drops_failures() {
        let ids: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let found = HashMap::from([("a".to_string(), Some(artist("a"))), ("c".to_string(), None), ("d".to_string(), Some(artist("d")))]);
        let list = followed_list(&ids, &found);
        assert_eq!(list, vec![artist("a"), Artist::placeholder("b"), artist("d")]);
        assert!(list[1].is_placeholder());
        assert_eq!(list[1].info().title, "… b");
    }

    fn played(context: ContextRef, image: Option<&str>, at: i64) -> PlayedContext {
        PlayedContext { info: ContextInfo { context, title: "x".into(), subtitle: String::new(), image_url: image.map(Into::into) }, played_at: at }
    }

    #[test]
    fn liked_songs_mirror_playlist_becomes_liked_songs() {
        let list = vec![
            played(ContextRef::Playlist("37i9dQZF1F5p3rmiWPIYgZ".into()), Some("https://misc.scdn.co/liked-songs/liked-songs-300.png"), 3),
            played(ContextRef::Playlist("a".into()), Some("https://i.scdn.co/image/ab67706c0000da84aa"), 2),
            played(ContextRef::Liked, None, 1),
        ];
        let out = liked_mirrors_as_liked(list);
        let got: Vec<(ContextRef, i64)> = out.into_iter().map(|p| (p.info.context, p.played_at)).collect();
        assert_eq!(got, [(ContextRef::Liked, 3), (ContextRef::Playlist("a".into()), 2)]);
    }
}
