//! Glue between queue, player, prefetcher and the service: what the TUI (and `fastui play`)
//! drive. One owner (a single task) calls the methods and `recv()` in its loop.
//!
//! - Every track start: history entry, preload of the next track (gapless), prefetch of the
//!   next [`PREFETCH_AHEAD`] into the audio cache, autoplay check.
//! - End of track: the queue advances (repeat honoured); a gapless take-over only moves the queue.
//! - A track started paused (restored queue, paused Connect load) that fails to load stays
//!   current and stopped: never surprise audio; play retries it at the same position.

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::history::ShuffleStore;
use crate::models::{ContextInfo, Track};
use crate::player::{PlayRequest, PlayState, Player, PlayerEvent, Prefetcher, Status};
use crate::queue::{Advance, Queue, Repeat, Upcoming};
use crate::rules::{ErrorAction, playback_error};
use crate::resume::Persist;
use crate::spotify::Spotify;

/// Tracks downloaded ahead into the audio cache (Fastify: 3).
pub const PREFETCH_AHEAD: usize = 3;

/// The last track start asked of the player.
struct Start {
    track_id: String,
    ms: u64,
    /// Started paused and hasn't played since.
    paused: bool,
}

enum Internal {
    Autoplay { key: String, result: anyhow::Result<Vec<Track>> },
}

pub struct Controller {
    spotify: Arc<Spotify>,
    player: Player,
    events: mpsc::UnboundedReceiver<PlayerEvent>,
    prefetcher: Prefetcher,
    shuffle: ShuffleStore,
    pub queue: Queue,
    internal_tx: mpsc::UnboundedSender<Internal>,
    internal_rx: mpsc::UnboundedReceiver<Internal>,
    autoplay_in_flight: Option<String>,
    /// The queue ran out and playback stopped: an autoplay result restarts it.
    queue_ended: bool,
    /// Playback was stopped on purpose (queue ended, too many errors): the player being stopped
    /// isn't a track change in flight.
    stopped: bool,
    /// Transient track failures in a row (the core's `playback_error` stops at its maximum).
    transient_errors: u32,
    /// Stopped by `playback_error`: the network is likely down, not the user's choice.
    stopped_by_errors: bool,
    start: Option<Start>,
    /// A paused start of the current track failed at this position: play retries it there.
    failed_start_ms: Option<u64>,
    /// Queue or current track changed since the last [`Self::take_dirty`] (resume saves).
    dirty: bool,
}

