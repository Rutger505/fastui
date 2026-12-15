//! Play queue, like Spotify (and Fastify's PlaybackService): a context (playlist/album/Liked
//! Songs/artist/search results) played in order or shuffled, hand-queued tracks ("add to queue")
//! that play right after the current one before the context continues, repeat off/context/track,
//! and autoplay recommendations appended when the context is about to run out.
//!
//! Pure model: no I/O, no player calls. The caller plays what `advance`/`previous` return,
//! preloads `peek_next`, prefetches `upcoming`, and asks the core for autoplay via
//! `autoplay_request` → `append_autoplay`.

use std::collections::VecDeque;

use rand::Rng;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::models::{ContextInfo, ContextRef, Track};

/// Autoplay is fetched when at most this many context tracks are left (Fastify: 1).
pub const AUTOPLAY_WHEN_LEFT: usize = 1;
/// "Previous" restarts the current track when it played longer than this.
pub const PREVIOUS_RESTARTS_AFTER_MS: u64 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Repeat {
    #[default]
    Off,
    Context,
    Track,
}

impl Repeat {
    pub fn cycle(self) -> Self {
        match self {
            Repeat::Off => Repeat::Context,
            Repeat::Context => Repeat::Track,
            Repeat::Track => Repeat::Off,
        }
    }
}

/// Where the current/upcoming track comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Context,
    /// Hand-queued.
    Queued,
    Autoplay,
}

/// Why we move on: the track ended (honours repeat-track) or the user skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    EndOfTrack,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoplayRequest {
    /// Context uri, or `spotify:track:<last>` without one.
    pub seed: String,
    /// Track ids in play order (sent as "recently played", never returned).
    pub recent_track_ids: Vec<String>,
    /// Pass back to `append_autoplay`: detects queue changes meanwhile.
    pub key: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Queue {
    context: Option<ContextInfo>,
    /// Context tracks, then autoplay ones from `autoplay_from`.
    tracks: Vec<Track>,
    autoplay_from: usize,
    /// Play order: indices into `tracks`.
    order: Vec<usize>,
    /// Index into `order` of the current (or, while a queued track plays, last) context track.
    pos: Option<usize>,
    /// Hand-queued, next first.
    user: VecDeque<Track>,
    /// The current track is a hand-queued one (taken from `user`).
    playing_queued: Option<Track>,
    shuffle: bool,
    repeat: Repeat,
    /// Autoplay key that returned nothing: don't ask again.
    autoplay_exhausted: Option<String>,
}

