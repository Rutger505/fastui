//! Glue between queue, player, prefetcher and the service: what the TUI (and `fastui play`)
//! drive. One owner (a single task) calls the methods and `recv()` in its loop.
//!
//! - Every track start: history entry, preload of the next track (gapless), prefetch of the
//!   next [`PREFETCH_AHEAD`] into the audio cache, autoplay check.
//! - End of track: the queue advances (repeat honoured); a gapless take-over only moves the queue.

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::history::ShuffleStore;
use crate::models::{ContextInfo, Track};
use crate::player::{PlayRequest, Player, PlayerEvent, Prefetcher};
use crate::queue::{Advance, PREVIOUS_RESTARTS_AFTER_MS, Queue, Repeat, Upcoming};
use crate::spotify::Spotify;

/// Tracks downloaded ahead into the audio cache (Fastify: 3).
pub const PREFETCH_AHEAD: usize = 3;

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
    /// Consecutive track failures; stop skipping after [`MAX_ERRORS_IN_ROW`] (network down).
    errors_in_row: u32,
}

const MAX_ERRORS_IN_ROW: u32 = 3;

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
            errors_in_row: 0,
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
            self.spotify.played.record(c);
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
                self.player.stop(source);
            }
        }
    }

    /// Restart when the track played longer than 3 s, else the previous track.
    pub fn previous(&mut self, position_ms: u64, source: &'static str) {
        if position_ms > PREVIOUS_RESTARTS_AFTER_MS {
            self.player.seek(0, source);
            return;
        }
        if self.queue.previous().is_some() {
            self.start_current(source);
        }
    }

    /// Start the current queue track again from 0 (play pressed after the queue stopped).
    pub fn replay_current(&mut self, source: &'static str) -> bool {
        if self.queue.current().is_none() {
            return false;
        }
        self.start_current(source);
        true
    }

    /// Jump to an upcoming context track (index into `Queue::upcoming_context`).
    pub fn skip_to_context(&mut self, offset: usize, source: &'static str) {
        if self.queue.skip_to_context(offset).is_some() {
            info!("skip to upcoming track {offset} ({source})");
            self.start_current(source);
        }
    }

    /// Play hand-queued track `index` now; the ones before it are dropped (like Spotify).
    pub fn play_queued(&mut self, index: usize, source: &'static str) {
        if index >= self.queue.user_queue().count() {
            return;
        }
        for _ in 0..index {
            self.queue.remove_queued(0);
        }
        info!("play queued track {index} ({source})");
        self.next(source);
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

    pub fn toggle_shuffle(&mut self) {
        self.set_shuffle(!self.queue.shuffle());
    }

    pub fn set_shuffle(&mut self, on: bool) {
        if self.queue.shuffle() == on {
            debug!("shuffle already {}", if on { "on" } else { "off" });
            return;
        }
        self.queue.set_shuffle(on);
        if let Some(c) = self.queue.context() {
            self.shuffle.set(&c.context.key(), on);
        }
        info!("shuffle {}", if on { "on" } else { "off" });
        self.after_change();
    }

    pub fn cycle_repeat(&mut self) -> Repeat {
        let r = self.queue.repeat().cycle();
        self.set_repeat(r);
        r
    }

    pub fn set_repeat(&mut self, r: Repeat) {
        self.queue.set_repeat(r);
        info!("repeat {r:?}");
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
        let Some(t) = self.queue.current().cloned() else {
            debug!("nothing to play");
            return;
        };
        self.queue_ended = false;
        self.stopped = false;
        let mut req = self.request_for(&t, source, self.queue.album_gain());
        req.start_ms = start_ms;
        req.paused = paused;
        self.player.play(req);
        self.record(&t);
        self.after_change();
    }

    fn record(&self, t: &Track) {
        if t.is_stub() {
            debug!("history: {} not recorded, metadata still missing", t.id);
        } else {
            self.spotify.history.record(t);
        }
    }

    /// Preload the next track, prefetch upcoming ones, fetch autoplay when due.
    fn after_change(&mut self) {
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
                }
            },
            PlayerEvent::Playing { .. } => self.errors_in_row = 0,
            PlayerEvent::Error { track_id, message } => {
                self.errors_in_row += 1;
                if self.errors_in_row >= MAX_ERRORS_IN_ROW {
                    warn!("{track_id} failed ({message}); {} failures in a row, stopping", self.errors_in_row);
                    self.stopped = true;
                } else if self.queue.current().is_some_and(|t| &t.id == track_id) {
                    warn!("{track_id} failed ({message}), skipping to the next track");
                    self.next("skip after error");
                }
            }
            _ => {}
        }
    }
}
