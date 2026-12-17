//! Local playback: the core's decrypted Ogg Vorbis → symphonia → cpal (or a null sink).
//!
//! One engine thread owns the decoders; opening a stream (blocks on the network for uncached
//! tracks) runs on short-lived loader threads, so pause/seek/stop stay instant meanwhile.
//! [`Player`] is a cheap handle: methods only send commands; the engine answers with
//! [`PlayerEvent`]s and keeps [`Status`] in a `watch` channel. Gapless: [`Player::preload`] the
//! next track and the engine appends it when the current one ends
//! ([`PlayerEvent::EndOfTrack`] with `next`).
//!
//! Normalisation (Spotify's "Normalize volume"): the core reads the gains from the Spotify header
//! (`TrackStream::normalisation`) and `normalisation_gain` turns them into a factor (album gain in
//! the track's own album context, clamped to the peak). Applied to the decoded PCM, per track.

mod decoder;
mod engine;
pub mod output;
pub mod prefetch;

use std::sync::Arc;

use anyhow::Result;
use fastify_core::FastifyCore;
use tokio::sync::{mpsc, watch};

pub use output::SinkKind;
pub use prefetch::Prefetcher;

use crate::config::NormalisationLevel;
use crate::rules::PlaybackErrorKind;

/// What to play. `source` says who asked (UI key, autoplay, end of track): logged at INFO.
#[derive(Debug, Clone)]
pub struct PlayRequest {
    pub track_id: String,
    /// Known duration (metadata); the stream's own length is used when None.
    pub duration_ms: Option<u64>,
    /// Use the album gain (track plays in its own album context, not queued/autoplay).
    pub album_gain: bool,
    pub start_ms: u64,
    /// Start paused (restored queue: ready before the user presses play).
    pub paused: bool,
    pub source: &'static str,
}

impl PlayRequest {
    pub fn new(track_id: impl Into<String>, source: &'static str) -> Self {
        Self { track_id: track_id.into(), duration_ms: None, album_gain: false, start_ms: 0, paused: false, source }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    /// Opening the stream (network for uncached tracks).
    Loading { track_id: String },
    /// Started, resumed, seeked, or a periodic position tick (every [`TICK_MS`] while playing).
    Playing { track_id: String, position_ms: u64, duration_ms: u64 },
    Paused { track_id: String, position_ms: u64 },
    /// `track_id` finished. `next`: the preloaded track that took over gaplessly; None = playback
    /// stopped, start the next one with [`Player::play`].
    EndOfTrack { track_id: String, next: Option<String> },
    Stopped,
    /// The track can't play (unplayable, network, decode). Playback stopped.
    Error { track_id: String, message: String, kind: PlaybackErrorKind },
}

pub const TICK_MS: u64 = 500;

#[derive(Debug, Clone, Default, PartialEq)]
pub enum PlayState {
    #[default]
    Stopped,
    Loading,
    Playing,
    Paused,
}

/// Latest player state, for rendering (position updates every [`TICK_MS`] while playing).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub state: PlayState,
    pub track_id: Option<String>,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// Applied normalisation, dB (None: off or no data).
    pub gain_db: Option<f32>,
}

pub(crate) enum Command {
    Play(PlayRequest),
    Preload(PlayRequest),
    Pause(&'static str),
    Resume(&'static str),
    Seek(u64, &'static str),
    Stop(&'static str),
    Normalisation(Option<NormalisationLevel>),
    /// A loader thread's result (internal).
    Loaded(Box<engine::Loaded>),
    Shutdown,
}

#[derive(Clone)]
pub struct Player {
    cmd: std::sync::mpsc::Sender<Command>,
    status: watch::Receiver<Status>,
    buffer: Arc<output::Buffer>,
    volume: Arc<std::sync::atomic::AtomicU8>,
}

pub struct PlayerOptions {
    pub sink: SinkKind,
    /// None = normalisation off.
    pub normalisation: Option<NormalisationLevel>,
    /// 0..=100.
    pub volume: u8,
}

impl Player {
    /// Start the output and the engine thread. Events go to the returned receiver (one consumer).
    pub fn start(core: Arc<FastifyCore>, opts: PlayerOptions) -> Result<(Self, mpsc::UnboundedReceiver<PlayerEvent>)> {
        let (buffer, output) = output::start(opts.sink)?;
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (status_tx, status_rx) = watch::channel(Status::default());
        let volume = Arc::new(std::sync::atomic::AtomicU8::new(opts.volume));
        buffer.set_volume(volume_factor(opts.volume));
        engine::spawn(engine::Engine::new(core, buffer.clone(), output, cmd_tx.clone(), cmd_rx, ev_tx, status_tx, opts.normalisation))?;
        Ok((Self { cmd: cmd_tx, status: status_rx, buffer, volume }, ev_rx))
    }

    fn send(&self, c: Command) {
        if self.cmd.send(c).is_err() {
            tracing::error!("player engine is gone, command dropped");
        }
    }

    pub fn play(&self, req: PlayRequest) {
        self.send(Command::Play(req));
    }

    /// Open the next track ahead of time; it continues gaplessly after the current one (or starts
    /// instantly when [`Self::play`] asks for the same id). Replaces an earlier preload.
    pub fn preload(&self, req: PlayRequest) {
        self.send(Command::Preload(req));
    }

    pub fn pause(&self, source: &'static str) {
        self.send(Command::Pause(source));
    }

    pub fn resume(&self, source: &'static str) {
        self.send(Command::Resume(source));
    }

    pub fn seek(&self, position_ms: u64, source: &'static str) {
        self.send(Command::Seek(position_ms, source));
    }

    pub fn stop(&self, source: &'static str) {
        self.send(Command::Stop(source));
    }

    /// 0..=100, applied right away (perceptual curve: factor = (v/100)²).
    pub fn set_volume(&self, volume: u8) {
        let v = volume.min(100);
        let old = self.volume.swap(v, std::sync::atomic::Ordering::Relaxed);
        self.buffer.set_volume(volume_factor(v));
        if old != v {
            tracing::debug!("volume {old} -> {v}");
        }
    }

    pub fn volume(&self) -> u8 {
        self.volume.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Applies from the next track start or seek.
    pub fn set_normalisation(&self, level: Option<NormalisationLevel>) {
        self.send(Command::Normalisation(level));
    }

    /// Latest state; `changed().await` to follow it.
    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    pub fn shutdown(&self) {
        self.send(Command::Shutdown);
    }
}

fn volume_factor(v: u8) -> f32 {
    let x = v.min(100) as f32 / 100.0;
    x * x
}
