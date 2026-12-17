//! The last local queue across restarts, like Fastify's `queue.json`: on startup the TUI shows
//! the last track paused at its position with the whole queue (context, hand-queued, autoplay,
//! shuffle, repeat), so play resumes where fastui left off.
//!
//! - File: `<data>/queue.json` ([`SavedQueue`], atomic write). Wrong version, corrupt or
//!   inconsistent → logged, fastui starts empty.
//! - Saved by [`Saver`] from the event loop: on every queue change/track start (controller dirty
//!   flag), on pause and seeks while paused, every [`SAVE_EVERY`] while playing (fastui can be
//!   killed), and on quit.
//! - What's saved is always the LOCAL player's queue ([`Persist`] from the controller). While keys
//!   control another device or a Jam, the local queue doesn't change, so nothing is written; a
//!   Connect transfer to fastui makes it the local queue again.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::player::PlayState;
use crate::queue::Queue;

pub const VERSION: u32 = 1;
/// Position save interval while playing.
pub const SAVE_EVERY: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize)]
pub struct SavedQueue {
    pub version: u32,
    pub queue: Queue,
    pub position_ms: u64,
    pub saved_at_ms: u64,
}

#[derive(Serialize)]
struct SavedRef<'a> {
    version: u32,
    queue: &'a Queue,
    position_ms: u64,
    saved_at_ms: u64,
}

#[derive(Deserialize)]
struct Header {
    version: u32,
}

/// What the controller wants on disk.
pub enum Persist<'a> {
    Save(&'a Queue),
    /// Nothing to resume (queue ended, empty): remove the file.
    Clear,
    /// Leave the file as it is (playback stopped after errors: network down, not the user).
    Keep(&'static str),
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The saved queue, if there is a usable one (missing: None quietly; broken: warned).
pub fn load(path: &Path) -> Option<SavedQueue> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            debug!("resume: no saved queue");
            return None;
        }
        Err(e) => {
            warn!("resume: reading {} failed, starting empty: {e}", path.display());
            return None;
        }
    };
    match serde_json::from_slice::<Header>(&data) {
        Ok(h) if h.version == VERSION => {}
        Ok(h) => {
            warn!("resume: {} has version {}, expected {VERSION}: starting empty", path.display(), h.version);
            return None;
        }
        Err(e) => {
            warn!("resume: {} is corrupt, starting empty: {e}", path.display());
            return None;
        }
    }
    let saved: SavedQueue = match serde_json::from_slice(&data) {
        Ok(s) => s,
        Err(e) => {
            warn!("resume: {} is corrupt, starting empty: {e}", path.display());
            return None;
        }
    };
    if let Err(e) = saved.queue.validate() {
        warn!("resume: {} holds an inconsistent queue ({e}), starting empty", path.display());
        return None;
    }
    if saved.queue.current().is_none() {
        debug!("resume: saved queue has no current track");
        return None;
    }
    Some(saved)
}

pub fn save(path: &Path, queue: &Queue, position_ms: u64) -> Result<()> {
    let saved = SavedRef { version: VERSION, queue, position_ms, saved_at_ms: now_ms() };
    crate::store::write_json(path, &saved).context("saving the queue")
}

