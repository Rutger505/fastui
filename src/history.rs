//! Play history (tracks) and played contexts (playlists/albums/Liked Songs), both newest first,
//! one entry each, capped at 50: ports of Fastify's `PlayHistory` / `ContextHistory`. Shuffle is
//! remembered per context (`ShuffleStore`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;

use tracing::{debug, warn};

use crate::models::{ContextInfo, PlayedContext, Track};
use crate::store;

const MAX: usize = 50;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `history.json`: tracks that started playing.
pub struct PlayHistory {
    file: PathBuf,
    items: Mutex<Vec<Track>>,
}

impl PlayHistory {
    pub fn load(file: PathBuf) -> Self {
        let items = store::read_json(&file).unwrap_or_default();
        Self { file, items: Mutex::new(items) }
    }

    pub fn recent(&self) -> Vec<Track> {
        self.items.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Ids, oldest first (autoplay's "just played").
    pub fn recent_ids_oldest_first(&self) -> Vec<String> {
        self.recent().into_iter().rev().map(|t| t.id).collect()
    }

    pub fn record(&self, track: &Track) {
        let list = {
            let mut items = self.items.lock().unwrap_or_else(|p| p.into_inner());
            items.retain(|t| t.id != track.id);
            items.insert(0, track.clone());
            items.truncate(MAX);
            items.clone()
        };
        match store::write_json(&self.file, &list) {
            Ok(()) => debug!("history: recorded {}", track.id),
            Err(e) => warn!("saving play history failed: {e:#}"),
        }
    }
}

/// `played_contexts.json`: contexts started here, so "recently played" shows them right away
/// (Spotify's recently-played service catches up later, if at all).
pub struct ContextHistory {
    file: PathBuf,
    items: Mutex<Vec<PlayedContext>>,
}

impl ContextHistory {
    pub fn load(file: PathBuf) -> Self {
        let items = store::read_json(&file).unwrap_or_default();
        Self { file, items: Mutex::new(items) }
    }

    pub fn items(&self) -> Vec<PlayedContext> {
        self.items.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Started playback of `info`. Search results aren't recorded.
    pub fn record(&self, info: &ContextInfo) {
        if !info.context.is_recordable() {
            return;
        }
        self.record_at(info, now_ms());
    }

    fn record_at(&self, info: &ContextInfo, at: i64) {
        let key = info.context.key();
        let list = {
            let mut items = self.items.lock().unwrap_or_else(|p| p.into_inner());
            items.retain(|p| p.info.context.key() != key);
            items.insert(0, PlayedContext { info: info.clone(), played_at: at });
            items.truncate(MAX);
            items.clone()
        };
        match store::write_json(&self.file, &list) {
            Ok(()) => debug!("played context {key} saved"),
            Err(e) => warn!("saving played context {key} failed: {e:#}"),
        }
    }
}

/// Spotify's recently played merged with our own, by context, latest play wins; newest first.
/// The remote header is kept (refetched each refresh, so fresher) with the latest time.
pub fn merge_played(remote: Vec<PlayedContext>, local: Vec<PlayedContext>) -> Vec<PlayedContext> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, PlayedContext> = HashMap::new();
    for p in remote.into_iter().chain(local) {
        let key = p.info.context.key();
        match by_key.get_mut(&key) {
            None => {
                order.push(key.clone());
                by_key.insert(key, p);
            }
            Some(old) => old.played_at = old.played_at.max(p.played_at),
        }
    }
    let mut out: Vec<PlayedContext> = order.into_iter().filter_map(|k| by_key.remove(&k)).collect();
    out.sort_by_key(|p| std::cmp::Reverse(p.played_at));
    out
}

/// Shuffle per context key (`shuffle.json`): a context starts in the mode it was last left in.
pub struct ShuffleStore {
    file: PathBuf,
    on: Mutex<HashSet<String>>,
}

impl ShuffleStore {
    pub fn load(file: PathBuf) -> Self {
        let on = store::read_json(&file).unwrap_or_default();
        Self { file, on: Mutex::new(on) }
    }

    pub fn get(&self, context_key: &str) -> bool {
        self.on.lock().unwrap_or_else(|p| p.into_inner()).contains(context_key)
    }

    pub fn set(&self, context_key: &str, on: bool) {
        let snapshot = {
            let mut set = self.on.lock().unwrap_or_else(|p| p.into_inner());
            let changed = if on { set.insert(context_key.to_string()) } else { set.remove(context_key) };
            if !changed {
                return;
            }
            set.clone()
        };
        if let Err(e) = store::write_json(&self.file, &snapshot) {
            warn!("saving shuffle state failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ContextRef;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            artists: String::new(),
            album: String::new(),
            album_id: None,
            image_url: None,
            duration_ms: 1000,
            artist_refs: vec![],
        }
    }

    fn played(ctx: ContextRef, title: &str, at: i64) -> PlayedContext {
        PlayedContext { info: ContextInfo { context: ctx, title: title.into(), subtitle: String::new(), image_url: None }, played_at: at }
    }

    #[test]
    fn history_dedups_newest_first_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let h = PlayHistory::load(dir.path().join("history.json"));
        h.record(&track("a"));
        h.record(&track("b"));
        h.record(&track("a"));
        let ids: Vec<_> = h.recent().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["a", "b"]);
        let again = PlayHistory::load(dir.path().join("history.json"));
        assert_eq!(again.recent().len(), 2);
        assert_eq!(again.recent_ids_oldest_first(), ["b", "a"]);
    }

    #[test]
    fn history_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let h = PlayHistory::load(dir.path().join("history.json"));
        for i in 0..60 {
            h.record(&track(&i.to_string()));
        }
        assert_eq!(h.recent().len(), MAX);
        assert_eq!(h.recent()[0].id, "59");
    }

    #[test]
    fn contexts_skip_search_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let c = ContextHistory::load(dir.path().join("played_contexts.json"));
        c.record(&played(ContextRef::Search("x".into()), "x", 0).info);
        assert!(c.items().is_empty());
        c.record_at(&played(ContextRef::Album("1".into()), "A", 0).info, 5);
        c.record_at(&played(ContextRef::Liked, "Liked", 0).info, 6);
        c.record_at(&played(ContextRef::Album("1".into()), "A", 0).info, 7);
        let keys: Vec<_> = c.items().iter().map(|p| p.info.context.key()).collect();
        assert_eq!(keys, ["album_1", "liked_liked"]);
    }

    #[test]
    fn merge_keeps_remote_header_with_latest_time() {
        let remote = vec![played(ContextRef::Playlist("p".into()), "remote", 10), played(ContextRef::Album("a".into()), "al", 5)];
        let local = vec![played(ContextRef::Playlist("p".into()), "local", 20), played(ContextRef::Liked, "liked", 7)];
        let m = merge_played(remote, local);
        assert_eq!(m.iter().map(|p| (p.info.title.as_str(), p.played_at)).collect::<Vec<_>>(), [("remote", 20), ("liked", 7), ("al", 5)]);
    }

    #[test]
    fn shuffle_store_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let s = ShuffleStore::load(dir.path().join("shuffle.json"));
        s.set("playlist_x", true);
        assert!(ShuffleStore::load(dir.path().join("shuffle.json")).get("playlist_x"));
        s.set("playlist_x", false);
        assert!(!ShuffleStore::load(dir.path().join("shuffle.json")).get("playlist_x"));
    }
}
