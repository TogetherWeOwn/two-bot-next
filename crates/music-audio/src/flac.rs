#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

use std::io::{self, Read, Seek, SeekFrom};

use crate::Gain;
use symphonia::{
    core::{
        codecs::audio::AudioDecoder,
        formats::{FormatReader, SeekMode, SeekTo},
        io::{MediaSource, MediaSourceStream},
        units::Timestamp,
    },
    default::{codecs::FlacDecoder, formats::FlacReader},
};

const MAX_COMMENT_BYTES: usize = 64 * 1024;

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
    prefix: Vec<u8>,
    audio_offset: u64,
}

impl<R: RangeReader> RangeSource<R> {
    fn open(reader: R) -> io::Result<(Self, Option<f32>)> {
        let length = reader.byte_len();
        let mut source = Self {
            reader,
            length,
            offset: 0,
            prefix: Vec::new(),
            audio_offset: 0,
        };
        let mut marker = [0; 4];
        source.read_exact(&mut marker)?;
        if &marker != b"fLaC" {
            return Err(io::ErrorKind::InvalidData.into());
        }

        // Keep only decode and seek metadata. Seek table offsets stay valid
        // because they start at the first audio frame.
        let mut prefix = marker.to_vec();
        let mut last = None;
        let mut seen_comments = false;
        let mut replay_gain_db = None;
        for block in 0..256 {
            let mut header = [0; 4];
            source.read_exact(&mut header)?;
            let bytes = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
            if bytes as u64 > source.length - source.offset {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let kind = header[0] & 0x7f;
            if kind == 127 || (block == 0) != (kind == 0) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if matches!(kind, 0 | 3) {
                if prefix.len() + 4 + bytes > 1024 * 1024 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                last = Some(prefix.len());
                prefix.extend([kind, header[1], header[2], header[3]]);
                let start = prefix.len();
                prefix.resize(start + bytes, 0);
                let dest = prefix.get_mut(start..).ok_or(io::ErrorKind::InvalidData)?;
                source.read_exact(dest)?;
            } else {
                let next = source.offset + bytes as u64;
                if kind == 4 {
                    // FLAC allows one Vorbis comment block. Keep it out of the
                    // demuxer so malformed tags cannot interfere with decoding or seek.
                    replay_gain_db = if !seen_comments && bytes <= MAX_COMMENT_BYTES {
                        let mut comments = vec![0; bytes];
                        source.read_exact(&mut comments)?;
                        track_gain_db(&comments)
                    } else {
                        None
                    };
                    seen_comments = true;
                }
                source.offset = next;
            }
            if header[0] & 0x80 != 0 {
                let last_header = last
                    .and_then(|idx| prefix.get_mut(idx))
                    .ok_or(io::ErrorKind::InvalidData)?;
                *last_header |= 0x80;
                source.audio_offset = source.offset;
                source.length = length - source.offset + prefix.len() as u64;
                source.offset = 0;
                source.prefix = prefix;
                return Ok((source, replay_gain_db));
            }
        }
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn track_gain_db(mut comments: &[u8]) -> Option<f32> {
    fn integer(bytes: &mut &[u8]) -> Option<u32> {
        let (value, rest) = bytes.split_first_chunk::<4>()?;
        *bytes = rest;
        Some(u32::from_le_bytes(*value))
    }

    fn field<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
        let len = integer(bytes)? as usize;
        bytes.split_off(..len)
    }

    field(&mut comments)?; // Vendor string.
    let count = integer(&mut comments)?;
    let mut gain = None;
    for _ in 0..count {
        let comment = field(&mut comments)?;
        let mut parts = comment.splitn(2, |byte| *byte == b'=');
        if parts.next()?.eq_ignore_ascii_case(b"REPLAYGAIN_TRACK_GAIN") {
            if gain.is_some() {
                return None;
            }
            let value = std::str::from_utf8(parts.next()?).ok()?.trim_ascii();
            let number = if value
                .as_bytes()
                .last_chunk::<2>()
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b"dB"))
            {
                value[..value.len() - 2].trim_ascii_end()
            } else {
                value
            };
            gain = Some(number.parse().ok()?);
        }
    }
    comments.is_empty().then_some(gain).flatten()
}

