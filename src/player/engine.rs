//! The engine thread: commands in, decoded PCM into the output buffer, events out.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fastify_core::{CoreError, FastifyCore, NormalisationData, normalisation_gain};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

use super::decoder::{Decoder, Resampler};
use super::output::{Buffer, Output};
use super::{Command, PlayRequest, PlayState, PlayerEvent, Status, TICK_MS};
use crate::config::NormalisationLevel;
use crate::rules::PlaybackErrorKind;

/// Poll interval while playing with a full buffer or nothing to decode.
const IDLE: Duration = Duration::from_millis(20);
/// Packets decoded per loop turn before checking commands again (~ 0.1 s of audio).
const PACKETS_PER_TURN: usize = 8;

/// A loader thread's result.
pub(crate) struct Loaded {
    req_no: u64,
    request: PlayRequest,
    result: Result<Opened>,
}

struct Opened {
    decoder: Decoder,
    norm: Option<NormalisationData>,
    cached: bool,
    open_ms: u128,
}

/// One track in the buffer. Decoding happens on the newest; the oldest is (usually) audible.
struct Active {
    request: PlayRequest,
    seg: u64,
    decoder: Decoder,
    norm: Option<NormalisationData>,
    factor: f32,
    gain_db: Option<f32>,
    duration_ms: u64,
    resampler: Option<Resampler>,
    /// Decoder hit the end of the stream.
    done: bool,
}

pub(crate) struct Engine {
    core: Arc<FastifyCore>,
    buffer: Arc<Buffer>,
    _output: Output,
    cmd_tx: Sender<Command>,
    cmd_rx: Receiver<Command>,
    events: mpsc::UnboundedSender<PlayerEvent>,
    status: watch::Sender<Status>,
    normalisation: Option<NormalisationLevel>,
    seg_counter: u64,
    req_counter: u64,
    segs: VecDeque<Active>,
    /// Play request whose stream is loading (loader number, the request to start with).
    pending: Option<(u64, PlayRequest)>,
    /// Preload request loading / loaded.
    preload_pending: Option<(u64, String)>,
    next: Option<(PlayRequest, Opened)>,
    paused: bool,
    last_tick: Instant,
    underruns: u32,
}

