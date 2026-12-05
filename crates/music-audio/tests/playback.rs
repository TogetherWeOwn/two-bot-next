use std::io::{self, Read};
use std::ops::Range;

use two_bot_music_audio::{Playback, RangeReader};

struct Bytes {
    data: Vec<u8>,
    unreadable: Range<usize>,
}

impl From<&[u8]> for Bytes {
    fn from(data: &[u8]) -> Self {
        Self {
            data: data.to_vec(),
            unreadable: 0..0,
        }
    }
}

impl Bytes {
    fn with_unreadable_picture(mut self) -> Self {
        // The synthetic fixtures have STREAMINFO first, then more metadata.
        let mut picture = [0; 132];
        picture[..4].copy_from_slice(&[6, 0, 0, 128]);
        self.data.splice(42..42, picture);
        self.unreadable = 46..174;
        self
    }

    fn with_comments(mut self, blocks: &[Vec<u8>]) -> Self {
        // STREAMINFO ends at 42. The streaminfo-depth and short tone fixtures
        // then have a single 40-byte Vorbis comment block before the audio.
        assert_eq!(&self.data[42..46], &[0x84, 0, 0, 40]);
        let mut metadata = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            let mut header = (block.len() as u32).to_be_bytes();
            header[0] = if index + 1 == blocks.len() { 0x84 } else { 4 };
            metadata.extend(header);
            metadata.extend(block);
        }
        if blocks.is_empty() {
            self.data[4] |= 0x80;
        }
        self.data.splice(42..86, metadata);
        self
    }
}

impl RangeReader for Bytes {
    fn byte_len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(73);
        let offset = offset as usize;
        if offset < self.unreadable.end && offset + limit > self.unreadable.start {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        (&self.data[offset..]).read(&mut buffer[..limit])
    }
}

#[test]
fn streaminfo_depth_and_seek() {
    let source = Bytes::from(&include_bytes!("fixtures/streaminfo-depth.flac")[..]);
    let mut track = Playback::open(source).unwrap();
    let mut chunk = Vec::new();
    assert_eq!(track.source_rate(), 48_000);
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [0.125; 512]);
    track.seek(2056).unwrap();
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [-0.25; 2]);
    assert!(!track.read(&mut chunk).unwrap());
    track.seek(1030).unwrap();
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [-0.25; 500]);
}

fn assert_resampled_reset(track: &mut Playback, source_frames: usize) {
    let mut chunk = Vec::new();
    assert!(track.read(&mut chunk).unwrap());
    let first = chunk.clone();
    track.seek(0).unwrap();
    let mut frames = 0;
    while track.read(&mut chunk).unwrap() {
        if frames == 0 {
            assert_eq!(chunk, first);
        }
        let (stereo, remainder) = chunk.as_chunks::<2>();
        assert!(remainder.is_empty());
        assert!(stereo.iter().all(|pair| (pair[0] - pair[1]).abs() < 1e-6));
        frames += chunk.len() / 2;
    }
    assert_eq!(frames, (source_frames * 48_000).div_ceil(44_100));
}

#[test]
fn fft_flush_and_reset() {
    let source = Bytes::from(&include_bytes!("fixtures/tone-short-44100.flac")[..]);
    let mut track = Playback::open(source).unwrap();
    assert_resampled_reset(&mut track, 2057);
    let source =
        Bytes::from(&include_bytes!("fixtures/tone-44100.flac")[..]).with_unreadable_picture();
    let mut track = Playback::open(source).unwrap();
    assert_resampled_reset(&mut track, 48_137);

    track.seek(43_137).unwrap();
    let mut frames = 0;
    let mut chunk = Vec::new();
    while track.read(&mut chunk).unwrap() {
        frames += chunk.len() / 2;
    }
    assert_eq!(frames, (5000 * 48_000_usize).div_ceil(44_100));

    track.seek(48_137).unwrap();
    assert!(!track.read(&mut chunk).unwrap());
}

#[test]
fn filters_metadata_and_recovers_after_failed_seek() {
    fn require_send<T: Send>() {}
    require_send::<Playback>();

    let original = include_bytes!("fixtures/streaminfo-depth.flac");
    let source = Bytes::from(&original[..]).with_unreadable_picture();
    let mut track = Playback::open(source).unwrap();
    let mut chunk = Vec::new();
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [0.125; 512]);
    assert!(track.seek(2058).is_err());
    assert!(track.read(&mut chunk).is_err());
    track.seek(2056).unwrap();
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [-0.25; 2]);

    let mut truncated = Bytes::from(&original[..]);
    truncated.data.truncate(12);
    assert!(Playback::open(truncated).is_err());
}