enum Step {
    Same,
    Queued,
    To(usize),
    /// Repeat context: start over (reshuffled when shuffling).
    Wrap,
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn context(&self) -> Option<&ContextInfo> {
        self.context.as_ref()
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    pub fn user_queue(&self) -> impl Iterator<Item = &Track> {
        self.user.iter()
    }

    /// Replace the context and start at `start` (index into `tracks`). Hand-queued tracks stay.
    /// `shuffle`: the context's remembered mode (`ShuffleStore`); the start track stays first.
    /// `start: None` plays the whole context: its first track, or a random one when shuffling.
    pub fn set_context(&mut self, context: Option<ContextInfo>, tracks: Vec<Track>, start: Option<usize>, shuffle: bool) {
        let n = tracks.len();
        debug!(
            "queue: context {} with {n} tracks, start {start:?}, shuffle {shuffle}",
            context.as_ref().map(|c| c.context.key()).unwrap_or_else(|| "-".into())
        );
        self.context = context;
        self.tracks = tracks;
        self.autoplay_from = n;
        self.playing_queued = None;
        self.autoplay_exhausted = None;
        self.shuffle = shuffle;
        if n == 0 {
            self.order.clear();
            self.pos = None;
            return;
        }
        let start = match start {
            Some(i) => i.min(n - 1),
            None if shuffle => rand::rng().random_range(0..n),
            None => 0,
        };
        debug!("queue: starting at track {start}");
        self.order = (0..n).collect();
        self.pos = Some(start);
        if shuffle {
            self.reshuffle_after_current();
        }
    }

    fn current_index(&self) -> Option<usize> {
        self.pos.and_then(|p| self.order.get(p).copied())
    }

    pub fn current(&self) -> Option<&Track> {
        self.playing_queued.as_ref().or_else(|| self.current_index().map(|i| &self.tracks[i]))
    }

    pub fn current_origin(&self) -> Option<Origin> {
        if self.playing_queued.is_some() {
            return Some(Origin::Queued);
        }
        self.current_index().map(|i| self.origin_of(i))
    }

    fn origin_of(&self, i: usize) -> Origin {
        if i >= self.autoplay_from { Origin::Autoplay } else { Origin::Context }
    }

    /// Album normalisation gain: the current track plays in its own album's context.
    pub fn album_gain(&self) -> bool {
        self.playing_queued.is_none() && self.current_index().is_some_and(|i| self.is_album_track(i))
    }

    /// [`Self::album_gain`] for the track [`Self::peek_next`] returns.
    pub fn next_album_gain(&self) -> bool {
        let index = match self.step(Advance::EndOfTrack) {
            Some(Step::Same) => return self.album_gain(),
            Some(Step::To(p)) => self.order[p],
            Some(Step::Wrap) if !self.shuffle => self.order[0],
            _ => return false,
        };
        self.is_album_track(index)
    }

    fn is_album_track(&self, index: usize) -> bool {
        let Some(ContextRef::Album(album)) = self.context.as_ref().map(|c| &c.context) else { return false };
        self.origin_of(index) == Origin::Context && self.tracks[index].album_id.as_ref().is_none_or(|a| a == album)
    }

    fn step(&self, how: Advance) -> Option<Step> {
        if how == Advance::EndOfTrack && self.repeat == Repeat::Track && self.current().is_some() {
            return Some(Step::Same);
        }
        if !self.user.is_empty() {
            return Some(Step::Queued);
        }
        let pos = self.pos?;
        if pos + 1 < self.order.len() {
            return Some(Step::To(pos + 1));
        }
        // Repeat-track + skip behaves like repeat context (Spotify keeps going).
        if self.repeat != Repeat::Off && !self.order.is_empty() {
            return Some(Step::Wrap);
        }
        None
    }

    /// The track `advance(EndOfTrack)` would return (for preloading). A wrap under shuffle
    /// reshuffles, so its first track isn't known: None then.
    pub fn peek_next(&self) -> Option<&Track> {
        match self.step(Advance::EndOfTrack)? {
            Step::Same => self.current(),
            Step::Queued => self.user.front(),
            Step::To(p) => Some(&self.tracks[self.order[p]]),
            Step::Wrap if !self.shuffle => Some(&self.tracks[self.order[0]]),
            Step::Wrap => None,
        }
    }

    /// Move on; returns the new current track (None: queue ended, playback should stop).
    pub fn advance(&mut self, how: Advance) -> Option<Track> {
        match self.step(how)? {
            Step::Same => {}
            Step::Queued => self.playing_queued = self.user.pop_front(),
            Step::To(p) => {
                self.playing_queued = None;
                self.pos = Some(p);
            }
            Step::Wrap => {
                self.playing_queued = None;
                if self.shuffle {
                    self.order.shuffle(&mut rand::rng());
                }
                self.pos = Some(0);
                debug!("queue: wrapped around (repeat {:?})", self.repeat);
            }
        }
        self.current().cloned()
    }

    /// Go back one track (the caller restarts the current one instead when it played longer
    /// than [`PREVIOUS_RESTARTS_AFTER_MS`]). At the start: the first track again.
    pub fn previous(&mut self) -> Option<Track> {
        if self.playing_queued.take().is_some() {
            // The context track before the queued one already played: back to it.
            return self.current().cloned();
        }
        let pos = self.pos?;
        if pos > 0 {
            self.pos = Some(pos - 1);
        } else if self.repeat == Repeat::Context && !self.order.is_empty() {
            self.pos = Some(self.order.len() - 1);
        }
        self.current().cloned()
    }

    /// Jump to an upcoming context track (index into `upcoming_context`); hand-queued stay.
    pub fn skip_to_context(&mut self, offset: usize) -> Option<Track> {
        let pos = self.pos?;
        let target = pos + 1 + offset;
        if target >= self.order.len() {
            return None;
        }
        self.playing_queued = None;
        self.pos = Some(target);
        self.current().cloned()
    }

    /// Hand-queued first, then the context in play order (no wrap), at most `n`.
    pub fn upcoming(&self, n: usize) -> Vec<&Track> {
        let ctx = self.pos.map(|p| p + 1).unwrap_or(self.order.len());
        self.user.iter().chain(self.order[ctx.min(self.order.len())..].iter().map(|&i| &self.tracks[i])).take(n).collect()
    }

    /// Upcoming context tracks with their origin (TUI queue view).
    pub fn upcoming_context(&self) -> Vec<(&Track, Origin)> {
        let from = self.pos.map(|p| p + 1).unwrap_or(self.order.len()).min(self.order.len());
        self.order[from..].iter().map(|&i| (&self.tracks[i], self.origin_of(i))).collect()
    }

    pub fn add_to_queue(&mut self, track: Track) {
        debug!("queue: +{} (hand-queued, {} waiting)", track.id, self.user.len() + 1);
        self.user.push_back(track);
    }

    pub fn remove_queued(&mut self, index: usize) -> Option<Track> {
        self.user.remove(index)
    }

    pub fn clear_queued(&mut self) {
        self.user.clear();
    }

    /// On: new random order for everything after the current track (autoplay tracks stay last).
    /// Off: context order, continuing after the current track.
    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle == on {
            return;
        }
        self.shuffle = on;
        if on {
            self.reshuffle_after_current();
        } else if let Some(cur) = self.current_index() {
            self.order = (0..self.tracks.len()).collect();
            self.pos = Some(cur);
        }
    }

