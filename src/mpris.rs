//! MPRIS on the session bus as `org.mpris.MediaPlayer2.fastui`: media keys, `playerctl`, bars.
//!
//! - Calls → [`Command`] → `Msg::Mpris` → `App::on_mpris` → [`controls`] → `App::control_from`
//!   with source `"mpris"`, the same path as the playback keys (local or remote target).
//! - Every event-loop turn `App::sync_mpris` hands a [`Snapshot`] of what the bar shows to
//!   [`Link::sync`]: getters read it, changed properties go out as `PropertiesChanged`, position
//!   jumps as `Seeked`.
//! - No session bus: a warning in the log, the TUI runs on without it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mpris_server::zbus::{self, fdo};
use mpris_server::{LoopStatus, Metadata, PlaybackRate, PlaybackStatus, PlayerInterface, Property, RootInterface, Server, Signal, Time, TrackId, Volume};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::models::Track;
use crate::player::PlayState;
use crate::queue::Repeat;
use crate::tui::app::Control;

pub const BUS_NAME_SUFFIX: &str = "fastui";
pub const SOURCE: &str = "mpris";
const TRACK_PATH: &str = "/org/mpris/MediaPlayer2/fastui/track/";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Position off by more than this from where playback would be: a seek, not drift/jitter.
const SEEK_JUMP_MS: u64 = 1_500;

/// A method call or property write from a D-Bus client.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
    SeekBy { ms: i64 },
    SetPosition { track_id: String, ms: u64 },
    Volume(f64),
    Shuffle(bool),
    Loop(LoopStatus),
}

/// What the bar shows, minus the position.
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub status: PlaybackStatus,
    pub track: Option<Track>,
    pub duration_ms: u64,
    /// Percent; None when the target's volume is fixed/unknown.
    pub volume: Option<u8>,
    pub shuffle: bool,
    pub repeat: Repeat,
}