pub(crate) fn spawn(engine: Engine) -> Result<()> {
    std::thread::Builder::new()
        .name("fastui-player".into())
        .spawn(move || engine.run())
        .context("spawning the player thread")?;
    Ok(())
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        core: Arc<FastifyCore>,
        buffer: Arc<Buffer>,
        output: Output,
        cmd_tx: Sender<Command>,
        cmd_rx: Receiver<Command>,
        events: mpsc::UnboundedSender<PlayerEvent>,
        status: watch::Sender<Status>,
        normalisation: Option<NormalisationLevel>,
    ) -> Self {
        Self {
            core,
            buffer,
            _output: output,
            cmd_tx,
            cmd_rx,
            events,
            status,
            normalisation,
            seg_counter: 0,
            req_counter: 0,
            segs: VecDeque::new(),
            pending: None,
            preload_pending: None,
            next: None,
            paused: true,
            last_tick: Instant::now(),
            underruns: 0,
        }
    }

    fn emit(&self, e: PlayerEvent) {
        // No receiver (headless command finished): nothing to tell.
        let _ = self.events.send(e);
    }

    fn run(mut self) {
        debug!("player engine started, output {} Hz", self.buffer.rate);
        // Nothing happened last turn. The output can still consume a last piece right after a pause,
        // so only block once a turn without commands has looked at the position.
        let mut settled = false;
        loop {
            let cmd = if self.can_decode() {
                match self.cmd_rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                }
            } else if settled && (self.paused || self.segs.is_empty()) {
                match self.cmd_rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => break,
                }
            } else {
                match self.cmd_rx.recv_timeout(IDLE) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            };
            settled = cmd.is_none();
            if let Some(c) = cmd {
                if matches!(c, Command::Shutdown) {
                    debug!("player engine shutting down");
                    break;
                }
                self.handle(c);
            }
            self.decode();
            self.track_progress();
        }
        self.buffer.set_paused(true);
    }

    fn can_decode(&self) -> bool {
        let more = match self.segs.back() {
            Some(a) => !a.done || (self.segs.len() == 1 && self.next.is_some()),
            None => false,
        };
        more && self.buffer.has_space()
    }

    fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Play(req) => self.play(req),
            Command::Preload(req) => self.preload(req),
            Command::Pause(source) => {
                let Some(id) = self.audible_id() else {
                    debug!("pause from {source} ignored: nothing playing");
                    return;
                };
                if self.paused {
                    debug!("pause from {source} ignored: already paused");
                    return;
                }
                self.paused = true;
                self.buffer.set_paused(true);
                let pos = self.position_ms();
                info!("pause {id} at {pos} ms ({source})");
                self.set_status(PlayState::Paused);
                self.emit(PlayerEvent::Paused { track_id: id, position_ms: pos });
            }
            Command::Resume(source) => {
                let Some(id) = self.audible_id() else {
                    debug!("resume from {source} ignored: nothing loaded");
                    return;
                };
                if !self.paused {
                    debug!("resume from {source} ignored: already playing");
                    return;
                }
                self.paused = false;
                self.buffer.set_paused(false);
                let pos = self.position_ms();
                info!("resume {id} at {pos} ms ({source})");
                self.set_status(PlayState::Playing);
                self.emit(PlayerEvent::Playing { track_id: id, position_ms: pos, duration_ms: self.audible_duration() });
            }
            Command::Seek(ms, source) => self.seek(ms, source),
            Command::Stop(source) => {
                if self.segs.is_empty() && self.pending.is_none() {
                    debug!("stop from {source}: already stopped");
                } else {
                    info!("stop ({source})");
                }
                self.stop_all();
                self.emit(PlayerEvent::Stopped);
            }
            Command::Normalisation(level) => {
                info!("normalisation {:?} -> {level:?} (from the next track or seek)", self.normalisation);
                self.normalisation = level;
            }
            Command::Loaded(l) => self.loaded(*l),
            Command::Shutdown => {}
        }
    }

    fn stop_all(&mut self) {
        self.segs.clear();
        self.pending = None;
        self.paused = true;
        self.buffer.set_paused(true);
        self.seg_counter += 1;
        self.buffer.clear(self.seg_counter, 0);
        self.status.send_modify(|s| {
            s.state = PlayState::Stopped;
            s.track_id = None;
            s.position_ms = 0;
            s.duration_ms = 0;
            s.gain_db = None;
        });
    }

    fn play(&mut self, req: PlayRequest) {
        let id = req.track_id.clone();
        self.stop_all();
        self.req_counter += 1;
        let req_no = self.req_counter;
        // Preloaded (or preloading) the same track: use it.
        if let Some((nreq, opened)) = self.next.take() {
            if nreq.track_id == id {
                info!("play {id} ({}): preloaded", req.source);
                let mut opened = opened;
                if let Err(e) = opened.decoder.seek(req.start_ms) {
                    warn!("seeking preloaded {id} to {} ms failed: {e:#}", req.start_ms);
                    self.fail(&id, e);
                    return;
                }
                self.start(req, opened);
                return;
            }
            debug!("dropping preloaded {} (playing {id} instead)", nreq.track_id);
        }
        let from = if req.start_ms > 0 { format!(" from {} ms", req.start_ms) } else { String::new() };
        // Still preloading the same track: wait for that load instead of opening it twice.
        let req_no = match self.preload_pending.take() {
            Some((n, pid)) if pid == id => {
                info!("play {id} ({}){from}: preload in progress", req.source);
                n
            }
            other => {
                self.preload_pending = other;
                info!("play {id} ({}){from}", req.source);
                self.spawn_loader(req_no, req.clone());
                req_no
            }
        };
        let (duration_ms, start_ms) = (req.duration_ms, req.start_ms);
        self.pending = Some((req_no, req));
        self.status.send_modify(|s| {
            s.state = PlayState::Loading;
            s.track_id = Some(id.clone());
            s.position_ms = start_ms;
            s.duration_ms = duration_ms.unwrap_or(0);
        });
        self.emit(PlayerEvent::Loading { track_id: id });
    }

    fn preload(&mut self, req: PlayRequest) {
        let id = &req.track_id;
        let already = self.next.as_ref().is_some_and(|(r, _)| &r.track_id == id)
            || self.preload_pending.as_ref().is_some_and(|(_, p)| p == id)
            || self.segs.iter().skip(1).any(|a| &a.request.track_id == id);
        if already {
            debug!("preload {id}: already there");
            return;
        }
        // A different next track appended gaplessly but not audible yet: take it back out.
        if self.segs.len() > 1 {
            self.unappend_next();
        }
        if let Some((r, _)) = self.next.take() {
            debug!("preload {id} replaces {}", r.track_id);
        }
        self.req_counter += 1;
        debug!("preload {id} ({})", req.source);
        self.preload_pending = Some((self.req_counter, id.clone()));
        self.spawn_loader(self.req_counter, req);
    }

    /// Drop tracks appended after the audible one (their samples leave the buffer with a new
    /// segment for the audible track at its current position).
    fn unappend_next(&mut self) {
        let pos = self.position_ms();
        while self.segs.len() > 1 {
            let a = self.segs.pop_back().expect("len > 1");
            debug!("un-appending {} (queue changed)", a.request.track_id);
        }
        let ms = pos;
        self.restart_audible_at(ms);
    }

    fn spawn_loader(&self, req_no: u64, request: PlayRequest) {
        let core = self.core.clone();
        let tx = self.cmd_tx.clone();
        let spawned = std::thread::Builder::new().name("fastui-loader".into()).spawn(move || {
            let t = Instant::now();
            let result = (|| -> Result<Opened> {
                let stream = match core.open_track(request.track_id.clone()) {
                    // fastify-core's KeyStore::put uses one tmp file name per track: two
                    // concurrent first opens (prefetch + preload) race on the rename and one
                    // gets ENOENT although the key landed. The retry then finds the key.
                    Err(CoreError::Other { msg }) => {
                        debug!("opening {} failed ({msg}), retrying once", request.track_id);
                        std::thread::sleep(Duration::from_millis(100));
                        core.open_track(request.track_id.clone())
                    }
                    r => r,
                }
                .with_context(|| format!("opening track {}", request.track_id))?;
                let cached = stream.is_cached();
                let norm = match stream.normalisation() {
                    Ok(n) => n,
                    Err(e) => {
                        warn!("normalisation header of {} unreadable, gain 1: {e:#}", request.track_id);
                        None
                    }
                };
                let mut decoder = Decoder::open(stream)?;
                if request.start_ms > 0 {
                    decoder.seek(request.start_ms)?;
                }
                Ok(Opened { decoder, norm, cached, open_ms: t.elapsed().as_millis() })
            })();
            if tx.send(Command::Loaded(Box::new(Loaded { req_no, request, result }))).is_err() {
                debug!("loader finished after the engine stopped");
            }
        });
        if let Err(e) = spawned {
            error!("spawning a loader thread failed: {e:#}");
        }
    }

    fn loaded(&mut self, l: Loaded) {
        let id = l.request.track_id.clone();
        if self.pending.as_ref().is_some_and(|(n, _)| *n == l.req_no) {
            let (_, request) = self.pending.take().expect("checked");
            match l.result {
                // Loaded as a preload (from 0): the play request may want another position.
                Ok(mut o) if request.start_ms != l.request.start_ms => match o.decoder.seek(request.start_ms) {
                    Ok(_) => self.start(request, o),
                    Err(e) => self.fail(&id, e),
                },
                Ok(o) => self.start(request, o),
                Err(e) => self.fail(&id, e),
            }
        } else if self.preload_pending.as_ref().is_some_and(|(n, _)| *n == l.req_no) {
            self.preload_pending = None;
            match l.result {
                Ok(o) => {
                    debug!("preloaded {id} in {} ms (cached {})", o.open_ms, o.cached);
                    self.next = Some((l.request, o));
                }
                // Not fatal: play() opens it again when it's due and reports then.
                Err(e) => warn!("preloading {id} failed: {e:#}"),
            }
        } else {
            debug!("dropping stale load of {id} (#{})", l.req_no);
        }
    }

    fn fail(&mut self, id: &str, e: anyhow::Error) {
        let kind = error_kind(&e);
        // Unavailable (region, removed) is Spotify's answer, not a failure here: no warn-level line, so no log upload.
        if kind == PlaybackErrorKind::Unavailable {
            info!("playback of {id}: unavailable: {e:#}");
        } else {
            error!("playback of {id} failed ({kind:?}): {e:#}");
        }
        self.stop_all();
        self.emit(PlayerEvent::Error { track_id: id.to_string(), message: format!("{e:#}"), kind });
    }

    fn gain(&self, norm: Option<NormalisationData>, album: bool, id: &str) -> (f32, Option<f32>) {
        let Some(level) = self.normalisation else { return (1.0, None) };
        let Some(data) = norm else {
            warn!("no usable normalisation data for {id}: gain 1");
            return (1.0, None);
        };
        let g = normalisation_gain(data, album, level.into());
        debug!("normalisation {id}: {:+.2} dB (album {}, clamped {}, level {level:?})", g.gain_db, g.album, g.clamped);
        (g.factor, Some(g.gain_db))
    }

    fn make_active(&mut self, request: PlayRequest, o: Opened) -> Active {
        let (factor, gain_db) = self.gain(o.norm, request.album_gain, &request.track_id);
        let duration_ms = request.duration_ms.or(o.decoder.duration_ms()).unwrap_or(0);
        let resampler = (o.decoder.rate != self.buffer.rate).then(|| {
            debug!("resampling {} -> {} Hz", o.decoder.rate, self.buffer.rate);
            Resampler::new(o.decoder.rate, self.buffer.rate)
        });
        self.seg_counter += 1;
        Active {
            request,
            seg: self.seg_counter,
            decoder: o.decoder,
            norm: o.norm,
            factor,
            gain_db,
            duration_ms,
            resampler,
            done: false,
        }
    }

    fn start(&mut self, request: PlayRequest, o: Opened) {
        let (cached, open_ms) = (o.cached, o.open_ms);
        let start_ms = request.start_ms;
        let paused = request.paused;
        let a = self.make_active(request, o);
        let id = a.request.track_id.clone();
        info!(
            "playing {id}: {} in {open_ms} ms, {} ms long, gain {}{}",
            if cached { "cache" } else { "stream" },
            a.duration_ms,
            a.gain_db.map(|g| format!("{g:+.2} dB")).unwrap_or_else(|| "off".into()),
            if paused { ", paused" } else { "" }
        );
        let frame = start_ms * self.buffer.rate as u64 / 1000;
        self.buffer.clear(a.seg, frame);
        let duration_ms = a.duration_ms;
        let gain_db = a.gain_db;
        self.segs.clear();
        self.segs.push_back(a);
        self.paused = paused;
        self.buffer.set_paused(paused);
        self.status.send_modify(|s| {
            s.state = if paused { PlayState::Paused } else { PlayState::Playing };
            s.track_id = Some(id.clone());
            s.position_ms = start_ms;
            s.duration_ms = duration_ms;
            s.gain_db = gain_db;
        });
        self.last_tick = Instant::now();
        self.emit(if paused {
            PlayerEvent::Paused { track_id: id, position_ms: start_ms }
        } else {
            PlayerEvent::Playing { track_id: id, position_ms: start_ms, duration_ms }
        });
    }

    fn seek(&mut self, ms: u64, source: &'static str) {
        let Some(id) = self.audible_id() else {
            debug!("seek from {source} ignored: nothing playing");
            return;
        };
        let ms = match self.audible_duration() {
            0 => ms,
            d => ms.min(d),
        };
        info!("seek {id} to {ms} ms ({source})");
        // Tracks appended after the audible one go back to being preloaded, from their start.
        while self.segs.len() > 1 {
            let mut a = self.segs.pop_back().expect("len > 1");
            match a.decoder.seek(0) {
                Ok(_) => {
                    let o = Opened { decoder: a.decoder, norm: a.norm, cached: true, open_ms: 0 };
                    self.next = Some((a.request, o));
                }
                Err(e) => warn!("rewinding appended {} failed, dropped: {e:#}", a.request.track_id),
            }
        }
        self.restart_audible_at(ms);
    }

    /// Seek the (only) active track's decoder to `ms` under a new segment.
    fn restart_audible_at(&mut self, ms: u64) {
        let Some(mut a) = self.segs.pop_front() else { return };
        let id = a.request.track_id.clone();
        match a.decoder.seek(ms) {
            Ok(_) => {
                self.seg_counter += 1;
                a.seg = self.seg_counter;
                a.done = false;
                if let Some(r) = &mut a.resampler {
                    *r = Resampler::new(a.decoder.rate, self.buffer.rate);
                }
                (a.factor, a.gain_db) = self.gain(a.norm, a.request.album_gain, &id);
                self.buffer.clear(a.seg, ms * self.buffer.rate as u64 / 1000);
                let duration = a.duration_ms;
                self.segs.push_back(a);
                self.status.send_modify(|s| s.position_ms = ms);
                self.last_tick = Instant::now();
                if self.paused {
                    self.emit(PlayerEvent::Paused { track_id: id, position_ms: ms });
                } else {
                    self.emit(PlayerEvent::Playing { track_id: id, position_ms: ms, duration_ms: duration });
                }
            }
            Err(e) => self.fail(&id, e),
        }
    }

    /// Decode a few packets of the newest track into the buffer; append the preloaded track when
    /// it ends.
    fn decode(&mut self) {
        for _ in 0..PACKETS_PER_TURN {
            if !self.buffer.has_space() {
                return;
            }
            let rate = self.buffer.rate as u64;
            let Some(a) = self.segs.back_mut() else { return };
            if a.done {
                if self.segs.len() == 1
                    && let Some((req, o)) = self.next.take()
                {
                    let next = self.make_active(req, o);
                    debug!("appending {} gaplessly", next.request.track_id);
                    self.segs.push_back(next);
                    continue;
                }
                return;
            }
            match a.decoder.next() {
                Ok(Some(p)) => {
                    let mut samples = match &mut a.resampler {
                        Some(r) => r.process(&p.samples),
                        None => p.samples,
                    };
                    if a.factor != 1.0 {
                        for s in &mut samples {
                            *s *= a.factor;
                        }
                    }
                    let frame = p.frame * rate / a.decoder.rate as u64;
                    self.buffer.push(a.seg, frame, samples);
                }
                Ok(None) => {
                    debug!("decoder reached the end of {}", a.request.track_id);
                    a.done = true;
                }
                Err(e) => {
                    let id = a.request.track_id.clone();
                    self.fail(&id, e);
                    return;
                }
            }
        }
    }

    fn audible_id(&self) -> Option<String> {
        self.segs.front().map(|a| a.request.track_id.clone())
    }

    fn audible_duration(&self) -> u64 {
        self.segs.front().map(|a| a.duration_ms).unwrap_or(0)
    }

    fn position_ms(&self) -> u64 {
        let (_, frame) = self.buffer.position();
        frame * 1000 / self.buffer.rate as u64
    }

    fn set_status(&self, state: PlayState) {
        let pos = self.position_ms();
        self.status.send_modify(|s| {
            s.state = state;
            s.position_ms = pos;
        });
    }

    /// Gapless transitions, end of track, position ticks, underruns.
    fn track_progress(&mut self) {
        if self.segs.is_empty() {
            return;
        }
        let (seg, _) = self.buffer.position();
        // The output moved into an appended track.
        if self.segs.len() > 1 && self.segs.iter().skip(1).any(|a| a.seg == seg) {
            while self.segs.front().is_some_and(|a| a.seg != seg) {
                let old = self.segs.pop_front().expect("non-empty");
                let new = self.segs.front().expect("seg found");
                info!("track {} ended, {} continues gaplessly", old.request.track_id, new.request.track_id);
                let (id, dur, gain) = (new.request.track_id.clone(), new.duration_ms, new.gain_db);
                self.emit(PlayerEvent::EndOfTrack { track_id: old.request.track_id, next: Some(id.clone()) });
                self.status.send_modify(|s| {
                    s.track_id = Some(id.clone());
                    s.duration_ms = dur;
                    s.gain_db = gain;
                });
                self.emit(PlayerEvent::Playing { track_id: id, position_ms: self.position_ms(), duration_ms: dur });
            }
        }
        // Last track fully played out.
        if self.segs.len() == 1 && self.segs[0].done && self.buffer.is_empty() {
            let a = self.segs.pop_front().expect("len 1");
            info!("track {} ended, nothing preloaded", a.request.track_id);
            self.stop_all();
            self.emit(PlayerEvent::EndOfTrack { track_id: a.request.track_id, next: None });
            return;
        }
        if self.paused {
            return;
        }
        if self.buffer.take_starved() {
            self.underruns += 1;
            if self.underruns == 1 || self.underruns.is_multiple_of(50) {
                debug!("output underrun (x{}) on {}", self.underruns, self.audible_id().unwrap_or_default());
            }
        }
        if self.last_tick.elapsed() >= Duration::from_millis(TICK_MS) {
            self.last_tick = Instant::now();
            let pos = self.position_ms();
            let (id, dur) = (self.audible_id().unwrap_or_default(), self.audible_duration());
            self.status.send_modify(|s| s.position_ms = pos);
            self.emit(PlayerEvent::Playing { track_id: id, position_ms: pos, duration_ms: dur });
        }
    }
}

