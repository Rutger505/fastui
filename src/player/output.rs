//! Sample buffer between the decoder (engine thread) and the audio output, plus the outputs:
//! cpal (default device: PipeWire/Pulse through ALSA) and a null sink that consumes in real time
//! without a device (VMs, tests).
//!
//! Every chunk carries a segment id (new per track start or seek) and the track frame of its
//! first sample. The consumer publishes the segment + frame it is playing, so the position is
//! what is audible (minus the device's own small buffer), and the engine sees exactly when a
//! gaplessly appended track starts.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tracing::{debug, info, warn};

/// Output format; Spotify's Ogg Vorbis is 44.1 kHz stereo, so no resampling in practice.
pub const CHANNELS: usize = 2;
pub const PREFERRED_RATE: u32 = 44_100;
/// How far the decoder may run ahead of the output.
const BUFFER_SECS: f32 = 0.5;

struct Chunk {
    seg: u64,
    /// Track frame of `data[0]`.
    start_frame: u64,
    /// Interleaved stereo.
    data: Vec<f32>,
}

#[derive(Default)]
struct Inner {
    chunks: VecDeque<Chunk>,
    /// Samples already consumed from the front chunk.
    cursor: usize,
    /// Samples queued, minus the cursor.
    queued: usize,
}

pub struct Buffer {
    inner: Mutex<Inner>,
    capacity: usize,
    pub rate: u32,
    paused: AtomicBool,
    /// f32 bits of the linear output factor.
    volume: AtomicU32,
    /// Segment + frame the output is at (published by the consumer).
    play_seg: AtomicU64,
    play_frame: AtomicU64,
    /// Consumer found no samples while not paused (underrun) since the last check.
    starved: AtomicBool,
}

impl Buffer {
    pub fn new(rate: u32) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            capacity: (rate as f32 * BUFFER_SECS) as usize * CHANNELS,
            rate,
            paused: AtomicBool::new(true),
            volume: AtomicU32::new(1f32.to_bits()),
            play_seg: AtomicU64::new(0),
            play_frame: AtomicU64::new(0),
            starved: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding the lock leaves plain data behind: keep going.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn has_space(&self) -> bool {
        self.lock().queued < self.capacity
    }

    pub fn push(&self, seg: u64, start_frame: u64, data: Vec<f32>) {
        if data.is_empty() {
            return;
        }
        let mut g = self.lock();
        g.queued += data.len();
        g.chunks.push_back(Chunk { seg, start_frame, data });
    }

    /// Drop everything queued (seek, new track, stop) and point the position at `seg`/`frame`.
    pub fn clear(&self, seg: u64, frame: u64) {
        let mut g = self.lock();
        g.chunks.clear();
        g.cursor = 0;
        g.queued = 0;
        self.play_seg.store(seg, Ordering::Release);
        self.play_frame.store(frame, Ordering::Release);
    }

