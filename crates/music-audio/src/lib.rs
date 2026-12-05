//! Streaming FLAC playback into 48 kHz stereo float PCM.

mod encoder;
mod flac;
mod gain;

use std::io;

use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};

pub use encoder::{EncodeError, OpusEncoder, FRAME_SAMPLES, MAX_PACKET_BYTES};
pub use flac::RangeReader;
pub use gain::Gain;

const OUTPUT_RATE: usize = 48_000;

/// Decoder and resampler for one current track.
pub struct Playback {
    track: flac::Track,
    resample: Option<Fft<f32>>,
    pending: Vec<f32>,
    input_frames: u64,
    output_frames: u64,
    delay: usize,
}

impl Playback {
    /// Open a track using incremental range reads.
    pub fn open(reader: impl RangeReader + 'static) -> io::Result<Self> {
        let track = flac::Track::open(reader)?;
        let rate = track.rate as usize;
        let resample = if rate == OUTPUT_RATE {
            None
        } else {
            let fft = Fft::new(rate, OUTPUT_RATE, rate / 50, 2, FixedSync::Both);
            Some(fft.map_err(io::Error::other)?)
        };
        let delay = resample.as_ref().map_or(0, Resampler::output_delay);
        Ok(Self {
            track,
            resample,
            pending: Vec::new(),
            input_frames: 0,
            output_frames: 0,
            delay,
        })
    }

    /// Seek to a zero-based source frame and reset the filter history.
    /// The gain and duck envelope carry across seeks. Reopen the track if
    /// rebuilding the demuxer fails, or seek again after other read or seek errors.
    pub fn seek(&mut self, source_frame: u64) -> io::Result<()> {
        self.pending.clear();
        self.input_frames = 0;
        self.output_frames = 0;
        if let Some(resample) = &mut self.resample {
            resample.reset();
            self.delay = resample.output_delay();
        }
        self.track.seek(source_frame)
    }

    /// Gain controls for source PCM, applied before resampling.
    pub fn gain(&mut self) -> &mut Gain {
        &mut self.track.gain
    }

    /// Rate used by source-frame offsets passed to [Self::seek].
    pub fn source_rate(&self) -> u32 {
        self.track.rate
    }

    /// Source frame count when the FLAC header declares one.
    pub fn source_frames(&self) -> Option<u64> {
        self.track.end.and_then(|end| u64::try_from(end).ok())
    }

    /// Sample bit depth from the source FLAC stream.
    pub fn source_bits_per_sample(&self) -> Option<u32> {
        self.track.bits_per_sample
    }

    /// Replace `output` with the next interleaved stereo chunk. Returns false
    /// at end of track, after all real samples have cleared the resampler.
    pub fn read(&mut self, output: &mut Vec<f32>) -> io::Result<bool> {
        output.clear();
        let Some(resample) = &mut self.resample else {
            return self.track.append(output);
        };
        let chunk = resample.input_frames_next();
        while self.pending.len() < chunk * 2 {
            let previous = self.pending.len();
            if !self.track.append(&mut self.pending)? {
                break;
            }
            self.input_frames += ((self.pending.len() - previous) / 2) as u64;
        }

        let target = (self.input_frames * OUTPUT_RATE as u64).div_ceil(u64::from(self.track.rate));
        let remaining = target - self.output_frames;
        if remaining == 0 {
            return Ok(false);
        }

        let available = (self.pending.len() / 2).min(chunk);
        let input = InterleavedSlice::new(&self.pending, 2, available).map_err(io::Error::other)?;
        let capacity = resample.output_frames_next();
        output.resize(capacity * 2, 0.0);
        let mut dest = InterleavedSlice::new_mut(output, 2, capacity).map_err(io::Error::other)?;
        let index = Indexing::new().partial_len(available);
        let (_, written) = resample
            .process_into_buffer(&input, &mut dest, Some(&index))
            .map_err(io::Error::other)?;
        self.pending.drain(..available * 2);

        let skip = written.min(self.delay);
        self.delay -= skip;
        let keep = (remaining.min((written - skip) as u64)) as usize;
        output.truncate((skip + keep) * 2);
        output.drain(..skip * 2);
        self.output_frames += keep as u64;
        Ok(true)
    }
}