    fn reshuffle_after_current(&mut self) {
        let Some(cur) = self.current_index() else { return };
        let mut rng = rand::rng();
        let mut rest: Vec<usize> = (0..self.autoplay_from).filter(|&i| i != cur).collect();
        let mut auto: Vec<usize> = (self.autoplay_from..self.tracks.len()).filter(|&i| i != cur).collect();
        rest.shuffle(&mut rng);
        auto.shuffle(&mut rng);
        self.order = std::iter::once(cur).chain(rest).chain(auto).collect();
        self.pos = Some(0);
    }

    pub fn set_repeat(&mut self, repeat: Repeat) {
        self.repeat = repeat;
    }

    /// Autoplay is due (repeat off, at most [`AUTOPLAY_WHEN_LEFT`] context tracks left, not
    /// exhausted for this queue). `username` for the Liked Songs context uri.
    pub fn autoplay_request(&self, username: Option<&str>) -> Option<AutoplayRequest> {
        if self.repeat != Repeat::Off || self.order.is_empty() {
            return None;
        }
        let pos = self.pos?;
        if self.order.len() - 1 - pos > AUTOPLAY_WHEN_LEFT {
            return None;
        }
        let key = self.autoplay_key()?;
        if self.autoplay_exhausted.as_deref() == Some(&key) {
            return None;
        }
        let recent: Vec<String> = self.order.iter().map(|&i| self.tracks[i].id.clone()).collect();
        let seed = self
            .context
            .as_ref()
            .and_then(|c| c.context.uri(username))
            .unwrap_or_else(|| format!("spotify:track:{}", recent.last().expect("non-empty")));
        Some(AutoplayRequest { seed, recent_track_ids: recent, key })
    }

    /// Context (or last track) + queue length: changes when the queue does.
    fn autoplay_key(&self) -> Option<String> {
        let base = match &self.context {
            Some(c) => c.context.key(),
            None => format!("track_{}", self.tracks[*self.order.last()?].id),
        };
        Some(format!("{base}|{}", self.order.len()))
    }