#[test]
fn applies_validated_volume_and_replay_gain() {
    let source = Bytes::from(&include_bytes!("fixtures/streaminfo-depth.flac")[..]);
    let mut track = Playback::open(source).unwrap();
    track.gain().set_volume(0.5).unwrap();
    track.gain().set_replay_gain_db(-6.020_6).unwrap();
    assert!(track.gain().set_volume(f32::NAN).is_err());
    assert!(track.gain().set_replay_gain_db(f32::INFINITY).is_err());
    assert!(track.gain().set_replay_gain_db(60.0).is_err());
    let mut chunk = Vec::new();
    assert!(track.read(&mut chunk).unwrap());
    assert!(chunk.iter().all(|sample| (*sample - 0.03125).abs() < 1e-6));
}

fn comments(tags: &[&[u8]]) -> Vec<u8> {
    let mut block = Vec::new();
    block.extend(0_u32.to_le_bytes()); // Empty vendor string.
    block.extend((tags.len() as u32).to_le_bytes());
    for tag in tags {
        block.extend((tag.len() as u32).to_le_bytes());
        block.extend_from_slice(tag);
    }
    block
}

#[test]
fn flac_track_gain_applies_before_resampling_and_survives_seek() {
    let metadata = comments(&[
        b"REPLAYGAIN_ALBUM_GAIN=+20 dB",
        b"ReplayGain_Track_Gain= -6.0206 dB ",
    ]);
    let source = Bytes::from(&include_bytes!("fixtures/streaminfo-depth.flac")[..])
        .with_comments(std::slice::from_ref(&metadata));
    let mut track = Playback::open(source).unwrap();
    let mut chunk = Vec::new();
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [0.0625; 512]);
    track.seek(2056).unwrap();
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [-0.125; 2]);
    assert!(!track.read(&mut chunk).unwrap());
    track.seek(1030).unwrap();
    assert!(track.read(&mut chunk).unwrap());
    assert_eq!(chunk, [-0.125; 500]);

    let tone = &include_bytes!("fixtures/tone-short-44100.flac")[..];
    let mut tagged = Playback::open(Bytes::from(tone).with_comments(&[metadata])).unwrap();
    let mut plain = Playback::open(Bytes::from(tone)).unwrap();
    tagged.seek(333).unwrap();
    plain.seek(333).unwrap();
    let mut control = Vec::new();
    let mut frames = 0;
    while plain.read(&mut control).unwrap() {
        assert!(tagged.read(&mut chunk).unwrap());
        assert_eq!(chunk.len(), control.len());
        assert!(chunk
            .iter()
            .zip(&control)
            .all(|(sample, unscaled)| (sample - unscaled * 0.5).abs() < 1e-6));
        frames += chunk.len() / 2;
    }
    assert_eq!(frames, (1724 * 48_000_usize).div_ceil(44_100));
    assert!(!tagged.read(&mut chunk).unwrap());
}

#[test]
fn missing_invalid_or_oversized_flac_track_gain_uses_unity() {
    let original = &include_bytes!("fixtures/streaminfo-depth.flac")[..];
    let valid = comments(&[b"REPLAYGAIN_TRACK_GAIN=-6 dB"]);
    let cases = [
        vec![],
        vec![comments(&[b"REPLAYGAIN_ALBUM_GAIN=-6 dB"])],
        vec![comments(&[b"REPLAYGAIN_TRACK_GAIN=-inf dB"])],
        vec![comments(&[b"REPLAYGAIN_TRACK_GAIN=NaN"])],
        vec![comments(&[b"REPLAYGAIN_TRACK_GAIN=+20.1 dB"])],
        vec![comments(&[b"REPLAYGAIN_TRACK_GAIN=-60.1 dB"])],
        vec![comments(&[b"REPLAYGAIN_TRACK_GAIN=-6 apples"])],
        vec![comments(&[b"REPLAYGAIN_TRACK_GAIN=\xff"])],
        vec![comments(&[b"REPLAYGAIN_TRACK_GAIN"])],
        vec![comments(&[
            b"REPLAYGAIN_TRACK_GAIN=-6 dB",
            b"replaygain_track_gain=+6 dB",
        ])],
        vec![valid.clone(), valid.clone()],
        vec![valid[..valid.len() - 1].to_vec()],
    ];
    let assert_unity = |source| {
        let mut track = Playback::open(source).unwrap();
        let mut chunk = Vec::new();
        assert!(track.read(&mut chunk).unwrap());
        assert_eq!(chunk, [0.125; 512]);
        track.seek(2056).unwrap();
        assert!(track.read(&mut chunk).unwrap());
        assert_eq!(chunk, [-0.25; 2]);
    };
    for blocks in cases {
        assert_unity(Bytes::from(original).with_comments(&blocks));
    }

    let mut oversized = valid;
    oversized.resize(64 * 1024 + 1, 0);
    let mut source = Bytes::from(original).with_comments(&[oversized]);
    source.unreadable = 46..46 + 64 * 1024 + 1;
    assert_unity(source);
}