impl Default for State {
    fn default() -> Self {
        Self { status: PlaybackStatus::Stopped, track: None, duration_ms: 0, volume: None, shuffle: false, repeat: Repeat::Off }
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub state: State,
    pub position_ms: u64,
    pub at: Instant,
}

impl Snapshot {
    fn position_at(&self, now: Instant) -> u64 {
        let p = self.position_ms;
        let p = if self.state.status == PlaybackStatus::Playing { p + now.saturating_duration_since(self.at).as_millis() as u64 } else { p };
        if self.state.duration_ms > 0 { p.min(self.state.duration_ms) } else { p }
    }
}

/// While loading (skip, seek) the previous status stays: no Playing → Paused → Playing flicker
/// in OSDs.
pub fn playback_status(state: &PlayState, previous: PlaybackStatus) -> PlaybackStatus {
    match state {
        PlayState::Playing => PlaybackStatus::Playing,
        PlayState::Paused => PlaybackStatus::Paused,
        PlayState::Stopped => PlaybackStatus::Stopped,
        PlayState::Loading => previous,
    }
}

pub fn loop_status(r: Repeat) -> LoopStatus {
    match r {
        Repeat::Off => LoopStatus::None,
        Repeat::Context => LoopStatus::Playlist,
        Repeat::Track => LoopStatus::Track,
    }
}

pub fn repeat(l: LoopStatus) -> Repeat {
    match l {
        LoopStatus::None => Repeat::Off,
        LoopStatus::Playlist => Repeat::Context,
        LoopStatus::Track => Repeat::Track,
    }
}

/// Object path for a track: Spotify ids are base62, anything else is escaped to stay a valid
/// path element.
pub fn track_path(id: &str) -> String {
    let safe: String = id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!("{TRACK_PATH}{}", if safe.is_empty() { "_" } else { &safe })
}

fn track_id(t: Option<&Track>) -> TrackId {
    t.and_then(|t| TrackId::try_from(track_path(&t.id)).ok()).unwrap_or(TrackId::NO_TRACK)
}

pub fn metadata(state: &State) -> Metadata {
    let Some(t) = &state.track else {
        return Metadata::builder().trackid(TrackId::NO_TRACK).build();
    };
    let mut b = Metadata::builder().trackid(track_id(Some(t))).title(t.title.clone()).album(t.album.clone());
    let artists = artists(t);
    if !artists.is_empty() {
        b = b.artist(artists);
    }
    let length = if state.duration_ms > 0 { state.duration_ms } else { t.duration_ms };
    if length > 0 {
        b = b.length(Time::from_millis(length as i64));
    }
    if let Some(url) = &t.image_url {
        b = b.art_url(url.clone());
    }
    b.other("xesam:url", format!("https://open.spotify.com/track/{}", t.id)).build()
}

fn artists(t: &Track) -> Vec<String> {
    if !t.artist_refs.is_empty() {
        return t.artist_refs.iter().map(|a| a.name.clone()).collect();
    }
    t.artists.split(", ").filter(|a| !a.is_empty()).map(str::to_owned).collect()
}

fn volume(state: &State) -> Volume {
    state.volume.map_or(1.0, |v| v as f64 / 100.0)
}

fn has_track(state: &State) -> bool {
    state.track.is_some()
}

/// Properties that differ between two states, for `PropertiesChanged`.
pub fn changes(old: &State, new: &State) -> Vec<Property> {
    let mut out = Vec::new();
    if old.status != new.status {
        out.push(Property::PlaybackStatus(new.status));
    }
    if old.track != new.track || old.duration_ms != new.duration_ms {
        out.push(Property::Metadata(metadata(new)));
    }
    if old.volume != new.volume {
        out.push(Property::Volume(volume(new)));
    }
    if old.shuffle != new.shuffle {
        out.push(Property::Shuffle(new.shuffle));
    }
    if old.repeat != new.repeat {
        out.push(Property::LoopStatus(loop_status(new.repeat)));
    }
    if has_track(old) != has_track(new) {
        let on = has_track(new);
        out.extend([Property::CanGoNext(on), Property::CanGoPrevious(on), Property::CanPlay(on), Property::CanPause(on)]);
    }
    if can_seek(old) != can_seek(new) {
        out.push(Property::CanSeek(can_seek(new)));
    }
    out
}

fn can_seek(state: &State) -> bool {
    has_track(state) && state.duration_ms > 0
}

/// New position when the same track's position isn't where playback since `old` would have
/// put it (a seek from any source).
pub fn seeked(old: &Snapshot, new: &Snapshot) -> Option<u64> {
    let same = old.state.track.as_ref().map(|t| &t.id) == new.state.track.as_ref().map(|t| &t.id);
    if !same || new.state.track.is_none() {
        return None;
    }
    let expected = old.position_at(new.at);
    (new.position_ms.abs_diff(expected) > SEEK_JUMP_MS).then_some(new.position_ms)
}

/// The playback actions a command comes down to, given what the bar shows now. Empty: nothing
/// to do (already in that state, or not applicable).
pub fn controls(cmd: &Command, state: &State, position_ms: u64) -> Vec<Control> {
    let playing = state.status == PlaybackStatus::Playing;
    match cmd {
        Command::PlayPause => vec![Control::PlayPause],
        Command::Play if !playing => vec![Control::PlayPause],
        // fastui has no stopped-with-a-queue state: Stop pauses, keeping queue and position.
        Command::Pause | Command::Stop if playing => vec![Control::PlayPause],
        Command::Play | Command::Pause | Command::Stop => vec![],
        Command::Next => vec![Control::Next],
        Command::Previous => vec![Control::Previous],
        Command::SeekBy { ms } if has_track(state) && *ms != 0 => vec![Control::SeekBy(*ms)],
        Command::SeekBy { .. } => vec![],
        Command::SetPosition { track_id, ms } => {
            let current = state.track.as_ref().map(|t| track_path(&t.id));
            if current.as_deref() != Some(track_id.as_str()) || (state.duration_ms > 0 && *ms > state.duration_ms) {
                return vec![];
            }
            let delta = *ms as i64 - position_ms as i64;
            if delta == 0 { vec![] } else { vec![Control::SeekBy(delta)] }
        }
        Command::Volume(v) => {
            let Some(cur) = state.volume else { return vec![] };
            let target = (v.clamp(0.0, 1.0) * 100.0).round() as i16;
            let delta = target - cur as i16;
            if delta == 0 { vec![] } else { vec![Control::VolumeBy(delta)] }
        }
        Command::Shuffle(on) if *on != state.shuffle => vec![Control::Shuffle],
        Command::Shuffle(_) => vec![],
        Command::Loop(l) => {
            let target = repeat(*l);
            let mut r = state.repeat;
            let mut out = Vec::new();
            while r != target {
                r = r.cycle();
                out.push(Control::Repeat);
            }
            out
        }
    }
}

enum Emit {
    Props(Vec<Property>),
    Seeked(u64),
}

/// The App's side: snapshot for the getters + what to emit.
pub struct Link {
    shared: Arc<Mutex<Snapshot>>,
    emit: mpsc::UnboundedSender<Emit>,
    last: Option<Snapshot>,
}

impl Link {
    pub fn state(&self) -> State {
        self.last.as_ref().map(|s| s.state.clone()).unwrap_or_default()
    }