    pub fn is_empty(&self) -> bool {
        self.lock().queued == 0
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn set_volume(&self, factor: f32) {
        self.volume.store(factor.to_bits(), Ordering::Relaxed);
    }

    pub fn position(&self) -> (u64, u64) {
        (self.play_seg.load(Ordering::Acquire), self.play_frame.load(Ordering::Acquire))
    }

    pub fn take_starved(&self) -> bool {
        self.starved.swap(false, Ordering::AcqRel)
    }

    /// Consumer side: fill `out` (interleaved stereo f32), silence when paused or empty.
    pub fn fill(&self, out: &mut [f32]) {
        if self.paused.load(Ordering::Acquire) {
            out.fill(0.0);
            return;
        }
        let vol = f32::from_bits(self.volume.load(Ordering::Relaxed));
        let mut g = self.lock();
        let mut written = 0;
        while written < out.len() {
            let cursor = g.cursor;
            let Some(front) = g.chunks.front() else { break };
            let n = (front.data.len() - cursor).min(out.len() - written);
            for (o, s) in out[written..written + n].iter_mut().zip(&front.data[cursor..cursor + n]) {
                *o = s * vol;
            }
            let (seg, frame) = (front.seg, front.start_frame + ((cursor + n) / CHANNELS) as u64);
            let done = cursor + n == front.data.len();
            written += n;
            g.queued -= n;
            if done {
                g.chunks.pop_front();
                g.cursor = 0;
            } else {
                g.cursor += n;
            }
            self.play_seg.store(seg, Ordering::Release);
            self.play_frame.store(frame, Ordering::Release);
        }
        drop(g);
        if written < out.len() {
            out[written..].fill(0.0);
            self.starved.store(true, Ordering::Release);
        }
    }
}

/// Keeps the output alive; dropping it stops the output thread.
pub struct Output {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Output {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkKind {
    /// Default audio device.
    Device,
    /// Decode and consume in real time without a device.
    Null,
}

/// Start the output, returning the buffer to feed (its `rate` is what the device runs at).
pub fn start(kind: SinkKind) -> Result<(Arc<Buffer>, Output)> {
    match kind {
        SinkKind::Null => start_null(),
        SinkKind::Device => start_cpal(),
    }
}

fn start_null() -> Result<(Arc<Buffer>, Output)> {
    let buf = Buffer::new(PREFERRED_RATE);
    let stop = Arc::new(AtomicBool::new(false));
    let (b, s) = (buf.clone(), stop.clone());
    let thread = std::thread::Builder::new()
        .name("fastui-null-sink".into())
        .spawn(move || {
            const TICK: Duration = Duration::from_millis(20);
            let mut scratch = vec![0f32; (b.rate as usize * CHANNELS) / 50];
            let mut next = Instant::now();
            while !s.load(Ordering::Acquire) {
                b.fill(&mut scratch);
                next += TICK;
                if let Some(wait) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
        })
        .context("spawning the null sink")?;
    info!("audio output: null sink, {} Hz", PREFERRED_RATE);
    Ok((buf, Output { stop, thread: Some(thread) }))
}

/// Pick 44.1 kHz stereo when the device offers it (PipeWire's ALSA default does), else the
/// device default (the engine resamples then).
fn pick_config(device: &cpal::Device) -> Result<cpal::SupportedStreamConfig> {
    let ranges = device.supported_output_configs().context("querying output configs")?;
    let mut fallback = None;
    for r in ranges {
        if r.channels() as usize != CHANNELS {
            continue;
        }
        let ok_format = matches!(r.sample_format(), cpal::SampleFormat::F32 | cpal::SampleFormat::I16);
        if !ok_format {
            continue;
        }
        if let Some(c) = r.try_with_sample_rate(PREFERRED_RATE) {
            if c.sample_format() == cpal::SampleFormat::F32 {
                return Ok(c);
            }
            fallback.get_or_insert(c);
        }
    }
    if let Some(c) = fallback {
        return Ok(c);
    }
    let def = device.default_output_config().context("no default output config")?;
    if def.channels() as usize != CHANNELS {
        bail!("default output has {} channels, need {CHANNELS}", def.channels());
    }
    Ok(def)
}

fn build_stream(device: &cpal::Device, config: &cpal::SupportedStreamConfig, buf: Arc<Buffer>, invalid: Arc<AtomicBool>) -> Result<cpal::Stream> {
    let cfg: cpal::StreamConfig = config.config();
    let err_fn = move |e: cpal::StreamError| {
        if matches!(e, cpal::StreamError::StreamInvalidated | cpal::StreamError::DeviceNotAvailable) {
            invalid.store(true, Ordering::Release);
        }
        warn!("audio output error: {e}");
    };
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_output_stream(&cfg, move |out: &mut [f32], _| buf.fill(out), err_fn, None),
        cpal::SampleFormat::I16 => {
            let mut scratch = Vec::new();
            device.build_output_stream(
                &cfg,
                move |out: &mut [i16], _| {
                    scratch.resize(out.len(), 0f32);
                    buf.fill(&mut scratch);
                    for (o, s) in out.iter_mut().zip(&scratch) {
                        *o = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                    }
                },
                err_fn,
                None,
            )
        }
        f => return Err(anyhow!("unsupported sample format {f:?}")),
    }
    .context("building the output stream")?;
    stream.play().context("starting the output stream")?;
    Ok(stream)
}

fn start_cpal() -> Result<(Arc<Buffer>, Output)> {
    let host = cpal::default_host();
    let device = host.default_output_device().context("no default audio output device")?;
    let config = pick_config(&device)?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|e| format!("<{e}>"));
    let buf = Buffer::new(config.sample_rate());
    let stop = Arc::new(AtomicBool::new(false));
    let invalid = Arc::new(AtomicBool::new(false));
    // cpal::Stream isn't Send on every backend: build and keep it on its own thread.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
    let (b, s) = (buf.clone(), stop.clone());
    let thread = std::thread::Builder::new()
        .name("fastui-audio".into())
        .spawn(move || {
            let mut stream = match build_stream(&device, &config, b.clone(), invalid.clone()) {
                Ok(st) => {
                    let _ = ready_tx.send(Ok(()));
                    Some(st)
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            while !s.load(Ordering::Acquire) {
                std::thread::park_timeout(Duration::from_millis(500));
                if invalid.swap(false, Ordering::AcqRel) {
                    // Device gone or changed (e.g. PipeWire restart): rebuild on the default device.
                    drop(stream.take());
                    let rebuilt = cpal::default_host()
                        .default_output_device()
                        .context("no default audio output device")
                        .and_then(|d| build_stream(&d, &config, b.clone(), invalid.clone()));
                    match rebuilt {
                        Ok(st) => {
                            info!("audio output rebuilt after a device error");
                            stream = Some(st);
                        }
                        Err(e) => {
                            warn!("rebuilding audio output failed, retrying: {e:#}");
                            invalid.store(true, Ordering::Release);
                            std::thread::park_timeout(Duration::from_secs(2));
                        }
                    }
                }
            }
            debug!("audio output thread stopped");
        })
        .context("spawning the audio thread")?;
    ready_rx.recv().context("audio thread died")??;
    info!("audio output: {name}, {} Hz", buf.rate);
    Ok((buf, Output { stop, thread: Some(thread) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_tracks_segment_and_frame() {
        let b = Buffer::new(44_100);
        b.set_paused(false);
        b.push(1, 100, vec![0.5; 8]);
        b.push(2, 0, vec![0.25; 4]);
        let mut out = vec![0f32; 6];
        b.fill(&mut out);
        assert_eq!(b.position(), (1, 103));
        assert_eq!(out, vec![0.5; 6]);
        b.fill(&mut out);
        assert_eq!(b.position(), (2, 2));
        assert_eq!(&out[..2], &[0.5, 0.5]);
        assert_eq!(&out[2..], &[0.25; 4]);
        assert!(!b.take_starved());
        b.fill(&mut out);
        assert!(b.take_starved());
    }

    #[test]
    fn paused_outputs_silence_and_keeps_samples() {
        let b = Buffer::new(44_100);
        b.push(1, 0, vec![1.0; 4]);
        let mut out = vec![9f32; 4];
        b.fill(&mut out);
        assert_eq!(out, vec![0.0; 4]);
        assert!(!b.is_empty());
    }

    #[test]
    fn volume_scales() {
        let b = Buffer::new(44_100);
        b.set_paused(false);
        b.set_volume(0.5);
        b.push(1, 0, vec![1.0; 2]);
        let mut out = vec![0f32; 2];
        b.fill(&mut out);
        assert_eq!(out, vec![0.5; 2]);
    }
}
