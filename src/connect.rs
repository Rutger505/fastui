//! Spotify Connect receiver: while the TUI runs, fastui is a Connect device ("computer") other
//! clients list, play on and control.
//!
//! - The core's [`ConnectReceiver`] polls requests, replies, and decides when to publish and when
//!   to become or stop being the active device.
//! - Requests: every [`IncomingRequest`] goes to the event loop. [`Receiver::handle`] runs it on
//!   the [`Controller`], publishes the new state, then completes it.
//! - State: [`Receiver::sync`] after every event-loop turn builds the [`LocalPlayer`] from the
//!   queue and the player status. Player commands are async: right after a request an [`Intent`]
//!   (play state/position asked for) stands in for the status until the player gets there.
//! - Active device: `Deactivated` (another device took over) → pause.
//! - Queue entries go out with their queue uid (16 hex); SkipNext/SetQueue refer to
//!   them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use fastify_core::playback::receiver::{self, ConnectReceiver};
use fastify_core::playback::rules::{self, repeat_from_flags};
use fastify_core::{ConnectRequest, FastifyCore, IncomingRequest, LocalPlayer};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::controller::Controller;
use crate::models::{ContextInfo, Track};
use crate::player::{PlayState, Status};
use crate::queue::{Item, Queue, Repeat};

/// A remote's "previous" restarts the track when it played longer than this, like Spotify's
/// own clients. The `p` key always goes back.
const PREVIOUS_RESTARTS_AFTER_MS: u64 = 3_000;
/// Device type in other clients' pickers.
pub const DEVICE_TYPE: &str = "computer";
/// An intent stands in for the player status at most this long (slow track opens).
const INTENT_FOR: Duration = Duration::from_secs(10);
/// Our volume steps.
const VOLUME_MAX: u32 = 100;
const SOURCE: &str = "connect";
const SOURCE_TAKEOVER: &str = "connect: another device took over";

/// Hand requests to `deliver` until it says the event loop is gone.
fn spawn_requests(rx: Arc<ConnectReceiver>, deliver: impl Fn(IncomingRequest) -> bool + Send + 'static) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match rx.clone().next_request().await {
                Ok(req) => {
                    if !deliver(req) {
                        return debug!("connect: event loop gone, request polling stops");
                    }
                }
                Err(e) => {
                    crate::logupload::trigger_once(fastify_core::logupload::LogUploadReason::Connect, "connect requests");
                    return warn!("connect: request polling stopped: {e:#}");
                }
            }
        }
    })
}

/// What a request asked the player for, until its status shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Intent {
    pub playing: bool,
    pub position_ms: Option<u64>,
}

/// Everything the published state is built from.
pub struct Inputs<'a> {
    pub name: &'a str,
    pub queue: &'a Queue,
    /// `Controller::is_stopped`.
    pub stopped: bool,
    /// `Controller::starting_paused`: loading the current track isn't playing (restored queue,
    /// else Connect would activate and stop the device that does play).
    pub starting_paused: bool,
    pub status: &'a Status,
    /// Interpolated position (valid when `status` is about the current track).
    pub position_ms: u64,
    /// 0..=65535.
    pub volume: u32,
    pub intent: Option<Intent>,
    pub username: Option<&'a str>,
    /// Context uri of a Connect load fastui has no context for (radio, ...).
    pub extra_context_uri: Option<&'a str>,
    pub now_ms: u64,
}