impl Controller {
    pub fn new(
        spotify: Arc<Spotify>,
        player: Player,
        events: mpsc::UnboundedReceiver<PlayerEvent>,
        shuffle: ShuffleStore,
    ) -> Self {
        let prefetcher = Prefetcher::new(spotify.core().clone());
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            spotify,
            player,
            events,
            prefetcher,
            shuffle,
            queue: Queue::new(),
            internal_tx,
            internal_rx,
            autoplay_in_flight: None,
            queue_ended: false,
            stopped: false,
            transient_errors: 0,
            stopped_by_errors: false,
            start: None,
            failed_start_ms: None,
            dirty: false,
        }
    }

    /// Put back a saved queue (startup): its current track paused at `position_ms`, nothing
    /// recorded to history again (it was when it first played). Uids stay as saved.
    pub fn restore(&mut self, queue: Queue, position_ms: u64) {
        let Some(t) = queue.current().cloned() else {
            debug!("restore: saved queue has no current track");
            return;
        };
        info!(
            "restore {} ({}) at {position_ms} ms, paused: context {}, {} upcoming, {} queued, shuffle {}, repeat {:?}",
            t.id,
            t.title,
            queue.context().map(|c| c.context.key()).unwrap_or_else(|| "-".into()),
            queue.upcoming_len(),
            queue.user_queue().count(),
            queue.shuffle(),
            queue.repeat()
        );
        self.queue = queue;
        self.autoplay_in_flight = None;
        self.start_at("restore", position_ms, true, false);
        // That's the state on disk already.
        self.dirty = false;
    }

    /// The current track was asked to start paused and hasn't played yet (restored queue,
    /// paused Connect load): loading it isn't playing.
    pub fn starting_paused(&self) -> bool {
        let cur = self.queue.current().map(|t| t.id.as_str());
        self.start.as_ref().is_some_and(|s| s.paused && Some(s.track_id.as_str()) == cur)
    }

    /// Whether the queue/current track changed since the last call (resets it).
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// What the resume file should hold now.
    pub fn persist(&self) -> Persist<'_> {
        if self.queue.current().is_none() {
            return Persist::Clear;
        }
        if self.failed_start_ms.is_some() {
            return Persist::Save(&self.queue);
        }
        if self.stopped {
            if self.stopped_by_errors {
                return Persist::Keep("stopped after errors");
            }
            return Persist::Clear;
        }
        Persist::Save(&self.queue)
    }

    /// Position in the current track to save: the player's (`live_ms`) once it reports on the
    /// current track, else where it was asked to start.
    pub fn resume_position(&self, status: &Status, live_ms: u64) -> u64 {
        let Some(cur) = self.queue.current() else { return 0 };
        if let Some(ms) = self.failed_start_ms {
            return ms;
        }
        if status.track_id.as_deref() == Some(cur.id.as_str()) && matches!(status.state, PlayState::Playing | PlayState::Paused) {
            return live_ms;
        }
        match &self.start {
            Some(s) if s.track_id == cur.id => s.ms,
            _ => 0,
        }
    }

    pub fn player(&self) -> &Player {
        &self.player
    }

    /// Nothing plays and nothing is about to (queue ended, stopped after errors).
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Replace the queue from another device (Spotify Connect play/transfer): `tracks` as
    /// `context`, `queued` hand-queued after the start track, at `start_ms`, maybe paused.
    /// shuffle/repeat None keep the current mode (shuffle: the context's remembered one).
    #[allow(clippy::too_many_arguments)]
    pub fn load(
        &mut self,
        context: Option<ContextInfo>,
        tracks: Vec<Track>,
        queued: Vec<Track>,
        start: Option<usize>,
        shuffle: Option<bool>,
        repeat: Option<Repeat>,
        start_ms: u64,
        paused: bool,
        source: &'static str,
    ) {
        let key = context.as_ref().map(|c| c.context.key());
        let shuffle = shuffle.unwrap_or_else(|| key.as_ref().map_or(self.queue.shuffle(), |k| self.shuffle.get(k)));
        if let Some(k) = &key {
            self.shuffle.set(k, shuffle);
        }
        info!(
            "load {} ({} tracks, {} queued) from {start:?} at {start_ms} ms, {}, shuffle {shuffle} ({source})",
            key.as_deref().unwrap_or("-"),
            tracks.len(),
            queued.len(),
            if paused { "paused" } else { "playing" }
        );
        self.autoplay_in_flight = None;
        self.queue.clear_queued();
        self.queue.set_context(context, tracks, start, shuffle);
        for t in queued {
            self.queue.add_to_queue(t);
        }
        if let Some(r) = repeat {
            self.queue.set_repeat(r);
        }
        self.start_current_at(source, start_ms, paused);
    }

    /// Jump to an upcoming entry, like picking it in the Queue tab.
    pub fn skip_to(&mut self, to: Upcoming, source: &'static str) {
        match to {
            Upcoming::Queued(i) => self.play_queued(i, source),
            Upcoming::Context(i) => self.skip_to_context(i, source),
        }
    }

    /// The queue was edited directly (`queue` is public): preload/prefetch/autoplay again.
    pub fn queue_changed(&mut self) {
        self.after_change();
    }

    /// Play `tracks` as `context` from `start` (None: the whole context, random start when
    /// shuffling), in the context's remembered shuffle mode.
    pub fn play_context(&mut self, context: Option<ContextInfo>, tracks: Vec<Track>, start: Option<usize>, source: &'static str) {
        let shuffle = context.as_ref().is_some_and(|c| self.shuffle.get(&c.context.key()));
        if let Some(c) = &context {
            info!("play context {} ({} tracks) from {start:?} ({source})", c.context.key(), tracks.len());
            self.spotify.played.record_now(c);
        }
        self.autoplay_in_flight = None;
        self.queue.set_context(context, tracks, start, shuffle);
        self.start_current(source);
    }

    pub fn next(&mut self, source: &'static str) {
        match self.queue.advance(Advance::User) {
            Some(_) => self.start_current(source),
            None => {
                info!("next ({source}): end of the queue, stopping");
                self.stopped = true;
                self.dirty = true;
                self.player.stop(source);
            }
        }
    }

    /// The previous track, however long the current one played (first track: from the start).
    pub fn previous(&mut self, source: &'static str) {
        if self.queue.previous().is_some() {
            self.start_current(source);
        }
    }

    /// Start the current queue track again from 0 (play pressed after the queue stopped), or
    /// where its failed paused start was.
    pub fn replay_current(&mut self, source: &'static str) -> bool {
        if self.queue.current().is_none() {
            return false;
        }
        let ms = self.failed_start_ms.unwrap_or(0);
        self.start_at(source, ms, false, true);
        true
    }

    /// Jump to an upcoming context track (index into `Queue::upcoming_context`).
    pub fn skip_to_context(&mut self, offset: usize, source: &'static str) {
        if self.queue.skip_to_context(offset).is_some() {
            info!("skip to upcoming track {offset} ({source})");
            self.start_current(source);
        }
    }

    /// Play hand-queued track `index` now; everything before it goes into the history.
    pub fn play_queued(&mut self, index: usize, source: &'static str) {
        if self.queue.skip_to_queued(index).is_some() {
            info!("play queued track {index} ({source})");
            self.start_current(source);
        }
    }

    pub fn remove_queued(&mut self, index: usize) {
        if let Some(t) = self.queue.remove_queued(index) {
            info!("removed {} from the queue", t.id);
            self.after_change();
        }
    }

    pub fn add_to_queue(&mut self, track: Track) {
        info!("add to queue {}", track.id);
        self.queue.add_to_queue(track);
        self.after_change();
    }

    pub fn toggle_shuffle(&mut self, source: &'static str) {
        self.set_shuffle(!self.queue.shuffle(), source);
    }

    pub fn set_shuffle(&mut self, on: bool, source: &'static str) {
        if self.queue.shuffle() == on {
            debug!("shuffle already {} ({source})", if on { "on" } else { "off" });
            return;
        }
        self.queue.set_shuffle(on);
        if let Some(c) = self.queue.context() {
            self.shuffle.set(&c.context.key(), on);
        }
        info!("shuffle {} ({source})", if on { "on" } else { "off" });
        self.after_change();
    }

    pub fn cycle_repeat(&mut self, source: &'static str) -> Repeat {
        let r = self.queue.repeat().cycle();
        self.set_repeat(r, source);
        r
    }

    pub fn set_repeat(&mut self, r: Repeat, source: &'static str) {
        self.queue.set_repeat(r);
        info!("repeat {r:?} ({source})");
        self.after_change();
    }

    fn request_for(&self, t: &Track, source: &'static str, album_gain: bool) -> PlayRequest {
        PlayRequest {
            track_id: t.id.clone(),
            duration_ms: (t.duration_ms > 0).then_some(t.duration_ms),
            album_gain,
            start_ms: 0,
            paused: false,
            source,
        }
    }

    fn start_current(&mut self, source: &'static str) {
        self.start_current_at(source, 0, false);
    }

    fn start_current_at(&mut self, source: &'static str, start_ms: u64, paused: bool) {
        self.start_at(source, start_ms, paused, true);
    }

    /// `record`: add it to history (not for a restored track: it was when it first played).
    fn start_at(&mut self, source: &'static str, start_ms: u64, paused: bool, record: bool) {
        let Some(t) = self.queue.current().cloned() else {
            debug!("nothing to play");
            return;
        };
        self.queue_ended = false;
        self.stopped = false;
        self.stopped_by_errors = false;
        self.failed_start_ms = None;
        self.start = Some(Start { track_id: t.id.clone(), ms: start_ms, paused });
        let mut req = self.request_for(&t, source, self.queue.album_gain());
        req.start_ms = start_ms;
        req.paused = paused;
        self.player.play(req);
        if record {
            self.record(&t);
        }
        self.after_change();
    }

    fn record(&self, t: &Track) {
        if t.is_stub() {
            debug!("history: {} not recorded, metadata still missing", t.id);
        } else {
            self.spotify.history.record(t.clone());
        }
    }

    /// Preload the next track, prefetch upcoming ones, fetch autoplay when due.
    fn after_change(&mut self) {
        self.dirty = true;
        let next = self.queue.peek_next().cloned();
        if let Some(n) = &next {
            let req = self.request_for(n, "end of track", self.queue.next_album_gain());
            self.player.preload(req);
        }
        // The preloaded track downloads through its own open stream already; prefetching it
        // too would only race it.
        let ids: Vec<String> = self
            .queue
            .upcoming(PREFETCH_AHEAD + 1)
            .into_iter()
            .map(|t| t.id.clone())
            .filter(|id| next.as_ref().is_none_or(|n| &n.id != id))
            .take(PREFETCH_AHEAD)
            .collect();
        self.prefetcher.prefetch(&ids);
        self.maybe_autoplay();
    }

    fn maybe_autoplay(&mut self) {
        let user = self.spotify.cached_username();
        let Some(req) = self.queue.autoplay_request(user.as_deref()) else { return };
        if self.autoplay_in_flight.as_deref() == Some(&req.key) {
            return;
        }
        self.autoplay_in_flight = Some(req.key.clone());
        let (sp, tx) = (self.spotify.clone(), self.internal_tx.clone());
        tokio::spawn(async move {
            let result = sp.autoplay(&req).await;
            let _ = tx.send(Internal::Autoplay { key: req.key, result });
        });
    }

    /// Next player event, after the controller handled it (queue moves on end of track,
    /// autoplay results land in the queue). None when the player is gone.
    pub async fn recv(&mut self) -> Option<PlayerEvent> {
        loop {
            tokio::select! {
                ev = self.events.recv() => {
                    let ev = ev?;
                    self.on_event(&ev);
                    return Some(ev);
                }
                Some(msg) = self.internal_rx.recv() => self.on_internal(msg),
            }
        }
    }

    fn on_internal(&mut self, msg: Internal) {
        match msg {
            Internal::Autoplay { key, result } => {
                if self.autoplay_in_flight.as_deref() == Some(&key) {
                    self.autoplay_in_flight = None;
                }
                match result {
                    Ok(tracks) => {
                        let had_next = self.queue.peek_next().is_some();
                        if !self.queue.append_autoplay(&key, tracks) {
                            return;
                        }
                        if self.queue_ended {
                            if self.queue.advance(Advance::EndOfTrack).is_some() {
                                info!("autoplay continues after the queue ended");
                                self.start_current("autoplay");
                            }
                        } else if !had_next {
                            self.after_change();
                        }
                    }
                    Err(e) => warn!("autoplay failed: {e:#}"),
                }
            }
        }
    }

    fn on_event(&mut self, ev: &PlayerEvent) {
        match ev {
            PlayerEvent::EndOfTrack { track_id, next: Some(next) } => {
                let moved = self.queue.advance(Advance::EndOfTrack);
                match moved {
                    Some(t) if &t.id == next => {
                        self.record(&t);
                        self.after_change();
                    }
                    // Queue changed after the preload: play what the queue says.
                    _ => {
                        debug!("gapless {next} after {track_id} doesn't match the queue, restarting");
                        self.start_current("end of track");
                    }
                }
            }
            PlayerEvent::EndOfTrack { track_id, next: None } => match self.queue.advance(Advance::EndOfTrack) {
                Some(_) => self.start_current("end of track"),
                None => {
                    info!("queue ended after {track_id}");
                    self.queue_ended = true;
                    self.stopped = true;
                    self.dirty = true;
                }
            },
            PlayerEvent::Playing { track_id, .. } => {
                if self.transient_errors > 0 {
                    debug!("{track_id} plays: transient error count reset");
                    self.transient_errors = 0;
                }
                if let Some(s) = self.start.as_mut().filter(|s| &s.track_id == track_id) {
                    s.paused = false;
                }
            }
            PlayerEvent::Error { track_id, message, kind } => {
                let current = self.queue.current().is_some_and(|t| &t.id == track_id);
                let paused_start = self.start.as_ref().filter(|s| s.paused && &s.track_id == track_id).map(|s| s.ms);
                if !current {
                    debug!("{track_id} failed ({message}) but the queue moved on: ignored");
                } else if let Some(ms) = paused_start {
                    // Skipping on would start the next track playing: no surprise audio.
                    warn!("{track_id} failed while starting paused ({message}); staying on it, stopped (play retries at {ms} ms)");
                    self.stopped = true;
                    self.failed_start_ms = Some(ms);
                    self.dirty = true;
                } else {
                    let decision = playback_error(*kind, self.transient_errors);
                    self.transient_errors = decision.transient_in_row;
                    match decision.action {
                        ErrorAction::Skip => {
                            warn!("{track_id} failed ({kind:?}: {message}), skipping to the next track");
                            self.next("skip after error");
                        }
                        ErrorAction::Stop => {
                            warn!("{track_id} failed ({kind:?}: {message}); {} transient failures in a row, stopping", self.transient_errors);
                            self.stopped = true;
                            self.stopped_by_errors = true;
                            self.dirty = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use crate::player::{PlayerOptions, SinkKind};
    use crate::rules::PlaybackErrorKind;

    fn t(id: &str) -> Track {
        Track { id: id.into(), title: id.into(), artists: "A".into(), album: "B".into(), album_id: None, image_url: None, duration_ms: 200_000, artist_refs: vec![] }
    }

    fn controller(dir: &std::path::Path) -> Controller {
        let paths = Paths { config_dir: dir.join("config"), data_dir: dir.join("data"), cache_dir: dir.join("cache"), state_dir: dir.join("state") };
        paths.create_all().unwrap();
        let sp = Arc::new(Spotify::new(crate::spotify::open_core(&paths, 64).unwrap(), &paths).unwrap());
        let opts = PlayerOptions { sink: SinkKind::Null, normalisation: None, volume: 50 };
        let (player, events) = Player::start(sp.core().clone(), opts).unwrap();
        let mut ctl = Controller::new(sp, player, events, ShuffleStore::load(dir.join("data/shuffle.json")));
        // Repeat keeps autoplay (network) out of these tests.
        ctl.set_repeat(Repeat::Context, "test");
        ctl
    }

    fn play(ctl: &mut Controller, ids: &[&str]) {
        ctl.play_context(Some(ContextInfo::liked()), ids.iter().map(|i| t(i)).collect(), Some(0), "test");
    }

    fn current(ctl: &Controller) -> String {
        ctl.queue.current().unwrap().id.clone()
    }

    fn fail(ctl: &mut Controller, kind: PlaybackErrorKind) {
        let ev = PlayerEvent::Error { track_id: current(ctl), message: "test".into(), kind };
        ctl.on_event(&ev);
    }

    #[tokio::test]
    async fn play_queued_puts_the_skipped_tracks_in_the_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctl = controller(dir.path());
        play(&mut ctl, &["a", "b"]);
        for id in ["x", "y", "z"] {
            ctl.add_to_queue(t(id));
        }
        ctl.play_queued(1, "test");
        assert_eq!(current(&ctl), "y");
        assert_eq!(ctl.queue.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["z"]);
        assert_eq!(ctl.queue.played_items(10).iter().map(|i| i.track.id.as_str()).collect::<Vec<_>>(), ["a", "x"]);
        ctl.previous("test");
        assert_eq!(current(&ctl), "x");
        ctl.play_queued(5, "test");
        assert_eq!(current(&ctl), "x", "out of range: nothing happens");
    }

    #[tokio::test]
    async fn unavailable_tracks_are_always_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctl = controller(dir.path());
        play(&mut ctl, &["a", "b", "c", "d", "e", "f"]);
        for want in ["b", "c", "d", "e", "f"] {
            fail(&mut ctl, PlaybackErrorKind::Unavailable);
            assert_eq!(current(&ctl), want);
            assert!(!ctl.is_stopped());
        }
    }

    #[tokio::test]
    async fn stops_after_three_transient_errors_in_a_row_until_a_track_plays() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctl = controller(dir.path());
        play(&mut ctl, &["a", "b", "c", "d", "e", "f"]);
        fail(&mut ctl, PlaybackErrorKind::Transient);
        fail(&mut ctl, PlaybackErrorKind::Transient);
        assert_eq!(current(&ctl), "c");
        ctl.on_event(&PlayerEvent::Playing { track_id: "c".into(), position_ms: 0, duration_ms: 200_000 });
        fail(&mut ctl, PlaybackErrorKind::Transient);
        fail(&mut ctl, PlaybackErrorKind::Unavailable);
        fail(&mut ctl, PlaybackErrorKind::Transient);
        assert_eq!(current(&ctl), "f");
        assert!(!ctl.is_stopped(), "count reset when c played; unavailable ones don't count");
        fail(&mut ctl, PlaybackErrorKind::Transient);
        assert_eq!(current(&ctl), "f", "third transient error in a row: stays on it");
        assert!(ctl.is_stopped());
        assert!(matches!(ctl.persist(), Persist::Keep(_)), "network down: keep the saved queue");
    }

    #[tokio::test]
    async fn errors_of_a_track_the_queue_left_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctl = controller(dir.path());
        play(&mut ctl, &["a", "b"]);
        ctl.on_event(&PlayerEvent::Error { track_id: "zz".into(), message: "test".into(), kind: PlaybackErrorKind::Transient });
        assert_eq!(current(&ctl), "a");
        assert_eq!(ctl.transient_errors, 0);
    }

    #[tokio::test]
    async fn gapless_takes_over_into_a_shuffled_repeat_round() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctl = controller(dir.path());
        play(&mut ctl, &["a", "b", "c", "d"]);
        ctl.set_shuffle(true, "test");
        let last = ctl.queue.upcoming_context().len() - 1;
        ctl.skip_to_context(last, "test");
        let ended = current(&ctl);
        let next = ctl.queue.peek_next().expect("first track of the next round").id.clone();
        ctl.on_event(&PlayerEvent::EndOfTrack { track_id: ended.clone(), next: Some(next.clone()) });
        assert_eq!(current(&ctl), next);
        assert_eq!(ctl.start.as_ref().unwrap().track_id, ended, "taken over gaplessly, not restarted");
        assert_eq!(ctl.queue.played_items(1)[0].track.id, ended);
    }
}
