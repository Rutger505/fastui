//! Spotify Connect receiver: while the TUI runs, fastui is a Connect device ("computer") other
//! clients list, play on and control.
//!
//! - Requests: [`spawn_requests`] long-polls the core (which also keeps the registration alive)
//!   and hands every [`IncomingRequest`] to the event loop. [`Receiver::handle`] runs it on the
//!   [`Controller`], publishes the new state, then replies: the reply/activation PUTs our state
//!   right away, so it must be in first (else the sender sees the old track).
//! - State: [`Receiver::sync`] after every event-loop turn builds the [`LocalPlayer`] from the
//!   queue and the player status and publishes it when anything but the position moved on (a
//!   seek: position off by more than [`POSITION_DRIFT_MS`] from where it should be). Player
//!   commands are async: right after a request an [`Intent`] (play state/position asked for)
//!   stands in for the status until the player gets there.
//! - Active device: playing starts → `connect_activate` (the other device stops); nothing left
//!   to play → `connect_deactivate`; `Deactivated` (another device took over) → pause.
//! - Queue entries go out with their queue [`Uid`] as uid (16 hex); SkipNext/SetQueue refer to
//!   them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use fastify_core::{ConnectRequest, FastifyCore, IncomingRequest, LocalPlayer, RemoteTrack, TrackInfo};
use rand::seq::IndexedRandom;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::controller::Controller;
use crate::models::{ContextInfo, ContextRef, Track};
use crate::player::{PlayState, Status};
use crate::queue::{Item, Origin, Queue, Repeat, Uid};

/// Published history/upcoming window (Spotify's and Fastify's limits).
pub const MAX_PREV: usize = 10;
/// A remote's "previous" restarts the track when it played longer than this, like Spotify's
/// own clients. The `p` key always goes back.
const PREVIOUS_RESTARTS_AFTER_MS: u64 = 3_000;
pub const MAX_NEXT: usize = 80;
/// Device type in other clients' pickers.
pub const DEVICE_TYPE: &str = "computer";
/// Position change that counts as a seek (published) rather than playback moving on.
pub const POSITION_DRIFT_MS: u64 = 1_500;
/// An intent stands in for the player status at most this long (slow track opens).
const INTENT_FOR: Duration = Duration::from_secs(10);
const SOURCE: &str = "connect";
const SOURCE_TAKEOVER: &str = "connect: another device took over";