    pub fn sync(&mut self, now: Snapshot) {
        if self.emit.is_closed() {
            return;
        }
        if let Some(old) = &self.last {
            let props = changes(&old.state, &now.state);
            if !props.is_empty() {
                debug!("mpris: {} properties changed", props.len());
                let _ = self.emit.send(Emit::Props(props));
            }
            if let Some(ms) = seeked(old, &now) {
                debug!("mpris: seeked to {ms} ms");
                let _ = self.emit.send(Emit::Seeked(ms));
            }
        }
        *self.shared.lock().unwrap_or_else(|e| e.into_inner()) = now.clone();
        self.last = Some(now);
    }
}

/// Claim the bus name in the background; `on_command` hands calls to the App (false: it's gone).
pub fn start(on_command: impl Fn(Command) -> bool + Send + Sync + 'static) -> Link {
    let shared = Arc::new(Mutex::new(Snapshot { state: State::default(), position_ms: 0, at: Instant::now() }));
    let (emit, rx) = mpsc::unbounded_channel();
    let imp = Imp { shared: shared.clone(), on_command: Arc::new(on_command) };
    tokio::spawn(run(imp, rx));
    Link { shared, emit, last: None }
}

async fn run(imp: Imp, mut rx: mpsc::UnboundedReceiver<Emit>) {
    let Some(server) = serve(imp).await else { return };
    info!("mpris: serving as {}", server.bus_name());
    while let Some(e) = rx.recv().await {
        let r = match e {
            Emit::Props(p) => server.properties_changed(p).await,
            Emit::Seeked(ms) => server.emit(Signal::Seeked { position: Time::from_millis(ms as i64) }).await,
        };
        if let Err(e) = r {
            warn!("mpris: signal failed: {e:#}");
        }
    }
}

/// `fastui`, or per the MPRIS spec `fastui.instance<pid>` when another fastui holds the name.
async fn serve(imp: Imp) -> Option<Server<Imp>> {
    let mut last_err = None;
    for name in [BUS_NAME_SUFFIX.to_owned(), format!("{BUS_NAME_SUFFIX}.instance{}", std::process::id())] {
        match tokio::time::timeout(CONNECT_TIMEOUT, Server::new(&name, imp.clone())).await {
            Ok(Ok(s)) => return Some(s),
            Ok(Err(e)) => {
                debug!("mpris: {name} failed: {e:#}");
                last_err = Some(format!("{e:#}"));
            }
            Err(_) => {
                last_err = Some(format!("no answer from the session bus in {} s", CONNECT_TIMEOUT.as_secs()));
                break;
            }
        }
    }
    warn!("mpris: not available (media keys/playerctl won't see fastui): {}", last_err.unwrap_or_default());
    None
}

#[derive(Clone)]
struct Imp {
    shared: Arc<Mutex<Snapshot>>,
    on_command: Arc<dyn Fn(Command) -> bool + Send + Sync>,
}

impl Imp {
    fn snapshot(&self) -> Snapshot {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn state(&self) -> State {
        self.snapshot().state
    }

    fn send(&self, c: Command) -> fdo::Result<()> {
        if (self.on_command)(c) { Ok(()) } else { Err(fdo::Error::Failed("fastui is shutting down".into())) }
    }
}

impl RootInterface for Imp {
    async fn raise(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("a TUI can't raise its terminal".into()))
    }

    async fn quit(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("quit in the TUI".into()))
    }

