use std::{io, sync::Arc, time::Duration};

use music_core::queue::Track;
use music_nntune::{Client, Playback, Range};
use tokio::{
    runtime::Handle,
    sync::{
        mpsc::{unbounded_channel, Sender, UnboundedReceiver},
        Mutex,
    },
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
    /// File offsets of the current range. `bytes` is the part received so far.
    offset: u64,
    end: u64,
    bytes: Vec<u8>,
    rest: UnboundedReceiver<Vec<u8>>,
    total: u64,
}

async fn open_range(
    play: &mut Playback,
    output: &Sender<Vec<u8>>,
    offset: u64,
) -> io::Result<Range> {
    tokio::select! {
        biased;
        () = output.closed() => Err(io::ErrorKind::BrokenPipe.into()),
        range = play.range(offset) => range.map_err(|_| io::ErrorKind::Other.into()),
    }
}

/// Receives the body at network speed and outside the playback lock, so decoding
/// starts on its first bytes while heartbeats continue. A failed body closes the
/// channel early; the channel never holds more than the one range.
fn receive(mut range: Range) -> UnboundedReceiver<Vec<u8>> {
    let (send, rest) = unbounded_channel();
    tokio::spawn(async move {
        loop {
            let chunk = tokio::select! {
                () = send.closed() => break,
                chunk = range.chunk() => chunk,
            };
            let Ok(Some(chunk)) = chunk else { break };
            if send.send(chunk).is_err() {
                break;
            }
        }
    });
    rest
}

impl RangeReader for Ranges {
    fn byte_len(&self) -> u64 {
        self.total
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if offset >= self.total {
            return Ok(0);
        }
        let runtime = Handle::current();
        if !(self.offset..self.end).contains(&offset) {
            let range = runtime.block_on(async {
                let mut play = self.playback.lock().await;
                open_range(&mut play, &self.output, offset).await
            })?;
            if range.total() != self.total {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.offset = offset;
            self.end = range.end();
            self.bytes.clear();
            self.rest = receive(range);
        }
        let at = (offset - self.offset) as usize;
        while at >= self.bytes.len() {
            let chunk = runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = self.output.closed() => Err(io::ErrorKind::BrokenPipe),
                    chunk = self.rest.recv() => chunk.ok_or(io::ErrorKind::Other),
                }
            })?;
            self.bytes.extend(chunk);
        }
        let bytes = &self.bytes[at..];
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
    let playback = Arc::new(Mutex::new(Playback::new(client.clone())));
    let maintain = async || playback.lock().await.maintain().await;
    let run = || {
        let range = runtime.block_on(async {
            let mut play = playback.lock().await;
            play.advance(track).await.map_err(|_| Failure::Audio)?;
            open_range(&mut play, &output, 0)
                .await
                .map_err(|_| Failure::Audio)
        })?;
        let ranges = Ranges {
            playback: playback.clone(),
            output: output.clone(),
            offset: 0,
            end: range.end(),
            bytes: Vec::new(),
            total: range.total(),
            rest: receive(range),
        };
        encode_with_quality(ranges, start, opened, false, |packet| {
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
    // A refused key fails whichever request meets it first; report it once
    // so the session ends with the notice instead of a track failure.
    match (result.and(ended), client.refused()) {
        (Err(_), Some(status)) => {
            tracing::warn!(event = "music_nntune_refused", status = status.as_u16());
            Err(Failure::Refused)
        }
        (result, _) => result,
    }
}

#[cfg(test)]
#[path = "../tests/fixtures/nntune.rs"]
mod fixture;

#[cfg(test)]
#[tokio::test]
async fn cancelling_the_first_range_retry_releases_the_active_grant() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{sync::Notify, time::timeout};

    let attempts = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let first_attempt = started.clone();
    let count = attempts.clone();
    let (client, _, ended, _) = fixture::build(
        move || {
            count.fetch_add(1, Ordering::Relaxed);
            first_attempt.notify_one();
            axum::http::Response::builder()
                .status(503)
                .header("retry-after", "10")
                .body(Vec::new())
                .unwrap()
        },
        None,
        None,
    );
    let (send, receive) = tokio::sync::mpsc::channel(1);
    let opened = Arc::new(AtomicUsize::new(0));
    let decoder = opened.clone();
    let done = tokio::task::spawn_blocking(move || {
        track(client, &fixture::track(), Duration::ZERO, send, |_| {
            decoder.fetch_add(1, Ordering::Relaxed);
        })
    });
    timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    assert_eq!(ended.load(Ordering::Relaxed), 0);
    drop(receive);
    timeout(Duration::from_secs(3), done)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(ended.load(Ordering::Relaxed), 1);
    assert_eq!(
        opened.load(Ordering::Relaxed),
        0,
        "cancelled range opened the decoder"
    );
}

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

#[cfg(test)]
#[tokio::test]
async fn account_refusal_ends_the_track_once_with_one_bounded_log() {
    use std::{
        io::Write,
        sync::{atomic::Ordering, Mutex as Shared},
    };

    struct Capture(Arc<Shared<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // (play start, heartbeat, refusal); a start of 0 fails in transport.
    for (start, heartbeat, refusal) in [
        (Some(401), None, Some(401)),
        (Some(403), None, Some(403)),
        (Some(429), None, None),
        (Some(503), None, None),
        (Some(0), None, None),
        (None, Some(401), Some(401)),
    ] {
        let refused = refusal.is_some();
        let audio = fixture::Audio::new(None);
        let (client, _, _, plays) = fixture::refusing(audio, start, heartbeat);
        let (send, _receive) = tokio::sync::mpsc::channel(1);
        let output = Arc::new(Shared::new(Vec::new()));
        let capture = output.clone();
        let player = client.clone();
        let result = tokio::task::spawn_blocking(move || {
            let subscriber = tracing_subscriber::fmt()
                .json()
                .with_writer(move || Capture(capture.clone()))
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                track(player, &fixture::track(), Duration::ZERO, send, |_| {})
            })
        })
        .await
        .unwrap();
        let expected = if refused { "Refused" } else { "Audio" };
        assert_eq!(format!("{result:?}"), format!("Err({expected})"));
        let case = (start, heartbeat);
        assert_eq!(plays.load(Ordering::Relaxed), 1, "{case:?}");
        let status = refusal.map(|code| axum::http::StatusCode::from_u16(code).unwrap());
        assert_eq!(client.refused(), status, "{case:?}");
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let events: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["fields"].clone())
            .collect();
        let logged = refusal
            .map(|status| serde_json::json!({"event": "music_nntune_refused", "status": status}));
        assert_eq!(events, Vec::from_iter(logged), "{case:?}");
        for secret in ["ntk_", "fixture", "10000000-"] {
            assert!(!output.contains(secret), "{output}");
        }
    }
}