impl<R: RangeReader> Read for RangeSource<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let available = self.length.saturating_sub(self.offset);
        let limit = available.min(buffer.len() as u64) as usize;
        if limit == 0 {
            return Ok(0);
        }
        let prefix_len = self.prefix.len() as u64;
        if self.offset < prefix_len {
            let mut bytes = usize::try_from(self.offset)
                .ok()
                .and_then(|at| self.prefix.get(at..))
                .ok_or(io::ErrorKind::InvalidData)?;
            let dest = buffer.get_mut(..limit).ok_or(io::ErrorKind::InvalidInput)?;
            let count = bytes.read(dest)?;
            self.offset += count as u64;
            return Ok(count);
        }
        let offset = self.audio_offset + (self.offset - prefix_len);
        let dest = buffer.get_mut(..limit).ok_or(io::ErrorKind::InvalidInput)?;
        let count = self.reader.read_at(offset, dest)?;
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
    pub(crate) bits_per_sample: Option<u32>,
    pub(crate) end: Option<i64>,
    next: Option<i64>,
    pub(crate) gain: Gain,
    samples: Vec<f32>,
}

impl Track {
    pub(crate) fn open(reader: impl RangeReader + 'static) -> io::Result<Self> {
        let (source, replay_gain_db) = RangeSource::open(reader)?;
        let stream = MediaSourceStream::new(Box::new(source), Default::default());
        let reader = FlacReader::try_new(stream, Default::default()).map_err(flac_error)?;
        let track = reader.tracks().first().ok_or(io::ErrorKind::InvalidData)?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or(io::ErrorKind::InvalidData)?;
        let Some(rate @ 44_100..=192_000) = params.sample_rate else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        let decoder = FlacDecoder::try_new(params, &Default::default()).map_err(flac_error)?;
        let bits_per_sample = params.bits_per_sample;
        let mut gain = Gain::new(rate);
        if let Some(db) = replay_gain_db {
            let _ = gain.set_replay_gain_db(db);
        }
        // FLAC's STREAMINFO frame count is an unsigned 36-bit field.
        let end = track.num_frames.map(|frames| frames as i64);
        Ok(Self {
            reader: Some(Box::new(reader)),
            decoder,
            rate,
            bits_per_sample,
            end,
            next: Some(0),
            gain,
            samples: Vec::new(),
        })
    }

    pub(crate) fn seek(&mut self, frame: u64) -> io::Result<()> {
        self.next = None;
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
        self.next = Some(next);
        Ok(())
    }

    pub(crate) fn append(&mut self, output: &mut Vec<f32>) -> io::Result<bool> {
        let next = self.next.take().ok_or(io::ErrorKind::InvalidData)?;
        if self.end == Some(next) {
            self.next = Some(next);
            return Ok(false);
        }
        let reader = self.reader.as_mut().ok_or(io::ErrorKind::InvalidData)?;
        let Some(packet) = reader.next_packet().map_err(flac_error)? else {
            return if self.end.is_some() {
                Err(io::ErrorKind::UnexpectedEof.into())
            } else {
                self.next = Some(next);
                Ok(false)
            };
        };
        let start = packet.pts.get();
        let skip = usize::try_from(next - start).map_err(|_| io::ErrorKind::InvalidData)?;
        let audio = self.decoder.decode(&packet).map_err(flac_error)?;
        let channels = audio.spec().channels().count();
        let frames = audio.frames();
        if skip >= frames || self.end.is_some_and(|end| start + frames as i64 > end) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        audio.copy_to_vec_interleaved(&mut self.samples);
        let previous = output.len();
        let start_sample = skip
            .checked_mul(channels)
            .ok_or(io::ErrorKind::InvalidData)?;
        let samples = self
            .samples
            .get(start_sample..)
            .ok_or(io::ErrorKind::InvalidData)?;
        for frame in samples.chunks_exact(channels) {
            output.extend(stereo(frame));
        }
        if let Some(appended) = output.get_mut(previous..) {
            self.gain.apply(appended);
        }
        self.next = Some(start + frames as i64);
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

#[cfg(test)]
mod panic_regression_tests {
    use super::*;

    struct SliceReader(Vec<u8>);

    impl RangeReader for SliceReader {
        fn byte_len(&self) -> u64 {
            self.0.len() as u64
        }

        fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
            let Ok(start) = usize::try_from(offset) else {
                return Ok(0);
            };
            let Some(tail) = self.0.get(start..) else {
                return Ok(0);
            };
            let count = tail.len().min(buffer.len());
            if let (Some(dst), Some(src)) = (buffer.get_mut(..count), tail.get(..count)) {
                dst.copy_from_slice(src);
            }
            Ok(count)
        }
    }

    #[test]
    fn malformed_and_empty_flac_streams_return_io_error_without_panicking() {
        let cases: &[&[u8]] = &[
            b"",
            b"fLaC",
            b"fLaC\x80\x00\x00\x00",
            b"fLaC\x80\x00\x00\x22\x00\x00\x00\x00",
        ];
        for bytes in cases {
            assert!(Track::open(SliceReader(bytes.to_vec())).is_err());
        }
    }
}