    async fn can_quit(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn set_fullscreen(&self, _: bool) -> zbus::Result<()> {
        Err(zbus::Error::Unsupported)
    }

    async fn can_set_fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn can_raise(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn has_track_list(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn identity(&self) -> fdo::Result<String> {
        Ok("fastui".into())
    }

    async fn desktop_entry(&self) -> fdo::Result<String> {
        Ok("fastui".into())
    }

    async fn supported_uri_schemes(&self) -> fdo::Result<Vec<String>> {
        Ok(vec![])
    }

    async fn supported_mime_types(&self) -> fdo::Result<Vec<String>> {
        Ok(vec![])
    }
}

impl PlayerInterface for Imp {
    async fn next(&self) -> fdo::Result<()> {
        self.send(Command::Next)
    }

    async fn previous(&self) -> fdo::Result<()> {
        self.send(Command::Previous)
    }

    async fn pause(&self) -> fdo::Result<()> {
        self.send(Command::Pause)
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        self.send(Command::PlayPause)
    }

    async fn stop(&self) -> fdo::Result<()> {
        self.send(Command::Stop)
    }

    async fn play(&self) -> fdo::Result<()> {
        self.send(Command::Play)
    }

    async fn seek(&self, offset: Time) -> fdo::Result<()> {
        self.send(Command::SeekBy { ms: offset.as_millis() })
    }

    async fn set_position(&self, track_id: TrackId, position: Time) -> fdo::Result<()> {
        if position.is_negative() {
            debug!("mpris: SetPosition to a negative position ignored");
            return Ok(());
        }
        self.send(Command::SetPosition { track_id: track_id.as_str().to_owned(), ms: position.as_millis() as u64 })
    }

    async fn open_uri(&self, _: String) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("OpenUri".into()))
    }

    async fn playback_status(&self) -> fdo::Result<PlaybackStatus> {
        Ok(self.state().status)
    }

    async fn loop_status(&self) -> fdo::Result<LoopStatus> {
        Ok(loop_status(self.state().repeat))
    }

    async fn set_loop_status(&self, l: LoopStatus) -> zbus::Result<()> {
        self.send(Command::Loop(l)).map_err(zbus::Error::from)
    }

    async fn rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn set_rate(&self, rate: PlaybackRate) -> zbus::Result<()> {
        debug!("mpris: rate {rate} ignored (always 1.0)");
        Ok(())
    }

    async fn shuffle(&self) -> fdo::Result<bool> {
        Ok(self.state().shuffle)
    }

    async fn set_shuffle(&self, on: bool) -> zbus::Result<()> {
        self.send(Command::Shuffle(on)).map_err(zbus::Error::from)
    }

    async fn metadata(&self) -> fdo::Result<Metadata> {
        Ok(metadata(&self.state()))
    }

    async fn volume(&self) -> fdo::Result<Volume> {
        Ok(volume(&self.state()))
    }

    async fn set_volume(&self, v: Volume) -> zbus::Result<()> {
        self.send(Command::Volume(v)).map_err(zbus::Error::from)
    }

    async fn position(&self) -> fdo::Result<Time> {
        Ok(Time::from_millis(self.snapshot().position_at(Instant::now()) as i64))
    }

    async fn minimum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn maximum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn can_go_next(&self) -> fdo::Result<bool> {
        Ok(has_track(&self.state()))
    }

    async fn can_go_previous(&self) -> fdo::Result<bool> {
        Ok(has_track(&self.state()))
    }

    async fn can_play(&self) -> fdo::Result<bool> {
        Ok(has_track(&self.state()))
    }

    async fn can_pause(&self) -> fdo::Result<bool> {
        Ok(has_track(&self.state()))
    }

    async fn can_seek(&self) -> fdo::Result<bool> {
        Ok(can_seek(&self.state()))
    }

    async fn can_control(&self) -> fdo::Result<bool> {
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track { id: id.into(), title: "Change".into(), artists: "Deftones, Someone".into(), album: "White Pony".into(), album_id: None, image_url: Some("https://i.scdn.co/image/ab67616d0000b273abc".into()), duration_ms: 300_000, artist_refs: vec![] }
    }

    fn playing(id: &str) -> State {
        State { status: PlaybackStatus::Playing, track: Some(track(id)), duration_ms: 300_000, volume: Some(50), shuffle: false, repeat: Repeat::Off }
    }

    #[test]
    fn loop_status_maps_both_ways() {
        for r in [Repeat::Off, Repeat::Context, Repeat::Track] {
            assert_eq!(repeat(loop_status(r)), r);
        }
        assert_eq!(loop_status(Repeat::Context), LoopStatus::Playlist);
        assert_eq!(loop_status(Repeat::Track), LoopStatus::Track);
        assert_eq!(loop_status(Repeat::Off), LoopStatus::None);
    }

    #[test]
    fn loading_keeps_the_previous_status() {
        assert_eq!(playback_status(&PlayState::Loading, PlaybackStatus::Playing), PlaybackStatus::Playing);
        assert_eq!(playback_status(&PlayState::Loading, PlaybackStatus::Paused), PlaybackStatus::Paused);
        assert_eq!(playback_status(&PlayState::Paused, PlaybackStatus::Playing), PlaybackStatus::Paused);
        assert_eq!(playback_status(&PlayState::Stopped, PlaybackStatus::Playing), PlaybackStatus::Stopped);
    }

    #[test]
    fn metadata_has_the_mpris_and_xesam_fields() {
        let m = metadata(&playing("6dGnYIeXmHdcikdzNNDMm2"));
        assert_eq!(m.trackid().unwrap().as_str(), "/org/mpris/MediaPlayer2/fastui/track/6dGnYIeXmHdcikdzNNDMm2");
        assert_eq!(m.title(), Some("Change"));
        assert_eq!(m.album(), Some("White Pony"));
        assert_eq!(m.artist(), Some(vec!["Deftones".to_owned(), "Someone".to_owned()]));
        assert_eq!(m.length(), Some(Time::from_millis(300_000)));
        assert_eq!(m.art_url().as_deref(), Some("https://i.scdn.co/image/ab67616d0000b273abc"));
        assert_eq!(metadata(&State::default()).trackid(), Some(TrackId::NO_TRACK));
    }

    #[test]
    fn track_paths_are_valid_object_paths() {
        assert_eq!(track_path("a:b-c"), "/org/mpris/MediaPlayer2/fastui/track/a_b_c");
        assert!(TrackId::try_from(track_path("")).is_ok());
    }

    #[test]
    fn changes_list_only_what_differs() {
        let a = playing("a");
        assert!(changes(&a, &a).is_empty());
        let mut b = a.clone();
        b.status = PlaybackStatus::Paused;
        b.repeat = Repeat::Track;
        let props = changes(&a, &b);
        assert!(matches!(props[..], [Property::PlaybackStatus(PlaybackStatus::Paused), Property::LoopStatus(LoopStatus::Track)]), "{props:?}");
        let props = changes(&State::default(), &a);
        assert!(props.iter().any(|p| matches!(p, Property::Metadata(_))));
        assert!(props.iter().any(|p| matches!(p, Property::CanGoNext(true))));
    }

    #[test]
    fn seeked_only_on_a_jump_in_the_same_track() {
        let t0 = Instant::now();
        let snap = |state: State, ms: u64, after: u64| Snapshot { state, position_ms: ms, at: t0 + Duration::from_millis(after) };
        let old = snap(playing("a"), 10_000, 0);
        assert_eq!(seeked(&old, &snap(playing("a"), 12_100, 2_000)), None, "playing on");
        assert_eq!(seeked(&old, &snap(playing("a"), 60_000, 2_000)), Some(60_000));
        assert_eq!(seeked(&old, &snap(playing("a"), 0, 2_000)), Some(0), "restart");
        assert_eq!(seeked(&old, &snap(playing("b"), 0, 2_000)), None, "track change");
        let mut paused = playing("a");
        paused.status = PlaybackStatus::Paused;
        assert_eq!(seeked(&snap(paused.clone(), 10_000, 0), &snap(paused, 10_000, 5_000)), None, "paused: no drift");
    }

    #[test]
    fn commands_map_onto_the_playback_keys() {
        let p = playing("a");
        let mut paused = p.clone();
        paused.status = PlaybackStatus::Paused;
        let c = |cmd: Command, s: &State| format!("{:?}", controls(&cmd, s, 10_000));
        assert_eq!(c(Command::Play, &p), "[]");
        assert_eq!(c(Command::Play, &paused), "[PlayPause]");
        assert_eq!(c(Command::Pause, &p), "[PlayPause]");
        assert_eq!(c(Command::Pause, &paused), "[]");
        assert_eq!(c(Command::Stop, &p), "[PlayPause]");
        assert_eq!(c(Command::SeekBy { ms: -5_000 }, &p), "[SeekBy(-5000)]");
        let path = track_path("a");
        assert_eq!(c(Command::SetPosition { track_id: path.clone(), ms: 60_000 }, &p), "[SeekBy(50000)]");
        assert_eq!(c(Command::SetPosition { track_id: track_path("b"), ms: 60_000 }, &p), "[]", "stale track id");
        assert_eq!(c(Command::SetPosition { track_id: path, ms: 400_000 }, &p), "[]", "past the end");
        assert_eq!(c(Command::Volume(0.8), &p), "[VolumeBy(30)]");
        assert_eq!(c(Command::Volume(0.5), &p), "[]");
        let mut fixed = p.clone();
        fixed.volume = None;
        assert_eq!(c(Command::Volume(0.8), &fixed), "[]");
        assert_eq!(c(Command::Shuffle(true), &p), "[Shuffle]");
        assert_eq!(c(Command::Shuffle(false), &p), "[]");
        assert_eq!(c(Command::Loop(LoopStatus::Track), &p), "[Repeat, Repeat]");
        assert_eq!(c(Command::Loop(LoopStatus::None), &p), "[]");
    }
}