    /// Append recommendations from `autoplay_request`. False (dropped) when the queue changed
    /// meanwhile. Empty `tracks` marks the request exhausted.
    pub fn append_autoplay(&mut self, key: &str, tracks: Vec<Track>) -> bool {
        if self.autoplay_key().as_deref() != Some(key) {
            debug!("autoplay result for {key} dropped: queue changed");
            return false;
        }
        if tracks.is_empty() {
            self.autoplay_exhausted = Some(key.to_string());
            return true;
        }
        let start = self.tracks.len();
        let seen: std::collections::HashSet<&str> = self.tracks.iter().map(|t| t.id.as_str()).collect();
        let fresh: Vec<Track> = tracks.into_iter().filter(|t| !seen.contains(t.id.as_str())).collect();
        debug!("queue: +{} autoplay tracks", fresh.len());
        self.tracks.extend(fresh);
        self.order.extend(start..self.tracks.len());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            artists: String::new(),
            album: String::new(),
            album_id: Some("alb".into()),
            image_url: None,
            duration_ms: 1000,
            artist_refs: vec![],
        }
    }

    fn tracks(ids: &[&str]) -> Vec<Track> {
        ids.iter().map(|i| t(i)).collect()
    }

    fn album() -> Option<ContextInfo> {
        Some(ContextInfo { context: ContextRef::Album("alb".into()), title: "A".into(), subtitle: String::new(), image_url: None })
    }

    fn id(t: Option<Track>) -> Option<String> {
        t.map(|t| t.id)
    }

    #[test]
    fn plays_in_order_and_ends() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(1), false);
        assert_eq!(q.current().unwrap().id, "b");
        assert_eq!(q.peek_next().unwrap().id, "c");
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("c".into()));
        assert_eq!(q.advance(Advance::EndOfTrack), None);
    }

    #[test]
    fn queued_tracks_play_before_the_context_continues() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.add_to_queue(t("y"));
        assert_eq!(q.peek_next().unwrap().id, "x");
        assert_eq!(id(q.advance(Advance::User)), Some("x".into()));
        assert_eq!(q.current_origin(), Some(Origin::Queued));
        assert!(!q.album_gain());
        assert_eq!(id(q.advance(Advance::User)), Some("y".into()));
        assert_eq!(id(q.advance(Advance::User)), Some("b".into()));
        assert!(q.album_gain());
        assert!(q.next_album_gain());
        q.add_to_queue(t("z"));
        assert!(!q.next_album_gain());
    }

    #[test]
    fn previous_from_queued_returns_to_context_track() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.advance(Advance::User);
        assert_eq!(id(q.previous()), Some("a".into()));
        assert_eq!(id(q.previous()), Some("a".into()));
    }

    #[test]
    fn repeat_modes() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b"]), Some(1), false);
        q.set_repeat(Repeat::Track);
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("b".into()));
        assert_eq!(id(q.advance(Advance::User)), Some("a".into()));
        q.set_repeat(Repeat::Context);
        q.advance(Advance::User);
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("a".into()));
        assert_eq!(id(q.previous()), Some("b".into()));
    }

    #[test]
    fn whole_context_starts_random_when_shuffling_first_otherwise() {
        let ids: Vec<String> = (0..50).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut q = Queue::new();
        q.set_context(album(), tracks(&refs), None, false);
        assert_eq!(q.current().unwrap().id, "0");
        // 20 shuffled starts all landing on track 0 by chance: 1 in 50^20.
        let starts: Vec<String> = (0..20)
            .map(|_| {
                q.set_context(album(), tracks(&refs), None, true);
                assert_eq!(q.upcoming(100).len(), 49);
                q.current().unwrap().id.clone()
            })
            .collect();
        assert!(starts.iter().any(|s| s != "0"), "shuffled play always started on track 0");
    }

    #[test]
    fn shuffle_keeps_current_first_and_unshuffle_continues_in_order() {
        let mut q = Queue::new();
        let ids: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        q.set_context(album(), tracks(&refs), Some(5), true);
        assert_eq!(q.current().unwrap().id, "5");
        let mut seen: Vec<String> = q.upcoming(100).iter().map(|t| t.id.clone()).collect();
        seen.sort();
        assert_eq!(seen.len(), 19);
        q.advance(Advance::User);
        let cur: usize = q.current().unwrap().id.parse().unwrap();
        q.set_shuffle(false);
        assert_eq!(q.current().unwrap().id, cur.to_string());
        if cur + 1 < 20 {
            assert_eq!(q.peek_next().unwrap().id, (cur + 1).to_string());
        }
    }

    #[test]
    fn autoplay_request_and_append() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        assert!(q.autoplay_request(None).is_none());
        q.advance(Advance::User);
        let req = q.autoplay_request(None).unwrap();
        assert_eq!(req.seed, "spotify:album:alb");
        assert_eq!(req.recent_track_ids, ["a", "b", "c"]);
        assert!(q.append_autoplay(&req.key, vec![t("c"), t("r1"), t("r2")]));
        assert_eq!(q.upcoming(10).iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["c", "r1", "r2"]);
        q.advance(Advance::User);
        assert_eq!(id(q.advance(Advance::User)), Some("r1".into()));
        assert_eq!(q.current_origin(), Some(Origin::Autoplay));
        // Stale key: dropped.
        assert!(!q.append_autoplay(&req.key, vec![t("z")]));
    }

    #[test]
    fn autoplay_exhausted_is_not_asked_again() {
        let mut q = Queue::new();
        q.set_context(None, tracks(&["a"]), Some(0), false);
        let req = q.autoplay_request(None).unwrap();
        assert_eq!(req.seed, "spotify:track:a");
        assert!(q.append_autoplay(&req.key, vec![]));
        assert!(q.autoplay_request(None).is_none());
        q.set_repeat(Repeat::Context);
        assert!(q.autoplay_request(None).is_none());
    }

    #[test]
    fn liked_seed_needs_username() {
        let mut q = Queue::new();
        let liked = Some(ContextInfo::liked());
        q.set_context(liked, tracks(&["a"]), Some(0), false);
        let req = q.autoplay_request(Some("rutger")).unwrap();
        assert_eq!(req.seed, "spotify:user:rutger:collection");
        assert!(q.append_autoplay(&req.key, vec![t("r")]));
    }
}
