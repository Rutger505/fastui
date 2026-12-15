//! Play queue, like Spotify (and Fastify's PlaybackService): a context (playlist/album/Liked
//! Songs/artist/search results) played in order or shuffled, hand-queued tracks ("add to queue")
//! that play right after the current one before the context continues, repeat off/context/track,
//! and autoplay recommendations appended when the context is about to run out.
//!
//! Pure model: no I/O, no player calls. The caller plays what `advance`/`previous` return,
//! preloads `peek_next`, prefetches `upcoming`, and asks the core for autoplay via
//! `autoplay_request` → `append_autoplay`.
//!
//! Every entry has a [`Uid`], stable while it's in the queue (Spotify Connect refers to queue
//! entries by uid: skip to, reorder, remove).

use std::collections::{HashMap, HashSet, VecDeque};

use rand::Rng;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::models::{ContextInfo, ContextRef, Track};

/// Autoplay is fetched when at most this many context tracks are left (Fastify: 1).
pub const AUTOPLAY_WHEN_LEFT: usize = 1;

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

/// Stable id of one queue entry, unique per process (random base, then counting).
pub type Uid = u64;

/// One queue entry, for views that need its identity (Connect state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item<'a> {
    pub track: &'a Track,
    pub uid: Uid,
    pub origin: Origin,
}

