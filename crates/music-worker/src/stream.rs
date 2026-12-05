use std::{io, sync::Arc, time::Duration};

use music_core::queue::Track;
use music_nntune::{Client, Playback};
use tokio::{
    runtime::Handle,
    sync::{mpsc::Sender, Mutex},
    time::sleep,
};
use two_bot_music_audio::RangeReader;

use crate::{
    playback::{encode_with_quality, AudioQuality},
    Failure,
};

struct Ranges {
    playback: Arc<Mutex<Playback>>,
    output: Sender<Vec<u8>>,
    offset: u64,
    bytes: Vec<u8>,
    total: u64,
}

impl RangeReader for Ranges {
    fn byte_len(&self) -> u64 {
        self.total
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if offset >= self.total {
            return Ok(0);
        }
        if !(self.offset..self.offset + self.bytes.len() as u64).contains(&offset) {
            let (bytes, total) = Handle::current().block_on(async {
                let mut play = self.playback.lock().await;
                tokio::select! {
                    biased;
                    () = self.output.closed() => Err(io::ErrorKind::BrokenPipe),
                    range = play.read(offset) => range.map_err(|_| io::ErrorKind::Other),
                }
            })?;
            if total != self.total {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.offset = offset;
            self.bytes = bytes;
        }
        let bytes = &self.bytes[(offset - self.offset) as usize..];
        let count = bytes.len().min(buffer.len());
        buffer[..count].copy_from_slice(&bytes[..count]);
        Ok(count)
    }
}

/// Runs on the blocking pool because the FLAC reader needs synchronous random access.
pub fn track(
    client: Arc<Client>,
    track: &Track,
    start: Duration,
    output: Sender<Vec<u8>>,
    opened: impl FnOnce(AudioQuality),
) -> Result<(), Failure> {
    let runtime = Handle::current();
    let playback = Arc::new(Mutex::new(Playback::new(client)));
    let maintain = async || playback.lock().await.maintain().await;
    let run = || {
        let (bytes, total) = runtime.block_on(async {
            let mut play = playback.lock().await;
            play.advance(track).await.map_err(|_| Failure::Audio)?;
            play.read(0).await.map_err(|_| Failure::Audio)
        })?;
        let ranges = Ranges {
            playback: playback.clone(),
            output: output.clone(),
            offset: 0,
            bytes,
            total,
        };
        encode_with_quality(ranges, start, opened, |packet| {
            runtime.block_on(async {
                let permit = loop {
                    maintain().await.map_err(|_| Failure::Audio)?;
                    tokio::select! {
                        ready = output.reserve() => break ready,
                        () = sleep(Duration::from_secs(1)) => {}
                    }
                };
                Ok(permit.map(|permit| permit.send(packet)).is_ok())
            })
        })?;
        runtime.block_on(async {
            while !output.is_closed() && output.capacity() != output.max_capacity() {
                maintain().await.map_err(|_| Failure::Audio)?;
                sleep(Duration::from_millis(100)).await;
            }
            Ok(())
        })
    };
    let result = if output.is_closed() { Ok(()) } else { run() };
    let result = if output.is_closed() { Ok(()) } else { result };
    let mut play = playback.blocking_lock();
    let ended = runtime.block_on(play.stop()).map_err(|_| Failure::Audio);
    result.and(ended)
}

#[cfg(test)]
#[path = "../tests/fixtures/nntune.rs"]
mod fixture;

#[cfg(test)]
#[tokio::test]
async fn decoder_reads_incremental_ranges_and_encodes_the_fixture_once() {
    use std::sync::atomic::Ordering;

    use crate::playback::encode;

    let packets = |tag, start| {
        let mut packets = Vec::new();
        encode(fixture::Audio::new(tag), start, |packet| {
            packets.push(packet);
            Ok(true)
        })
        .unwrap();
        packets
    };
    let zero = Duration::ZERO;
    let seek = Duration::from_millis(300);
    let unity = crate::playback::synthetic_opus().unwrap();
    let tag = Some("-6.0206 dB");
    let normalized = packets(tag, zero);
    let normalized_seek = packets(tag, seek);
    assert_eq!(normalized.len(), unity.len());
    assert_ne!(normalized, unity);
    assert_eq!(normalized_seek.len(), packets(None, seek).len());
    for (tag, start, expected) in [
        (None, zero, Some(&unity)),
        (Some("not a gain"), zero, Some(&unity)),
        (tag, zero, Some(&normalized)),
        (tag, seek, Some(&normalized_seek)),
        (tag, zero, None), // Receiver cancelled while playback has an active grant.
    ] {
        let (client, beat, ended) = fixture::playback(fixture::Audio::new(tag));
        let (send, mut receive) = tokio::sync::mpsc::channel(1);
        let done = tokio::task::spawn_blocking(move || {
            track(client, &fixture::track(), start, send, |quality| {
                assert_eq!(quality.bits, Some(16));
                assert_eq!(quality.sample_rate, 44_100);
                assert_eq!(quality.opus_bitrate, 96_000);
            })
        });
        tokio::time::timeout(Duration::from_secs(5), beat.notified())
            .await
            .unwrap();
        assert_eq!(ended.load(Ordering::Relaxed), 0);
        if let Some(expected) = expected {
            for packet in expected {
                assert_eq!(receive.recv().await.as_ref(), Some(packet));
            }
            assert_eq!(receive.recv().await, None);
        }
        drop(receive);
        done.await.unwrap().unwrap();
        assert_eq!(ended.load(Ordering::Relaxed), 1);
    }
}
