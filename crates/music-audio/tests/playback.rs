use std::io::{self, Read};

use two_bot_music_audio::{Playback, RangeReader};

struct Bytes(&'static [u8]);

impl RangeReader for Bytes {
    fn byte_len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(73);
        self.0[offset as usize..]
            .as_ref()
            .read(&mut buffer[..limit])
    }
}

#[test]
fn streaminfo_depth_and_seek() {
    let source = Bytes(include_bytes!("fixtures/streaminfo-depth.flac"));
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

#[test]
fn fft_flush_and_reset() {
    let source = Bytes(include_bytes!("fixtures/tone-44100.flac"));
    let mut track = Playback::open(source).unwrap();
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
    assert_eq!(frames, (2057 * 48_000_usize).div_ceil(44_100));
}
