#![cfg_attr(not(test), deny(clippy::indexing_slicing))]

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
        let bytes = self.bytes.get(at..).ok_or(io::ErrorKind::UnexpectedEof)?;
        let count = bytes.len().min(buffer.len());
        let (Some(dst), Some(src)) = (buffer.get_mut(..count), bytes.get(..count)) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        dst.copy_from_slice(src);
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
    let result = result.and(ended);
    if result.is_err() && client.needs_session_id() {
        tracing::error!(
            event = "music_app_id_unusable",
            slot = std::env::var("MUSIC_IDENTITY").ok(),
            "NNTune gave a fixed grant, but this slot's MUSIC_BOT_APP_<slot> is missing or malformed"
        );
        return Err(Failure::Config);
    }
    match (result, client.refused()) {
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

/// Plays the fixture track without reading its audio, for the result and the log.
#[cfg(test)]
async fn logged(client: Arc<Client>) -> (String, Vec<serde_json::Value>, String) {
    use std::{io::Write, sync::Mutex as Shared};

    struct Capture(Arc<Shared<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (send, _receive) = tokio::sync::mpsc::channel(1);
    let output = Arc::new(Shared::new(Vec::new()));
    let capture = output.clone();
    let result = tokio::task::spawn_blocking(move || {
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || Capture(capture.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            track(client, &fixture::track(), Duration::ZERO, send, |_| {})
        })
    })
    .await
    .unwrap();
    let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    let events = output
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["fields"].clone())
        .collect();
    (format!("{result:?}"), events, output)
}

#[cfg(test)]
#[tokio::test]
async fn account_refusal_ends_the_track_once_with_one_bounded_log() {
    use std::sync::atomic::Ordering;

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
        let (result, events, output) = logged(client.clone()).await;
        let expected = if refused { "Refused" } else { "Audio" };
        assert_eq!(result, format!("Err({expected})"));
        let case = (start, heartbeat);
        assert_eq!(plays.load(Ordering::Relaxed), 1, "{case:?}");
        let status = refusal.map(|code| axum::http::StatusCode::from_u16(code).unwrap());
        assert_eq!(client.refused(), status, "{case:?}");
        let expected = refusal
            .map(|status| serde_json::json!({"event": "music_nntune_refused", "status": status}));
        assert_eq!(events, Vec::from_iter(expected), "{case:?}");
        for secret in ["ntk_", "fixture", "10000000-"] {
            assert!(!output.contains(secret), "{output}");
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_fixed_grant_without_an_app_id_reports_the_setting_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The grant is unusable in both cases, but only the first lacks the app ID.
    for (session, failure) in [
        (None, "Config"),
        (Some("0123456789abcdef0123456789abcdef"), "Audio"),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let mut client = Client::new("https://api.nntune.com", "ntk_fixture").unwrap();
        if let Some(id) = session {
            client = client.with_session_id(id).unwrap();
        }
        let client = client.with_fixture(move |request| {
            assert_eq!(request.url().path(), "/v1/plays");
            seen.fetch_add(1, Ordering::Relaxed);
            let grant = serde_json::json!({
                "grant": "fixture-grant", "play_id": "fixture-play", "lease_epoch": 1,
                "expires_at": 0, "lease_expires_at": 0, "heartbeat_interval_secs": null,
                "stream_url": format!("https://stream.nntune.com/play/{}", fixture::track().recording_mbid),
            });
            Ok(axum::http::Response::new(grant.to_string()).into())
        });
        let (result, events, output) = logged(Arc::new(client)).await;
        assert_eq!(result, format!("Err({failure})"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let mut report = serde_json::json!({
            "event": "music_app_id_unusable",
            "message": "NNTune gave a fixed grant, but this slot's MUSIC_BOT_APP_<slot> is missing or malformed",
        });
        if let Ok(slot) = std::env::var("MUSIC_IDENTITY") {
            report["slot"] = slot.into();
        }
        let expected = session.is_none().then_some(report);
        assert_eq!(events, Vec::from_iter(expected));
        for secret in ["ntk_", "fixture", "10000000-", "nntune.com"] {
            assert!(!output.contains(secret), "{output}");
        }
    }
}
