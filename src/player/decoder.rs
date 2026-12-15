//! Ogg Vorbis decoding (symphonia) over the core's decrypted [`TrackStream`].

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use fastify_core::TrackStream;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};
use tracing::debug;

use super::output::CHANNELS;

/// Read + Seek over a TrackStream (reads block until the bytes are downloaded).
struct StreamSource {
    stream: Arc<TrackStream>,
    pos: u64,
}

impl Read for StreamSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let max = buf.len().min(u32::MAX as usize) as u32;
        let data = self.stream.read(self.pos, max).map_err(std::io::Error::other)?;
        buf[..data.len()].copy_from_slice(&data);
        self.pos += data.len() as u64;
        Ok(data.len())
    }
}

impl Seek for StreamSource {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let len = self.stream.length() as i128;
        let new = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => len + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if new < 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

impl MediaSource for StreamSource {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.stream.length())
    }
}

pub struct Decoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::Decoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    pub rate: u32,
    /// Frames of the whole track when the container says (Ogg: from the last page).
    pub n_frames: Option<u64>,
    sample_buf: Option<SampleBuffer<f32>>,
    /// After an accurate seek: drop frames before this track frame.
    skip_until: u64,
}

/// One decoded packet, interleaved stereo at the track's rate.
pub struct Packet {
    /// Track frame of the first sample.
    pub frame: u64,
    pub samples: Vec<f32>,
}

impl Decoder {
    pub fn open(stream: Arc<TrackStream>) -> Result<Self> {
        let source = StreamSource { stream, pos: 0 };
        let mss = MediaSourceStream::new(Box::new(source), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        hint.with_extension("ogg");
        let fmt_opts = FormatOptions { enable_gapless: true, ..Default::default() };
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &fmt_opts, &MetadataOptions::default())
            .context("probing the Ogg stream")?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| anyhow!("no audio track in the stream"))?;
        let params = track.codec_params.clone();
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .context("creating the Vorbis decoder")?;
        let rate = params.sample_rate.ok_or_else(|| anyhow!("stream has no sample rate"))?;
        debug!(
            "decoder open: {rate} Hz, {:?} channels, {:?} frames",
            params.channels.map(|c| c.count()),
            params.n_frames
        );
        Ok(Self {
            track_id: track.id,
            format,
            decoder,
            time_base: params.time_base,
            rate,
            n_frames: params.n_frames,
            sample_buf: None,
            skip_until: 0,
        })
    }

    fn ts_to_frame(&self, ts: u64) -> u64 {
        match self.time_base {
            Some(tb) if !(tb.numer == 1 && tb.denom == self.rate) => {
                let t = tb.calc_time(ts);
                ((t.seconds as f64 + t.frac) * self.rate as f64) as u64
            }
            _ => ts,
        }
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.n_frames.map(|n| n * 1000 / self.rate as u64)
    }

    /// Next packet; None at the end of the stream.
    pub fn next(&mut self) -> Result<Option<Packet>> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(SymError::ResetRequired) => return Ok(None),
                Err(e) => return Err(anyhow::Error::new(e).context("reading the next Ogg packet")),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let frame = self.ts_to_frame(packet.ts());
            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymError::DecodeError(e)) => {
                    // Corrupt packet: skipping it is what symphonia recommends.
                    debug!("skipping undecodable packet at frame {frame}: {e}");
                    continue;
                }
                Err(e) => return Err(anyhow::Error::new(e).context("decoding a Vorbis packet")),
            };
            let spec = *decoded.spec();
            let channels = spec.channels.count();
            if decoded.frames() == 0 {
                continue;
            }
            let sb = match &mut self.sample_buf {
                Some(sb) if sb.capacity() >= decoded.capacity() * channels => sb,
                _ => self.sample_buf.insert(SampleBuffer::new(decoded.capacity() as u64, spec)),
            };
            sb.copy_interleaved_ref(decoded);
            let mut samples = to_stereo(sb.samples(), channels);
            let mut frame = frame;
            if frame < self.skip_until {
                let drop_frames = ((self.skip_until - frame) as usize).min(samples.len() / CHANNELS);
                samples.drain(..drop_frames * CHANNELS);
                frame += drop_frames as u64;
                if samples.is_empty() {
                    continue;
                }
            }
            return Ok(Some(Packet { frame, samples }));
        }
    }

    /// Seek to `ms`; returns the track frame playback continues at.
    pub fn seek(&mut self, ms: u64) -> Result<u64> {
        let time = Time::new(ms / 1000, (ms % 1000) as f64 / 1000.0);
        let seeked = self
            .format
            .seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track_id) })
            .with_context(|| format!("seeking to {ms} ms"))?;
        self.decoder.reset();
        self.skip_until = self.ts_to_frame(seeked.required_ts);
        debug!(
            "seek {ms} ms: required frame {}, landed at {}",
            self.skip_until,
            self.ts_to_frame(seeked.actual_ts)
        );
        Ok(self.skip_until)
    }
}

fn to_stereo(interleaved: &[f32], channels: usize) -> Vec<f32> {
    match channels {
        2 => interleaved.to_vec(),
        1 => interleaved.iter().flat_map(|&s| [s, s]).collect(),
        n => interleaved.chunks_exact(n).flat_map(|f| [f[0], f[1]]).collect(),
    }
}

/// Linear resampler for devices that won't run at the track's rate. Stateful across packets.
pub struct Resampler {
    from: u32,
    to: u32,
    /// Position in input frames, relative to the start of `prev` + current packet.
    pos: f64,
    prev: [f32; CHANNELS],
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { from, to, pos: 0.0, prev: [0.0; CHANNELS] }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let frames = input.len() / CHANNELS;
        if frames == 0 {
            return Vec::new();
        }
        let step = self.from as f64 / self.to as f64;
        let mut out = Vec::with_capacity((frames as f64 / step) as usize * CHANNELS + CHANNELS);
        // Frame index -1 = `prev` (last frame of the previous packet).
        let at = |i: isize, c: usize, prev: &[f32; CHANNELS]| if i < 0 { prev[c] } else { input[i as usize * CHANNELS + c] };
        while self.pos < frames as f64 - 1.0 {
            let i = self.pos.floor() as isize;
            let t = (self.pos - i as f64) as f32;
            for c in 0..CHANNELS {
                let a = at(i, c, &self.prev);
                let b = at(i + 1, c, &self.prev);
                out.push(a + (b - a) * t);
            }
            self.pos += step;
        }
        self.pos -= frames as f64;
        self.prev.copy_from_slice(&input[(frames - 1) * CHANNELS..frames * CHANNELS]);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_is_duplicated() {
        assert_eq!(to_stereo(&[0.1, 0.2], 1), vec![0.1, 0.1, 0.2, 0.2]);
        assert_eq!(to_stereo(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 3), vec![1.0, 2.0, 4.0, 5.0]);
    }

    #[test]
    fn resampler_keeps_length_ratio() {
        let mut r = Resampler::new(44_100, 48_000);
        let input = vec![0.5f32; 44_100 * CHANNELS / 10];
        let mut total = 0;
        for _ in 0..10 {
            let out = r.process(&input);
            assert!(out.iter().all(|s| (s - 0.5).abs() < 1e-6));
            total += out.len() / CHANNELS;
        }
        assert!((total as i64 - 48_000).abs() <= 2, "{total}");
    }
}
