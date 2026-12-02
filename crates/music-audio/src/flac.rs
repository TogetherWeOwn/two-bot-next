use std::io::{self, Read, Seek, SeekFrom};

use symphonia::{
    core::{
        codecs::audio::AudioDecoder,
        formats::{FormatReader, SeekMode, SeekTo},
        io::{MediaSource, MediaSourceStream},
        units::Timestamp,
    },
    default::{codecs::FlacDecoder, formats::FlacReader},
};

/// A random-access source for one immutable, currently playing FLAC stream.
pub trait RangeReader: Send + Sync {
    /// Length in bytes, stable for the lifetime of the reader.
    fn byte_len(&self) -> u64;

    /// Read at most `buffer.len()` bytes. A zero-byte read before EOF is an error.
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize>;
}

struct RangeSource<R> {
    reader: R,
    offset: u64,
    length: u64,
}

impl<R: RangeReader> Read for RangeSource<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let available = self.length.saturating_sub(self.offset);
        let limit = available.min(buffer.len() as u64) as usize;
        if limit == 0 {
            return Ok(0);
        }
        let count = self.reader.read_at(self.offset, &mut buffer[..limit])?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if count > limit {
            return Err(io::Error::other("range returned too many bytes"));
        }
        self.offset += count as u64;
        Ok(count)
    }
}

impl<R: RangeReader> Seek for RangeSource<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let offset = match position {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::Current(delta) => self.offset.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        };
        self.offset = offset.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.offset)
    }
}

impl<R: RangeReader> MediaSource for RangeSource<R> {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

pub(crate) struct Track {
    reader: Option<Box<FlacReader<'static>>>,
    decoder: FlacDecoder,
    pub(crate) rate: u32,
    end: Option<i64>,
    next: i64,
    samples: Vec<f32>,
}

impl Track {
    pub(crate) fn open(reader: impl RangeReader + 'static) -> io::Result<Self> {
        let length = reader.byte_len();
        let source = Box::new(RangeSource {
            reader,
            offset: 0,
            length,
        });
        let stream = MediaSourceStream::new(source, Default::default());
        let reader = FlacReader::try_new(stream, Default::default()).map_err(flac_error)?;
        let track = &reader.tracks()[0];
        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or(io::ErrorKind::InvalidData)?;
        let Some(rate @ 44_100..=192_000) = params.sample_rate else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        let decoder = FlacDecoder::try_new(params, &Default::default()).map_err(flac_error)?;
        // FLAC's STREAMINFO frame count is an unsigned 36-bit field.
        let end = track.num_frames.map(|frames| frames as i64);
        Ok(Self {
            reader: Some(Box::new(reader)),
            decoder,
            rate,
            end,
            next: 0,
            samples: Vec::new(),
        })
    }

    pub(crate) fn seek(&mut self, frame: u64) -> io::Result<()> {
        let next = i64::try_from(frame).map_err(|_| io::ErrorKind::InvalidInput)?;
        if self.end.is_some_and(|end| next > end) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.end != Some(next) {
            let ts = Timestamp::new(next);
            let position = SeekTo::Timestamp { ts, track_id: 0 };
            // Symphonia can retain the old packet sequence on a frame-aligned seek.
            let mut stream = self
                .reader
                .take()
                .ok_or(io::ErrorKind::InvalidData)?
                .into_inner();
            stream.rewind()?;
            let mut reader =
                Box::new(FlacReader::try_new(stream, Default::default()).map_err(flac_error)?);
            let result = reader.seek(SeekMode::Accurate, position);
            self.reader = Some(reader);
            result.map_err(flac_error)?;
        }
        self.decoder.reset();
        self.next = next;
        Ok(())
    }

    pub(crate) fn append(&mut self, output: &mut Vec<f32>) -> io::Result<bool> {
        if self.end == Some(self.next) {
            return Ok(false);
        }
        let reader = self.reader.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        let Some(packet) = reader.next_packet().map_err(flac_error)? else {
            return if self.end.is_some() {
                Err(io::ErrorKind::UnexpectedEof.into())
            } else {
                Ok(false)
            };
        };
        let start = packet.pts.get();
        let skip = usize::try_from(self.next - start).map_err(|_| io::ErrorKind::InvalidData)?;
        let audio = self.decoder.decode(&packet).map_err(flac_error)?;
        let channels = audio.spec().channels().count();
        let frames = audio.frames();
        if skip >= frames || self.end.is_some_and(|end| start + frames as i64 > end) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        audio.copy_to_vec_interleaved(&mut self.samples);
        for frame in self.samples[skip * channels..].chunks_exact(channels) {
            output.extend(stereo(frame));
        }
        self.next = start + frames as i64;
        Ok(true)
    }
}

fn flac_error(error: symphonia::core::errors::Error) -> io::Error {
    match error {
        symphonia::core::errors::Error::IoError(error) => error,
        _ => io::Error::new(io::ErrorKind::InvalidData, "invalid FLAC stream"),
    }
}

fn stereo(frame: &[f32]) -> [f32; 2] {
    const MIX: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let [left, right, rest @ ..] = frame else {
        return [frame.first().copied().unwrap_or_default(); 2];
    };
    // Follow FLAC channel order, excluding LFE and normalizing surround gain.
    let (left_extra, right_extra, weight) = match *rest {
        [] => (0.0, 0.0, 0.0),
        [center] => (center, center, MIX),
        [back_l, back_r] => (back_l, back_r, MIX),
        [center, back_l, back_r] | [center, _, back_l, back_r] => {
            (center + back_l, center + back_r, 2.0 * MIX)
        }
        [center, _, back, side_l, side_r] => {
            (center + back + side_l, center + back + side_r, 3.0 * MIX)
        }
        [center, _, back_l, back_r, side_l, side_r] => (
            center + back_l + side_l,
            center + back_r + side_r,
            3.0 * MIX,
        ),
        _ => (0.0, 0.0, 0.0),
    };
    [
        (left + MIX * left_extra) / (1.0 + weight),
        (right + MIX * right_extra) / (1.0 + weight),
    ]
}