/// Unavailable: the core found no playable file or no such track, retrying won't help. Anything
/// else (network, CDN, a stream cut off mid-decode) might work on the next try.
fn error_kind(e: &anyhow::Error) -> PlaybackErrorKind {
    let unavailable = e
        .chain()
        .filter_map(|c| c.downcast_ref::<CoreError>())
        .any(|c| matches!(c, CoreError::Unplayable { .. } | CoreError::NotFound { .. }));
    if unavailable { PlaybackErrorKind::Unavailable } else { PlaybackErrorKind::Transient }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unplayable_and_unknown_tracks_are_unavailable_the_rest_transient() {
        let open = |e: CoreError| Err::<(), _>(e).context("opening track t1").unwrap_err();
        assert_eq!(error_kind(&open(CoreError::Unplayable { msg: "no Ogg Vorbis file".into() })), PlaybackErrorKind::Unavailable);
        assert_eq!(error_kind(&open(CoreError::NotFound { msg: "invalid track id".into() })), PlaybackErrorKind::Unavailable);
        assert_eq!(error_kind(&open(CoreError::Network { msg: "timeout".into() })), PlaybackErrorKind::Transient);
        assert_eq!(error_kind(&open(CoreError::Other { msg: "ENOENT".into() })), PlaybackErrorKind::Transient);
        assert_eq!(error_kind(&anyhow::anyhow!("decoding a Vorbis packet")), PlaybackErrorKind::Transient);
    }
}