/// Poll requests until `deliver` says the event loop is gone. Errors back off 2 s, doubling up
/// to 32 s.
pub fn spawn_requests(core: Arc<FastifyCore>, deliver: impl Fn(IncomingRequest) -> bool + Send + 'static) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut failures = 0u32;
        loop {
            match core.clone().connect_next_request().await {
                Ok(Some(req)) => {
                    failures = 0;
                    if !deliver(req) {
                        debug!("connect: event loop gone, request polling stops");
                        return;
                    }
                }
                Ok(None) => failures = 0,
                Err(e) => {
                    let wait = Duration::from_secs(2 << failures.min(4));
                    warn!("connect: polling requests failed (retry in {} s): {e:#}", wait.as_secs());
                    tokio::time::sleep(wait).await;
                    failures += 1;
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

pub fn uid_str(uid: Uid) -> String {
    format!("{uid:016x}")
}

pub fn parse_uid(s: &str) -> Option<Uid> {
    (s.len() == 16).then(|| u64::from_str_radix(s, 16).ok()).flatten()
}

fn remote_track(i: &Item) -> RemoteTrack {
    let provider = match i.origin {
        Origin::Context => "context",
        Origin::Queued => "queue",
        Origin::Autoplay => "autoplay",
    };
    RemoteTrack { uri: i.track.uri(), uid: uid_str(i.uid), provider: provider.into(), ..Default::default() }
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
    LocalPlayer {
        name: i.name.to_owned(),
        track: cur.as_ref().map(remote_track),
        is_playing: playing,
        is_buffering: buffering,
        position_ms: if duration > 0 { position.min(duration) } else { position },
        position_at_ms: i.now_ms,
        duration_ms: duration,
        shuffle: q.shuffle(),
        repeat_context: repeat != Repeat::Off,
        repeat_track: repeat == Repeat::Track,
        context_uri,
        prev_tracks: q.played_items(MAX_PREV).iter().map(remote_track).collect(),
        next_tracks: q.upcoming_items(MAX_NEXT).iter().map(remote_track).collect(),
        volume: i.volume,
    }
}

fn same_tracks(a: &[RemoteTrack], b: &[RemoteTrack]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_track(x, y))
}

fn same_track(a: &RemoteTrack, b: &RemoteTrack) -> bool {
    a.uri == b.uri && a.uid == b.uid && a.provider == b.provider
}

/// Worth a PUT: anything but the position changed, or the position jumped (seek).
pub fn needs_publish(last: &LocalPlayer, new: &LocalPlayer) -> bool {
    let track = match (&last.track, &new.track) {
        (Some(a), Some(b)) => same_track(a, b),
        (None, None) => true,
        _ => false,
    };
    if !track
        || last.name != new.name
        || last.is_playing != new.is_playing
        || last.is_buffering != new.is_buffering
        || last.duration_ms != new.duration_ms
        || last.shuffle != new.shuffle
        || last.repeat_context != new.repeat_context
        || last.repeat_track != new.repeat_track
        || last.context_uri != new.context_uri
        || last.volume != new.volume
        || !same_tracks(&last.prev_tracks, &new.prev_tracks)
        || !same_tracks(&last.next_tracks, &new.next_tracks)
    {
        return true;
    }
    let moving = last.is_playing && !last.is_buffering;
    let expected = last.position_ms + if moving { new.position_at_ms.saturating_sub(last.position_at_ms) } else { 0 };
    expected.abs_diff(new.position_ms) > POSITION_DRIFT_MS
}

/// 0..=100 → 0..=65535.
pub fn volume_out(v: u8) -> u32 {
    u32::from(v.min(100)) * 65535 / 100
}

/// 0..=65535 → 0..=100 (rounded).
pub fn volume_in(v: u32) -> u8 {
    ((u64::from(v.min(65535)) * 100 + 32767) / 65535) as u8
}

/// Spotify's flags onto ours (repeat track = context + track flag); None keeps a flag.
pub fn repeat_from(cur: Repeat, context: Option<bool>, track: Option<bool>) -> Option<Repeat> {
    if context.is_none() && track.is_none() {
        return None;
    }
    let ctx = context.unwrap_or(cur != Repeat::Off);
    let one = track.unwrap_or(cur == Repeat::Track);
    Some(if one {
        Repeat::Track
    } else if ctx {
        Repeat::Context
    } else {
        Repeat::Off
    })
}

/// A context fastui can show/replay; others (radio, ...) play as a plain track list.
pub fn context_ref(uri: &str) -> Option<ContextRef> {
    let parts: Vec<&str> = uri.split(':').collect();
    match parts.as_slice() {
        ["spotify", "playlist", id] => Some(ContextRef::Playlist((*id).into())),
        ["spotify", "album", id] => Some(ContextRef::Album((*id).into())),
        ["spotify", "artist", id] => Some(ContextRef::Artist((*id).into())),
        ["spotify", "user", _, "collection"] | ["spotify", "collection"] => Some(ContextRef::Liked),
        _ => None,
    }
}

/// Load's start: -1 = from the top, a random non-stub track when shuffling (None: the queue
/// picks).
pub fn start_index(start: i32, shuffle: bool, tracks: &[TrackInfo]) -> Option<usize> {
    if start >= 0 {
        return Some((start as usize).min(tracks.len().saturating_sub(1)));
    }
    if !shuffle {
        return Some(0);
    }
    let full: Vec<usize> = (0..tracks.len()).filter(|&i| !tracks[i].title.is_empty()).collect();
    full.choose(&mut rand::rng()).copied()
}

fn track_id(uri: &str) -> &str {
    uri.strip_prefix("spotify:track:").unwrap_or(uri)
}

/// SetQueue's list as our uids: known entries by uid, ones we never published added as
/// hand-queued from `added` (Jam guests queue this way), unknown rest skipped.
pub fn wanted_uids(q: &mut Queue, next: &[RemoteTrack], added: &[TrackInfo]) -> Vec<Uid> {
    let known: HashSet<Uid> = q.upcoming_items(usize::MAX).iter().map(|i| i.uid).collect();
    let info: HashMap<&str, &TrackInfo> = added.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut wanted = Vec::with_capacity(next.len());
    for t in next {
        if let Some(u) = parse_uid(&t.uid).filter(|u| known.contains(u)) {
            wanted.push(u);
        } else if let Some(ti) = info.get(track_id(&t.uri)) {
            info!("connect: queue +{} ({})", ti.id, t.provider);
            wanted.push(q.add_to_queue(Track::from((*ti).clone())));
        } else {
            debug!("connect: set_queue entry {} ({}) unknown and without metadata, skipped", t.uri, t.uid);
        }
    }
    wanted
}

fn describe(cmd: &ConnectRequest) -> String {
    match cmd {
        ConnectRequest::Load { tracks, start_index, position_ms, paused, context_uri, queued, .. } => format!(
            "load {} ({} tracks, {} queued) at {start_index} @{position_ms} ms{}",
            context_uri.as_deref().unwrap_or("-"),
            tracks.len(),
            queued.len(),
            if *paused { ", paused" } else { "" }
        ),
        ConnectRequest::SkipNext { track: Some(t) } => format!("skip to {} ({})", t.uri, t.uid),
        ConnectRequest::AddToQueue { track, .. } => format!("add to queue {}", track.id),
        ConnectRequest::SetQueue { next, added } => format!("set queue ({} next, {} added)", next.len(), added.len()),
        ConnectRequest::Metadata { tracks, missing } => format!("metadata ({} tracks, {} missing)", tracks.len(), missing.len()),
        other => format!("{other:?}"),
    }
}

fn is_event(cmd: &ConnectRequest) -> bool {
    matches!(cmd, ConnectRequest::Volume { .. } | ConnectRequest::Deactivated | ConnectRequest::Metadata { .. })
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
    name: String,
    task: Option<JoinHandle<()>>,
    last: Option<LocalPlayer>,
    intent: Option<(Intent, Instant)>,
    /// Last volume another device set: (ours 0..=100, theirs 0..=65535). Echoed back while
    /// ours is unchanged, else their slider snaps to our step.
    echo: Option<(u8, u32)>,
    extra_context_uri: Option<String>,
    was_playing: bool,
    was_idle: bool,
}

impl Receiver {
    /// Announce the device type and start polling requests (`deliver` → the event loop). The
    /// device is listed from the first [`Self::sync`].
    pub fn start(core: Arc<FastifyCore>, name: String, deliver: impl Fn(IncomingRequest) -> bool + Send + 'static) -> Result<Self> {
        core.connect_set_device_type(DEVICE_TYPE.into()).map_err(|e| anyhow!("connect device type: {e:#}"))?;
        let task = spawn_requests(core.clone(), deliver);
        info!("connect: receiver started as {name:?} ({DEVICE_TYPE})");
        Ok(Self {
            core,
            name,
            task: Some(task),
            last: None,
            intent: None,
            echo: None,
            extra_context_uri: None,
            was_playing: false,
            was_idle: true,
        })
    }

    /// Run a request on the player, publish the result, then reply (events: no reply).
    /// `load_context`: for a Load, the context its uri names (with a title for the UI).
    /// Returns the error the sender got.
    pub fn handle(&mut self, req: IncomingRequest, ctl: Option<&mut Controller>, load_context: Option<ContextInfo>, view: &View) -> Result<(), String> {
        let what = describe(&req.command);
        let event = is_event(&req.command);
        let result = match ctl {
            Some(ctl) => {
                let r = self.execute(req.command, ctl, load_context, view);
                self.publish(Some(&*ctl), view, true);
                r
            }
            None => Err(anyhow!("player not running")),
        };
        let (outcome, note) = match result {
            Ok(n) => (Ok(()), format!("handled: {n}")),
            Err(e) => (Err(format!("{e:#}")), format!("failed: {e:#}")),
        };
        let from = if req.from_device_id.is_empty() { "server" } else { req.from_device_id.as_str() };
        if event {
            info!("connect event #{} {what} from {from} -> {note}", req.id);
        } else {
            debug!("connect request #{} {what} from {from} -> {note}", req.id);
            self.core.connect_reply(req.id, outcome.is_ok(), note);
        }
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
                let start = start_index(start, shuffle_now, &tracks);
                self.extra_context_uri = if load_context.is_none() { context_uri.clone() } else { None };
                let repeat = repeat_from(ctl.queue.repeat(), repeat_context, repeat_track);
                let n = tracks.len();
                let tracks: Vec<Track> = tracks.into_iter().map(Track::from).collect();
                let queued: Vec<Track> = queued.into_iter().map(Track::from).collect();
                let nq = queued.len();
                ctl.load(load_context, tracks, queued, start, shuffle, repeat, position_ms, paused, SOURCE);
                self.set_intent(!paused, Some(position_ms));
                format!("loaded {n} tracks (+{nq} queued) at {start:?} @{position_ms} ms, {}", if paused { "paused" } else { "playing" })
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
                let to = track.as_ref().and_then(|t| ctl.queue.find_upcoming(parse_uid(&t.uid), track_id(&t.uri)));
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
                    ctl.set_shuffle(s);
                }
                if let Some(r) = repeat_from(ctl.queue.repeat(), repeat_context, repeat_track)
                    && r != ctl.queue.repeat()
                {
                    ctl.set_repeat(r);
                }
                format!("shuffle {}, repeat {:?}", ctl.queue.shuffle(), ctl.queue.repeat())
            }
            ConnectRequest::AddToQueue { track, .. } => {
                let id = track.id.clone();
                ctl.add_to_queue(Track::from(track));
                format!("queued {id}")
            }
            ConnectRequest::SetQueue { next, added } => {
                let wanted = wanted_uids(&mut ctl.queue, &next, &added);
                let removed = ctl.queue.set_upcoming(&wanted, MAX_NEXT);
                ctl.queue_changed();
                format!("queue set: {} next, {removed} removed", wanted.len())
            }
            ConnectRequest::Metadata { tracks, missing } => {
                let by_id: HashMap<String, Track> = tracks.into_iter().map(|t| (t.id.clone(), Track::from(t))).collect();
                let filled = ctl.queue.fill_stubs(&by_id);
                let dropped = ctl.queue.drop_stubs(&missing.into_iter().collect());
                if dropped > 0 {
                    ctl.queue_changed();
                }
                format!("{filled} filled, {dropped} unavailable dropped")
            }
            ConnectRequest::Volume { volume } => {
                let v = volume_in(volume);
                ctl.player().set_volume(v);
                self.echo = Some((v, volume));
                format!("volume {v}%")
            }
        })
    }

    fn volume(&self, ours: u8) -> u32 {
        match self.echo {
            Some((v, theirs)) if v == ours => theirs,
            _ => volume_out(ours),
        }
    }

    /// Build the state and set it in the core when it changed (`force`: always). Returns
    /// (playing, has a track).
    fn publish(&mut self, ctl: Option<&Controller>, view: &View, force: bool) -> (bool, bool) {
        let empty = Queue::new();
        let idle_status = Status::default();
        let (queue, stopped, starting_paused, volume, status) = match ctl {
            Some(c) => (&c.queue, c.is_stopped(), c.starting_paused(), self.volume(c.player().volume()), view.status),
            None => (&empty, true, false, volume_out(100), &idle_status),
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
        let summary = (lp.is_playing, lp.track.is_some());
        if !force && self.last.as_ref().is_some_and(|l| !needs_publish(l, &lp)) {
            return summary;
        }
        debug!(
            "connect: publish {} {} @{} ms{}, {} next",
            lp.track.as_ref().map_or("-", |t| t.uri.as_str()),
            if lp.is_playing { "playing" } else { "paused" },
            lp.position_ms,
            if lp.is_buffering { " (buffering)" } else { "" },
            lp.next_tracks.len()
        );
        self.core.connect_set_player(Some(lp.clone()));
        self.last = Some(lp);
        summary
    }

    /// After every event-loop turn: publish real changes, become active when playback starts
    /// here, give up when nothing's left to play.
    pub fn sync(&mut self, ctl: Option<&Controller>, view: &View) {
        if let (Some((it, at)), Some(c)) = (self.intent, ctl) {
            let cur = c.queue.current().map(|t| t.id.as_str());
            let state_ok = match view.status.state {
                PlayState::Playing => it.playing,
                PlayState::Paused => !it.playing,
                _ => false,
            };
            let pos_ok = it.position_ms.is_none_or(|p| p.abs_diff(view.status.position_ms) <= POSITION_DRIFT_MS);
            if (cur.is_some() && view.status.track_id.as_deref() == cur && state_ok && pos_ok) || c.is_stopped() {
                self.intent = None;
            } else if at.elapsed() > INTENT_FOR {
                debug!("connect: player didn't reach {it:?} within {} s, using its status", INTENT_FOR.as_secs());
                self.intent = None;
            }
        }
        let (playing, has_track) = self.publish(ctl, view, false);
        let playing = playing && has_track;
        let idle = !has_track || ctl.is_none_or(Controller::is_stopped);
        if playing && !self.was_playing {
            debug!("connect: playing here, becoming the active device");
            self.core.connect_activate();
        }
        if idle && !self.was_idle {
            debug!("connect: nothing to play, giving up the active device");
            self.core.connect_deactivate();
        }
        self.was_playing = playing;
        self.was_idle = idle;
    }

    /// Unlist the device (gives up playback). Waits up to 2 s for the core to PUT that.
    pub async fn shutdown(mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        let wait = Duration::from_secs(2);
        let before = tokio::time::timeout(wait, self.core.clone().connect_watch(0)).await;
        self.core.connect_set_player(None);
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
    use super::*;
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

    fn info(id: &str, title: &str) -> TrackInfo {
        TrackInfo {
            id: id.into(),
            title: title.into(),
            artists: String::new(),
            album: String::new(),
            image_url: None,
            duration_ms: 1000,
            artist_refs: vec![],
            album_id: None,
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
        ts.iter().map(|t| track_id(&t.uri)).collect()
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
        assert_eq!(ids(&lp2.prev_tracks), ["a", "b"]);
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

    #[test]
    fn publishes_on_changes_and_seeks_not_on_ticks() {
        let q = queue(&["a", "b"], 0);
        let s = status("a", PlayState::Playing, 10_000);
        let last = local_player(&inputs(&q, &s));
        // 500 ms later, 500 ms further: a tick.
        let s2 = status("a", PlayState::Playing, 10_500);
        let mut i = inputs(&q, &s2);
        i.now_ms += 500;
        assert!(!needs_publish(&last, &local_player(&i)));
        // Seek.
        let s3 = status("a", PlayState::Playing, 60_000);
        let mut i = inputs(&q, &s3);
        i.now_ms += 500;
        assert!(needs_publish(&last, &local_player(&i)));
        // Pause, volume.
        let s4 = status("a", PlayState::Paused, 10_000);
        assert!(needs_publish(&last, &local_player(&inputs(&q, &s4))));
        let mut i = inputs(&q, &s);
        i.volume = 100;
        assert!(needs_publish(&last, &local_player(&i)));
    }

    #[test]
    fn volume_mapping_round_trips() {
        assert_eq!(volume_out(100), 65535);
        assert_eq!(volume_out(0), 0);
        for v in 0..=100u8 {
            assert_eq!(volume_in(volume_out(v)), v);
        }
        assert_eq!(volume_in(32768), 50);
        assert_eq!(volume_in(70000), 100);
    }

    #[test]
    fn repeat_flags() {
        assert_eq!(repeat_from(Repeat::Off, None, None), None);
        assert_eq!(repeat_from(Repeat::Off, Some(true), None), Some(Repeat::Context));
        assert_eq!(repeat_from(Repeat::Context, None, Some(true)), Some(Repeat::Track));
        assert_eq!(repeat_from(Repeat::Track, None, Some(false)), Some(Repeat::Context));
        assert_eq!(repeat_from(Repeat::Track, Some(false), Some(false)), Some(Repeat::Off));
    }

    #[test]
    fn context_uris() {
        assert_eq!(context_ref("spotify:playlist:abc"), Some(ContextRef::Playlist("abc".into())));
        assert_eq!(context_ref("spotify:album:abc"), Some(ContextRef::Album("abc".into())));
        assert_eq!(context_ref("spotify:artist:abc"), Some(ContextRef::Artist("abc".into())));
        assert_eq!(context_ref("spotify:user:rutger:collection"), Some(ContextRef::Liked));
        assert_eq!(context_ref("spotify:station:track:abc"), None);
        assert_eq!(context_ref("spotify:track:abc"), None);
    }

    #[test]
    fn start_index_avoids_stubs_when_shuffling() {
        let tracks = vec![info("a", ""), info("b", "B"), info("c", "")];
        assert_eq!(start_index(2, true, &tracks), Some(2));
        assert_eq!(start_index(9, false, &tracks), Some(2));
        assert_eq!(start_index(-1, false, &tracks), Some(0));
        for _ in 0..20 {
            assert_eq!(start_index(-1, true, &tracks), Some(1));
        }
        assert_eq!(start_index(-1, true, &[info("a", "")]), None);
    }

    #[test]
    fn set_queue_reorders_removes_and_adds() {
        let mut q = queue(&["a", "b", "c", "d"], 0);
        q.add_to_queue(t("x"));
        let lp = local_player(&inputs(&q, &status("a", PlayState::Playing, 0)));
        // Published: x, b, c, d. The remote drops c, swaps b/d, adds y.
        let n = &lp.next_tracks;
        let y = RemoteTrack { uri: "spotify:track:y".into(), uid: "remote-uid".into(), provider: "queue".into(), ..Default::default() };
        let next = vec![n[0].clone(), y, n[3].clone(), n[1].clone()];
        let wanted = wanted_uids(&mut q, &next, &[info("y", "Y")]);
        assert_eq!(wanted.len(), 4);
        assert_eq!(q.set_upcoming(&wanted, MAX_NEXT), 1);
        let ids: Vec<&str> = q.upcoming(10).iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["x", "y", "d", "b"]);
    }

    #[test]
    fn skip_target_by_uid_then_uri() {
        use crate::queue::Upcoming;
        let mut q = queue(&["a", "b", "c", "b"], 0);
        q.add_to_queue(t("x"));
        let lp = local_player(&inputs(&q, &status("a", PlayState::Playing, 0)));
        let second_b = parse_uid(&lp.next_tracks[3].uid);
        assert_eq!(q.find_upcoming(second_b, "b"), Some(Upcoming::Context(2)));
        assert_eq!(q.find_upcoming(None, "b"), Some(Upcoming::Context(0)));
        assert_eq!(q.find_upcoming(Some(1), "x"), Some(Upcoming::Queued(0)));
        assert_eq!(q.find_upcoming(None, "zz"), None);
    }

    #[test]
    fn uid_strings() {
        assert_eq!(parse_uid(&uid_str(0xabc)), Some(0xabc));
        assert_eq!(parse_uid("not-a-uid"), None);
    }
}