/// Remove the file; true when there was one.
pub fn clear(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

struct Last {
    /// Position of a paused save (None: not paused then).
    paused_at: Option<u64>,
    at: Instant,
}

/// Decides when to write and writes (see the module docs).
pub struct Saver {
    path: PathBuf,
    /// Last write (or the restored state); None: nothing to save until the queue changes.
    last: Option<Last>,
}

impl Saver {
    pub fn new(path: PathBuf) -> Self {
        Self { path, last: None }
    }

    /// The restored queue is on disk already, paused at `position_ms`.
    pub fn restored(&mut self, position_ms: u64, now: Instant) {
        self.last = Some(Last { paused_at: Some(position_ms), at: now });
    }

    /// Why a write is due now, if it is. `dirty`: the controller's queue changed.
    pub fn due(&self, dirty: bool, state: &PlayState, position_ms: u64, now: Instant) -> Option<&'static str> {
        if dirty {
            return Some("queue changed");
        }
        let last = self.last.as_ref()?;
        match state {
            PlayState::Paused if last.paused_at != Some(position_ms) => Some("paused"),
            PlayState::Playing if now.duration_since(last.at) >= SAVE_EVERY => Some("position"),
            _ => None,
        }
    }

    pub fn write(&mut self, persist: Persist<'_>, state: &PlayState, position_ms: u64, now: Instant, why: &str) {
        match persist {
            Persist::Save(q) => match save(&self.path, q, position_ms) {
                Ok(()) => debug!(
                    "resume: saved {} at {position_ms} ms, {} upcoming ({why})",
                    q.current().map_or("-", |t| t.id.as_str()),
                    q.upcoming_len()
                ),
                Err(e) => warn!("resume: saving the queue failed ({why}): {e:#}"),
            },
            Persist::Clear => match clear(&self.path) {
                Ok(true) => debug!("resume: nothing to resume, removed the saved queue ({why})"),
                Ok(false) => {}
                Err(e) => warn!("resume: removing the saved queue failed ({why}): {e:#}"),
            },
            Persist::Keep(reason) => debug!("resume: saved queue kept as it is: {reason} ({why})"),
        }
        // Also after a failure: retrying every loop turn would only spam the log.
        self.last = Some(Last { paused_at: (*state == PlayState::Paused).then_some(position_ms), at: now });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ContextInfo, Track};

    fn t(id: &str) -> Track {
        Track { id: id.into(), title: id.into(), artists: "A".into(), album: "B".into(), album_id: None, image_url: None, duration_ms: 200_000, artist_refs: vec![] }
    }

    fn queue() -> Queue {
        let mut q = Queue::new();
        q.set_context(Some(ContextInfo::liked()), vec![t("a"), t("b"), t("c")], Some(1), false);
        q.add_to_queue(t("q"));
        q
    }

    #[test]
    fn store_roundtrip_and_broken_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        assert!(load(&path).is_none(), "missing");
        save(&path, &queue(), 61_000).unwrap();
        let s = load(&path).unwrap();
        assert_eq!((s.version, s.position_ms), (VERSION, 61_000));
        assert!(s.saved_at_ms > 0);
        assert_eq!(s.queue.current().unwrap().id, "b");
        assert_eq!(s.queue.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["q"]);

        std::fs::write(&path, b"{\"version\":1,\"queue\":").unwrap();
        assert!(load(&path).is_none(), "corrupt");
        let mut v: serde_json::Value = serde_json::to_value(SavedRef { version: VERSION + 1, queue: &queue(), position_ms: 0, saved_at_ms: 0 }).unwrap();
        std::fs::write(&path, v.to_string()).unwrap();
        assert!(load(&path).is_none(), "other version");
        v["version"] = VERSION.into();
        v["queue"]["pos"] = 99.into();
        std::fs::write(&path, v.to_string()).unwrap();
        assert!(load(&path).is_none(), "inconsistent");
        save(&path, &Queue::new(), 0).unwrap();
        assert!(load(&path).is_none(), "no current track");

        assert!(clear(&path).unwrap());
        assert!(!clear(&path).unwrap());
    }

    #[test]
    fn saver_writes_on_changes_pause_and_periodically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut s = Saver::new(path.clone());
        let t0 = Instant::now();
        assert_eq!(s.due(false, &PlayState::Paused, 5, t0), None, "nothing changed since startup");
        s.restored(5, t0);
        assert_eq!(s.due(false, &PlayState::Paused, 5, t0), None, "restored position is on disk");
        assert_eq!(s.due(false, &PlayState::Paused, 9, t0), Some("paused"), "seek while paused");
        assert_eq!(s.due(false, &PlayState::Playing, 9, t0 + Duration::from_secs(1)), None);
        assert_eq!(s.due(false, &PlayState::Playing, 9, t0 + SAVE_EVERY), Some("position"));
        assert_eq!(s.due(true, &PlayState::Loading, 0, t0), Some("queue changed"));

        let q = queue();
        s.write(Persist::Save(&q), &PlayState::Playing, 20_000, t0, "test");
        assert_eq!(load(&path).unwrap().position_ms, 20_000);
        assert_eq!(s.due(false, &PlayState::Playing, 30_000, t0 + Duration::from_secs(14)), None);
        assert_eq!(s.due(false, &PlayState::Paused, 30_000, t0), Some("paused"));
        s.write(Persist::Keep("test"), &PlayState::Paused, 30_000, t0, "test");
        assert_eq!(load(&path).unwrap().position_ms, 20_000, "kept");
        assert_eq!(s.due(false, &PlayState::Paused, 30_000, t0), None);
        s.write(Persist::Clear, &PlayState::Stopped, 0, t0, "test");
        assert!(!path.exists());
    }

    #[test]
    fn queue_file_from_before_the_history_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let track = |id: &str| serde_json::to_value(t(id)).unwrap();
        let old = serde_json::json!({
            "version": 1,
            "position_ms": 42_000,
            "saved_at_ms": 1,
            "queue": {
                "context": ContextInfo::liked(),
                "tracks": [track("a"), track("b"), track("c")],
                "uids": [1, 2, 3],
                "autoplay_from": 3,
                "order": [0, 1, 2],
                "pos": 0,
                "user": [{ "uid": 5, "track": track("q2") }],
                "playing_queued": { "uid": 4, "track": track("q1") },
                "shuffle": false,
                "repeat": "Off",
                "autoplay_exhausted": null,
                "last_uid": 5
            }
        });
        std::fs::write(&path, old.to_string()).unwrap();
        let s = load(&path).expect("migrated");
        assert_eq!(s.position_ms, 42_000);
        let ids = |items: Vec<crate::queue::Item>| items.iter().map(|i| i.track.id.clone()).collect::<Vec<_>>();
        assert_eq!(s.queue.current().unwrap().id, "q1");
        assert_eq!(ids(s.queue.played_items(10)), ["a"]);
        assert_eq!(ids(s.queue.upcoming_items(10)), ["q2", "b", "c"]);
        assert_eq!(s.queue.current_item().unwrap().uid, 4);
    }
}