/// The player as other devices should see it.
pub fn local_player(i: &Inputs) -> LocalPlayer {
    let q = i.queue;
    let cur = q.current_item();
    let (mut playing, buffering, mut position, duration) = match &cur {
        None => (false, false, 0, 0),
        Some(c) => {
            let same = i.status.track_id.as_deref() == Some(c.track.id.as_str());
            let duration = if same && i.status.duration_ms > 0 { i.status.duration_ms } else { c.track.duration_ms };
            let (playing, buffering, position) = if i.stopped {
                (false, false, 0)
            } else if same {
                match i.status.state {
                    PlayState::Playing => (true, false, i.position_ms),
                    PlayState::Paused => (false, false, i.position_ms),
                    PlayState::Loading => (!i.starting_paused, true, i.position_ms),
                    PlayState::Stopped => (!i.starting_paused, true, 0),
                }
            } else {
                // The player hasn't caught up with the queue yet: a track start in flight.
                (!i.starting_paused, true, 0)
            };
            (playing, buffering, position, duration)
        }
    };
    if cur.is_some()
        && !i.stopped
        && let Some(it) = i.intent
    {
        playing = it.playing;
        if let Some(p) = it.position_ms {
            position = p;
        }
    }
    let repeat = q.repeat();
    let context_uri = q
        .context()
        .and_then(|c| c.context.uri(i.username))
        .or_else(|| q.context().is_none().then(|| i.extra_context_uri.map(str::to_owned)).flatten())
        .or_else(|| cur.as_ref().map(|c| c.track.uri()));
    let (prev_tracks, next_tracks) = q.published();
    LocalPlayer {
        name: i.name.to_owned(),
        track: cur.as_ref().map(Item::remote_track),
        is_playing: playing,
        is_buffering: buffering,
        position_ms: if duration > 0 { position.min(duration) } else { position },
        position_at_ms: i.now_ms,
        duration_ms: duration,
        shuffle: q.shuffle(),
        repeat_context: repeat != Repeat::Off,
        repeat_track: repeat == Repeat::Track,
        context_uri,
        prev_tracks,
        next_tracks,
        volume: i.volume,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Player view the event loop hands in (its status copy + interpolated position).
pub struct View<'a> {
    pub status: &'a Status,
    pub position_ms: u64,
    pub username: Option<&'a str>,
}

/// The receiver's state; owned by the event loop.
pub struct Receiver {
    core: Arc<FastifyCore>,
    rx: Arc<ConnectReceiver>,
    name: String,
    task: Option<JoinHandle<()>>,
    intent: Option<(Intent, Instant)>,
    extra_context_uri: Option<String>,
}

impl Receiver {
    /// Announce the device type and start polling requests (`deliver` → the event loop). The
    /// device is listed from the first [`Self::sync`].
    pub fn start(core: Arc<FastifyCore>, name: String, deliver: impl Fn(IncomingRequest) -> bool + Send + 'static) -> Result<Self> {
        core.connect_set_device_type(DEVICE_TYPE.into()).map_err(|e| anyhow!("connect device type: {e:#}"))?;
        let rx = ConnectReceiver::new(core.clone());
        let task = spawn_requests(rx.clone(), deliver);
        info!("connect: receiver started as {name:?} ({DEVICE_TYPE})");
        Ok(Self { core, rx, name, task: Some(task), intent: None, extra_context_uri: None })
    }

    /// Run a request on the player, publish the result, then reply (events: no reply).
    /// `load_context`: for a Load, the context its uri names (with a title for the UI).
    /// Returns the error the sender got.
    pub fn handle(&mut self, req: IncomingRequest, ctl: Option<&mut Controller>, load_context: Option<ContextInfo>, view: &View) -> Result<(), String> {
        let result = match ctl {
            Some(ctl) => {
                let r = self.execute(req.command, ctl, load_context, view);
                self.publish(Some(&*ctl), view, true);
                r
            }
            None => Err(anyhow!("player not running")),
        };
        let (outcome, note) = match result {
            Ok(note) => (Ok(()), note),
            Err(e) => (Err(format!("{e:#}")), format!("{e:#}")),
        };
        self.rx.complete(req.id, outcome.is_ok(), note);
        outcome
    }

    fn set_intent(&mut self, playing: bool, position_ms: Option<u64>) {
        self.intent = Some((Intent { playing, position_ms }, Instant::now()));
    }

    fn execute(&mut self, cmd: ConnectRequest, ctl: &mut Controller, load_context: Option<ContextInfo>, view: &View) -> Result<String> {
        let has_track = ctl.queue.current().is_some();
        let playing = view.status.state == PlayState::Playing && !ctl.is_stopped();
        Ok(match cmd {
            ConnectRequest::Load { tracks, start_index: start, position_ms, paused, context_uri, shuffle, repeat_context, repeat_track, queued, .. } => {
                if tracks.is_empty() {
                    return Err(anyhow!("no tracks"));
                }
                let shuffle_now = shuffle.unwrap_or(ctl.queue.shuffle());
                let start = rules::start_index(start, shuffle_now, tracks.iter().map(|t| !t.is_stub()).collect()) as usize;
                self.extra_context_uri = if load_context.is_none() { context_uri.clone() } else { None };
                let repeat = repeat_from_flags(ctl.queue.repeat(), repeat_context, repeat_track);
                let n = tracks.len();
                let nq = queued.len();
                ctl.load(load_context, tracks, queued, Some(start), shuffle, repeat, position_ms, paused, SOURCE);
                self.set_intent(!paused, Some(position_ms));
                format!("loaded {n} tracks (+{nq} queued) at {start} @{position_ms} ms, {}", if paused { "paused" } else { "playing" })
            }
            ConnectRequest::Pause => {
                if !has_track {
                    return Err(anyhow!("nothing loaded"));
                }
                ctl.player().pause(SOURCE);
                self.set_intent(false, Some(view.position_ms));
                if playing { "paused" } else { "already paused" }.into()
            }
            ConnectRequest::Deactivated => {
                if playing {
                    ctl.player().pause(SOURCE_TAKEOVER);
                    self.set_intent(false, Some(view.position_ms));
                    "paused".into()
                } else {
                    "not playing".into()
                }
            }
            ConnectRequest::Resume => {
                if !has_track {
                    return Err(anyhow!("nothing loaded"));
                }
                if ctl.is_stopped() {
                    ctl.replay_current(SOURCE);
                    self.set_intent(true, Some(0));
                    "replaying the current track".into()
                } else {
                    ctl.player().resume(SOURCE);
                    self.set_intent(true, None);
                    if playing { "already playing" } else { "resumed" }.into()
                }
            }
            ConnectRequest::SkipNext { track } => {
                let to = track.as_ref().and_then(|t| ctl.queue.find_upcoming(t));
                let note = match (to, &track) {
                    (Some(to), _) => {
                        ctl.skip_to(to, SOURCE);
                        format!("skip to {to:?}")
                    }
                    (None, Some(t)) => {
                        ctl.next(SOURCE);
                        format!("skip next ({} not upcoming)", t.uri)
                    }
                    (None, None) => {
                        ctl.next(SOURCE);
                        "skip next".into()
                    }
                };
                self.set_intent(true, Some(0));
                note
            }
            ConnectRequest::SkipPrev => {
                if !has_track {
                    return Err(anyhow!("nothing loaded"));
                }
                let restart = view.position_ms > PREVIOUS_RESTARTS_AFTER_MS;
                if restart {
                    ctl.player().seek(0, SOURCE);
                } else {
                    ctl.previous(SOURCE);
                }
                // A restart is a seek: the play state stays.
                self.set_intent(if restart { playing } else { true }, Some(0));
                if restart { "restart" } else { "previous" }.into()
            }
            ConnectRequest::SeekTo { position_ms } => {
                if !has_track {
                    return Err(anyhow!("nothing loaded"));
                }
                ctl.player().seek(position_ms, SOURCE);
                self.set_intent(playing, Some(position_ms));
                format!("seek to {position_ms} ms")
            }
            ConnectRequest::SetOptions { shuffle, repeat_context, repeat_track } => {
                if let Some(s) = shuffle {
                    ctl.set_shuffle(s, SOURCE);
                }
                if let Some(r) = repeat_from_flags(ctl.queue.repeat(), repeat_context, repeat_track)
                    && r != ctl.queue.repeat()
                {
                    ctl.set_repeat(r, SOURCE);
                }
                format!("shuffle {}, repeat {:?}", ctl.queue.shuffle(), ctl.queue.repeat())
            }
            ConnectRequest::AddToQueue { track, .. } => {
                let id = track.id.clone();
                ctl.add_to_queue(track);
                format!("queued {id}")
            }
            ConnectRequest::SetQueue { next, added } => {
                let (added, removed) = ctl.queue.set_queue(&next, &added);
                ctl.queue_changed();
                format!("queue set: {} next, {added} added, {removed} removed", next.len())
            }
            ConnectRequest::Metadata { tracks, missing } => {
                let by_id: HashMap<String, Track> = tracks.into_iter().map(|t| (t.id.clone(), t)).collect();
                let filled = ctl.queue.fill_stubs(&by_id);
                let dropped = ctl.queue.drop_stubs(&missing.into_iter().collect());
                if dropped > 0 {
                    ctl.queue_changed();
                }
                format!("{filled} filled, {dropped} unavailable dropped")
            }
            ConnectRequest::Volume { volume } => {
                let v = self.rx.volume_in(volume, VOLUME_MAX) as u8;
                ctl.player().set_volume(v);
                format!("volume {v}%")
            }
        })
    }

    /// Hand the state to the core, which sends it on when it changed (`force`: always).
    fn publish(&mut self, ctl: Option<&Controller>, view: &View, force: bool) {
        let empty = Queue::new();
        let idle_status = Status::default();
        let (queue, stopped, starting_paused, volume, status) = match ctl {
            Some(c) => (&c.queue, c.is_stopped(), c.starting_paused(), self.rx.volume_out(c.player().volume().into(), VOLUME_MAX), view.status),
            None => (&empty, true, false, self.rx.volume_out(VOLUME_MAX, VOLUME_MAX), &idle_status),
        };
        let lp = local_player(&Inputs {
            name: &self.name,
            queue,
            stopped,
            starting_paused,
            status,
            position_ms: view.position_ms,
            volume,
            intent: self.intent.map(|(i, _)| i),
            username: view.username,
            extra_context_uri: self.extra_context_uri.as_deref(),
            now_ms: now_ms(),
        });
        let has_track = lp.track.is_some();
        let playing = lp.is_playing && has_track;
        self.rx.publish(lp, playing, !has_track || stopped, force);
    }

    /// After every event-loop turn.
    pub fn sync(&mut self, ctl: Option<&Controller>, view: &View) {
        if let (Some((it, at)), Some(c)) = (self.intent, ctl) {
            let cur = c.queue.current().map(|t| t.id.as_str());
            let state_ok = match view.status.state {
                PlayState::Playing => it.playing,
                PlayState::Paused => !it.playing,
                _ => false,
            };
            let pos_ok = it.position_ms.is_none_or(|p| p.abs_diff(view.status.position_ms) <= receiver::POSITION_DRIFT_MS);
            if (cur.is_some() && view.status.track_id.as_deref() == cur && state_ok && pos_ok) || c.is_stopped() {
                self.intent = None;
            } else if at.elapsed() > INTENT_FOR {
                debug!("connect: player didn't reach {it:?} within {} s, using its status", INTENT_FOR.as_secs());
                self.intent = None;
            }
        }
        self.publish(ctl, view, false);
    }

    /// Unlist the device (gives up playback). Waits up to 2 s for the core to PUT that.
    pub async fn shutdown(mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        let wait = Duration::from_secs(2);
        let before = tokio::time::timeout(wait, self.core.clone().connect_watch(0)).await;
        self.rx.detach();
        let Ok(Ok(state)) = before else {
            debug!("connect: no cluster state, not waiting for the unlisting PUT");
            return;
        };
        match tokio::time::timeout(wait, self.core.clone().connect_watch(state.version)).await {
            Ok(Ok(_)) => info!("connect: receiver stopped (unlisted)"),
            Ok(Err(e)) => warn!("connect: waiting for the unlisting failed: {e:#}"),
            Err(_) => debug!("connect: unlisting not confirmed within {} s", wait.as_secs()),
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use fastify_core::RemoteTrack;

    use super::*;
    use crate::models::ContextRef;
    use crate::queue::Advance;

    fn t(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            artists: String::new(),
            album: String::new(),
            album_id: None,
            image_url: None,
            duration_ms: 200_000,
            artist_refs: vec![],
        }
    }

    fn queue(ids: &[&str], start: usize) -> Queue {
        let mut q = Queue::new();
        let ctx = ContextInfo { context: ContextRef::Playlist("p1".into()), title: "P".into(), subtitle: String::new(), image_url: None };
        q.set_context(Some(ctx), ids.iter().map(|i| t(i)).collect(), Some(start), false);
        q
    }

    fn status(id: &str, state: PlayState, pos: u64) -> Status {
        Status { state, track_id: Some(id.into()), position_ms: pos, duration_ms: 200_000, gain_db: None }
    }

    fn inputs<'a>(q: &'a Queue, s: &'a Status) -> Inputs<'a> {
        Inputs {
            name: "fastui",
            queue: q,
            stopped: false,
            starting_paused: false,
            status: s,
            position_ms: s.position_ms,
            volume: 65535,
            intent: None,
            username: None,
            extra_context_uri: None,
            now_ms: 1_000_000,
        }
    }

    fn ids(ts: &[RemoteTrack]) -> Vec<&str> {
        ts.iter().map(|t| rules::track_id(&t.uri)).collect()
    }

    #[test]
    fn restored_paused_track_never_reads_as_playing() {
        let q = queue(&["a", "b"], 1);
        let none = Status::default();
        let mut i = inputs(&q, &none);
        i.starting_paused = true;
        // Player not caught up yet, then loading at the restored position, then paused there.
        assert!(!local_player(&i).is_playing);
        let loading = status("b", PlayState::Loading, 83_000);
        let i = Inputs { status: &loading, position_ms: 83_000, ..i };
        let lp = local_player(&i);
        assert!(!lp.is_playing && lp.is_buffering);
        assert_eq!(lp.position_ms, 83_000);
        let paused = status("b", PlayState::Paused, 83_000);
        let lp = local_player(&Inputs { status: &paused, ..i });
        assert!(!lp.is_playing && lp.track.is_some());
        assert_eq!(lp.position_ms, 83_000);
    }

    #[test]
    fn builds_track_windows_with_stable_uids() {
        let mut q = queue(&["a", "b", "c", "d"], 1);
        q.add_to_queue(t("x"));
        let s = status("b", PlayState::Playing, 5000);
        let lp = local_player(&inputs(&q, &s));
        let cur = lp.track.clone().unwrap();
        assert_eq!(cur.uri, "spotify:track:b");
        assert_eq!(cur.provider, "context");
        assert!(lp.is_playing && !lp.is_buffering);
        assert_eq!(lp.position_ms, 5000);
        assert_eq!(lp.context_uri.as_deref(), Some("spotify:playlist:p1"));
        assert_eq!(ids(&lp.prev_tracks), ["a"]);
        assert_eq!(ids(&lp.next_tracks), ["x", "c", "d"]);
        assert_eq!(lp.next_tracks[0].provider, "queue");
        // Uids follow the entries: the published next uid of c is c's uid once it plays.
        let c_uid = lp.next_tracks[1].uid.clone();
        q.advance(Advance::User);
        q.advance(Advance::User);
        let lp2 = local_player(&inputs(&q, &status("c", PlayState::Playing, 0)));
        assert_eq!(lp2.track.unwrap().uid, c_uid);
        // The played queued track stays in the history, published as provider "queue".
        assert_eq!(ids(&lp2.prev_tracks), ["a", "b", "x"]);
        assert_eq!(lp2.prev_tracks[2].provider, "queue");
        assert_eq!(lp2.prev_tracks[2].uid, lp.next_tracks[0].uid);
    }

    #[test]
    fn paused_stopped_and_track_change_in_flight() {
        let q = queue(&["a", "b"], 0);
        let lp = local_player(&inputs(&q, &status("a", PlayState::Paused, 3000)));
        assert!(!lp.is_playing);
        assert_eq!(lp.position_ms, 3000);
        // Player still on the old track: buffering the new one.
        let lp = local_player(&inputs(&q, &status("zz", PlayState::Playing, 9000)));
        assert!(lp.is_playing && lp.is_buffering);
        assert_eq!(lp.position_ms, 0);
        // An intent wins over the stale status.
        let s = status("a", PlayState::Playing, 9000);
        let mut i = inputs(&q, &s);
        i.intent = Some(Intent { playing: false, position_ms: Some(42_000) });
        let lp = local_player(&i);
        assert!(!lp.is_playing);
        assert_eq!(lp.position_ms, 42_000);
        let mut i = inputs(&q, &s);
        i.stopped = true;
        assert!(!local_player(&i).is_playing);
        // Nothing loaded: no track, never an empty context fallback crash.
        let empty = Queue::new();
        let lp = local_player(&inputs(&empty, &Status::default()));
        assert!(lp.track.is_none() && !lp.is_playing && lp.context_uri.is_none());
    }

    #[test]
    fn context_uri_falls_back_to_the_load_uri_then_the_track() {
        let mut q = Queue::new();
        q.set_context(None, vec![t("a")], Some(0), false);
        let s = status("a", PlayState::Playing, 0);
        let mut i = inputs(&q, &s);
        assert_eq!(local_player(&i).context_uri.as_deref(), Some("spotify:track:a"));
        i.extra_context_uri = Some("spotify:station:xyz");
        assert_eq!(local_player(&i).context_uri.as_deref(), Some("spotify:station:xyz"));
    }

}