/// Where an upcoming entry is: hand-queued index, or offset into `upcoming_context`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upcoming {
    Queued(usize),
    Context(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    uid: Uid,
    track: Track,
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
    /// Uid per `tracks` entry.
    uids: Vec<Uid>,
    autoplay_from: usize,
    /// Play order: indices into `tracks`.
    order: Vec<usize>,
    /// Index into `order` of the current (or, while a queued track plays, last) context track.
    pos: Option<usize>,
    /// Hand-queued, next first.
    user: VecDeque<Entry>,
    /// The current track is a hand-queued one (taken from `user`).
    playing_queued: Option<Entry>,
    shuffle: bool,
    repeat: Repeat,
    /// Autoplay key that returned nothing: don't ask again.
    autoplay_exhausted: Option<String>,
    /// Last uid handed out.
    last_uid: Uid,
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
        // Random base: uids from an earlier run (still in other clients' views) never match.
        Self { last_uid: rand::rng().random::<u64>() >> 16, ..Self::default() }
    }

    fn new_uid(&mut self) -> Uid {
        self.last_uid = self.last_uid.wrapping_add(1);
        self.last_uid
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
        self.user.iter().map(|e| &e.track)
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
        self.uids = (0..n).map(|_| self.new_uid()).collect();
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

    /// Index of the playing track in the context's tracks; None while a hand-queued or
    /// autoplay track plays.
    pub fn current_context_index(&self) -> Option<usize> {
        if self.playing_queued.is_some() {
            return None;
        }
        self.current_index().filter(|&i| i < self.autoplay_from)
    }

    pub fn current(&self) -> Option<&Track> {
        self.playing_queued.as_ref().map(|e| &e.track).or_else(|| self.current_index().map(|i| &self.tracks[i]))
    }

    pub fn current_item(&self) -> Option<Item<'_>> {
        if let Some(e) = &self.playing_queued {
            return Some(Item { track: &e.track, uid: e.uid, origin: Origin::Queued });
        }
        self.current_index().map(|i| self.item(i))
    }

    fn item(&self, i: usize) -> Item<'_> {
        Item { track: &self.tracks[i], uid: self.uids[i], origin: self.origin_of(i) }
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
            Step::Queued => self.user.front().map(|e| &e.track),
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

    /// Go back one track. At the start: the first track again.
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
        self.user.iter().map(|e| &e.track).chain(self.order[ctx.min(self.order.len())..].iter().map(|&i| &self.tracks[i])).take(n).collect()
    }

    /// How many entries [`Self::upcoming`] would list without a limit.
    pub fn upcoming_len(&self) -> usize {
        self.user.len() + self.order.len() - self.context_from()
    }

    /// [`Self::upcoming`] with uids and origins.
    pub fn upcoming_items(&self, n: usize) -> Vec<Item<'_>> {
        let queued = self.user.iter().map(|e| Item { track: &e.track, uid: e.uid, origin: Origin::Queued });
        queued.chain(self.order[self.context_from()..].iter().map(|&i| self.item(i))).take(n).collect()
    }

    /// Played context entries before the current one, oldest first, at most `n` (hand-queued
    /// tracks that played are gone).
    pub fn played_items(&self, n: usize) -> Vec<Item<'_>> {
        let Some(pos) = self.pos else { return Vec::new() };
        // While a queued track plays, the context track at `pos` already played.
        let end = if self.playing_queued.is_some() { pos + 1 } else { pos }.min(self.order.len());
        self.order[end.saturating_sub(n)..end].iter().map(|&i| self.item(i)).collect()
    }

    /// Index into `order` of the first upcoming context entry.
    fn context_from(&self) -> usize {
        self.pos.map(|p| p + 1).unwrap_or(self.order.len()).min(self.order.len())
    }

    /// An upcoming entry by uid, else the first upcoming one with `track_id`.
    pub fn find_upcoming(&self, uid: Option<Uid>, track_id: &str) -> Option<Upcoming> {
        let ctx = &self.order[self.context_from()..];
        let by = |f: &dyn Fn(Uid, &Track) -> bool| {
            self.user
                .iter()
                .position(|e| f(e.uid, &e.track))
                .map(Upcoming::Queued)
                .or_else(|| ctx.iter().position(|&i| f(self.uids[i], &self.tracks[i])).map(Upcoming::Context))
        };
        uid.and_then(|u| by(&|x, _| x == u)).or_else(|| by(&|_, t| t.id == track_id))
    }

    /// Another client edited the upcoming list it saw (the first `window` entries of
    /// `upcoming_items`): window entries missing from `wanted` are removed, the rest follow its
    /// order (hand-queued stay before the context). Entries past the window are kept. Returns
    /// how many were removed.
    pub fn set_upcoming(&mut self, wanted: &[Uid], window: usize) -> usize {
        let seen: HashSet<Uid> = self.upcoming_items(window).iter().map(|i| i.uid).collect();
        let rank: HashMap<Uid, usize> = wanted.iter().enumerate().map(|(i, &u)| (u, i)).collect();
        let before = self.user.len() + self.order.len();
        let (mut win, rest): (Vec<Entry>, Vec<Entry>) = self.user.drain(..).partition(|e| seen.contains(&e.uid));
        win.retain(|e| rank.contains_key(&e.uid));
        win.sort_by_key(|e| rank[&e.uid]);
        self.user = win.into_iter().chain(rest).collect();
        // The context part of the window is a prefix of the upcoming context entries.
        let from = self.context_from();
        let k = self.order[from..].iter().take_while(|&&i| seen.contains(&self.uids[i])).count();
        let mut seg: Vec<usize> = self.order[from..from + k].iter().copied().filter(|&i| rank.contains_key(&self.uids[i])).collect();
        seg.sort_by_key(|&i| rank[&self.uids[i]]);
        self.order.splice(from..from + k, seg);
        let removed = before - (self.user.len() + self.order.len());
        debug!("queue: upcoming set ({} wanted, {removed} removed)", wanted.len());
        removed
    }

    /// Fill stub entries (id only, empty title) with their metadata. Returns how many.
    pub fn fill_stubs(&mut self, by_id: &HashMap<String, Track>) -> usize {
        let queued = self.user.iter_mut().chain(self.playing_queued.as_mut()).map(|e| &mut e.track);
        let mut n = 0;
        for t in self.tracks.iter_mut().chain(queued) {
            if t.is_stub()
                && let Some(full) = by_id.get(&t.id)
            {
                *t = full.clone();
                n += 1;
            }
        }
        n
    }

    /// Remove stub entries with these ids (unavailable tracks), except the current one.
    /// Returns how many.
    pub fn drop_stubs(&mut self, ids: &HashSet<String>) -> usize {
        let cur = self.current_index().filter(|_| self.playing_queued.is_none());
        let gone = |t: &Track| t.is_stub() && ids.contains(&t.id);
        let before = self.user.len() + self.tracks.len();
        self.user.retain(|e| !gone(&e.track));
        let keep: Vec<bool> = self.tracks.iter().enumerate().map(|(i, t)| Some(i) == cur || !gone(t)).collect();
        if keep.contains(&false) {
            // Old index -> new index for the kept ones.
            let mut map = vec![None; keep.len()];
            let mut next = 0;
            for (i, &k) in keep.iter().enumerate() {
                if k {
                    map[i] = Some(next);
                    next += 1;
                }
            }
            if let Some(p) = self.pos {
                self.pos = Some(self.order[..p].iter().filter(|&&i| keep[i]).count());
            }
            self.order = self.order.iter().filter_map(|&i| map[i]).collect();
            self.autoplay_from = keep[..self.autoplay_from].iter().filter(|&&k| k).count();
            let mut it = keep.iter();
            self.tracks.retain(|_| *it.next().expect("same length"));
            let mut it = keep.iter();
            self.uids.retain(|_| *it.next().expect("same length"));
        }
        before - (self.user.len() + self.tracks.len())
    }

    /// Upcoming context tracks with their origin (TUI queue view).
    pub fn upcoming_context(&self) -> Vec<(&Track, Origin)> {
        let from = self.pos.map(|p| p + 1).unwrap_or(self.order.len()).min(self.order.len());
        self.order[from..].iter().map(|&i| (&self.tracks[i], self.origin_of(i))).collect()
    }

    pub fn add_to_queue(&mut self, track: Track) -> Uid {
        debug!("queue: +{} (hand-queued, {} waiting)", track.id, self.user.len() + 1);
        let uid = self.new_uid();
        self.user.push_back(Entry { uid, track });
        uid
    }

    pub fn remove_queued(&mut self, index: usize) -> Option<Track> {
        self.user.remove(index).map(|e| e.track)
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
        for _ in start..self.tracks.len() {
            let uid = self.new_uid();
            self.uids.push(uid);
        }
        self.order.extend(start..self.tracks.len());
        true
    }

    /// Internal invariants hold (a deserialised queue from disk: no panics later on bad indices).
    pub fn validate(&self) -> Result<(), String> {
        let n = self.tracks.len();
        if self.uids.len() != n {
            return Err(format!("{} uids for {n} tracks", self.uids.len()));
        }
        if self.autoplay_from > n {
            return Err(format!("autoplay from {} beyond {n} tracks", self.autoplay_from));
        }
        let mut seen = vec![false; n];
        for &i in &self.order {
            if i >= n || std::mem::replace(&mut seen[i], true) {
                return Err(format!("play order entry {i} out of range or repeated"));
            }
        }
        if self.order.len() != n {
            return Err(format!("play order has {} of {n} tracks", self.order.len()));
        }
        if self.pos.is_some_and(|p| p >= n) {
            return Err(format!("position {:?} beyond {n} tracks", self.pos));
        }
        Ok(())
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
    fn current_context_index_skips_queued_and_autoplay() {
        let mut q = Queue::new();
        assert_eq!(q.current_context_index(), None);
        q.set_context(album(), tracks(&["a", "b", "a"]), Some(2), false);
        assert_eq!(q.current_context_index(), Some(2));
        q.add_to_queue(t("x"));
        q.advance(Advance::User);
        assert_eq!(q.current_context_index(), None, "hand-queued track playing");
        let req = q.autoplay_request(None).unwrap();
        assert!(q.append_autoplay(&req.key, vec![t("r1")]));
        assert_eq!(id(q.advance(Advance::User)), Some("r1".into()));
        assert_eq!(q.current_context_index(), None, "autoplay track playing");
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
    fn uids_are_stable_and_distinct() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "a", "b"]), Some(0), false);
        let x = q.add_to_queue(t("x"));
        let up: Vec<Uid> = q.upcoming_items(10).iter().map(|i| i.uid).collect();
        assert_eq!(up[0], x);
        let all: HashSet<Uid> = up.iter().copied().chain(q.current_item().map(|i| i.uid)).collect();
        assert_eq!(all.len(), 4);
        q.advance(Advance::User);
        assert_eq!(q.current_item().unwrap().uid, x);
        assert_eq!(q.current_item().unwrap().origin, Origin::Queued);
        q.advance(Advance::User);
        assert_eq!(q.current_item().unwrap().uid, up[1]);
        assert_eq!(q.played_items(10).len(), 1);
    }

    #[test]
    fn stubs_fill_and_unavailable_ones_drop() {
        let mut q = Queue::new();
        let mut ts = tracks(&["a", "b", "c", "d"]);
        for t in &mut ts[1..] {
            t.title.clear();
        }
        q.set_context(album(), ts, Some(2), false);
        let cur = q.current_item().unwrap().uid;
        let d_uid = q.upcoming_items(1)[0].uid;
        let by_id: HashMap<String, Track> = [("d".to_string(), t("d"))].into();
        assert_eq!(q.fill_stubs(&by_id), 1);
        // b and c are unavailable; c plays, so it stays.
        assert_eq!(q.drop_stubs(&["b".to_string(), "c".to_string()].into()), 1);
        assert_eq!(q.current_item().unwrap().uid, cur);
        assert_eq!(q.current().unwrap().id, "c");
        let up = q.upcoming_items(5);
        assert_eq!((up[0].track.id.as_str(), up[0].uid, up[0].track.title.as_str()), ("d", d_uid, "d"));
        assert_eq!(q.played_items(5).iter().map(|i| i.track.id.as_str()).collect::<Vec<_>>(), ["a"]);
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

    fn items(q: &Queue) -> Vec<(String, Uid, Origin)> {
        q.current_item().into_iter().chain(q.upcoming_items(100)).map(|i| (i.track.id.clone(), i.uid, i.origin)).collect()
    }

    #[test]
    fn serde_roundtrip_keeps_order_uids_and_modes() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(1), true);
        q.advance(Advance::User);
        let req = q.autoplay_request(None).expect("one context track left: autoplay due");
        assert!(q.append_autoplay(&req.key, vec![t("r")]));
        q.set_repeat(Repeat::Track);
        q.add_to_queue(t("q1"));
        q.add_to_queue(t("q2"));
        q.advance(Advance::User);
        assert_eq!(q.current_origin(), Some(Origin::Queued));
        assert!(items(&q).iter().any(|i| i.2 == Origin::Autoplay));
        let json = serde_json::to_string(&q).unwrap();
        let mut back: Queue = serde_json::from_str(&json).unwrap();
        back.validate().unwrap();
        assert_eq!(items(&back), items(&q));
        assert_eq!(back.upcoming_len(), items(&q).len() - 1);
        assert_eq!(id(back.current().cloned()), Some("q1".into()));
        assert_eq!(back.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["q2"]);
        assert!(back.shuffle());
        assert_eq!(back.repeat(), Repeat::Track);
        assert_eq!(back.context().map(|c| c.context.key()), q.context().map(|c| c.context.key()));
        // New entries never reuse a restored uid.
        let max = items(&back).iter().map(|i| i.1).max().unwrap();
        assert!(back.add_to_queue(t("q3")) > max);
        // Playback continues the same way.
        assert_eq!(id(back.advance(Advance::User)), id(q.advance(Advance::User)));
    }

    #[test]
    fn validate_rejects_broken_queues() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.validate().unwrap();
        let mut bad = q.clone();
        bad.order = vec![0, 0, 1];
        assert!(bad.validate().is_err());
        let mut bad = q.clone();
        bad.uids.pop();
        assert!(bad.validate().is_err());
        let mut bad = q.clone();
        bad.pos = Some(3);
        assert!(bad.validate().is_err());
        let mut bad = q;
        bad.order.push(3);
        assert!(bad.validate().is_err());
        Queue::new().validate().unwrap();
    }
}
