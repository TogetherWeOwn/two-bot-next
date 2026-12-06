use std::{
    io::{self, Read},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::http::Response;
use music_core::queue::Track;
use music_nntune::{Client, Error};
use serde_json::json;
use tokio::sync::Notify;
use two_bot_music_audio::RangeReader;

const MBID: &str = "10000000-0000-4000-8000-000000000001";
const SESSION_ID: &str = "0123456789abcdef0123456789abcdef";
const FLAC: &[u8] = include_bytes!("../../../music-audio/tests/fixtures/tone-44100.flac");

#[derive(Clone)]
pub struct Audio(Arc<[u8]>);

impl Audio {
    pub fn new(tag: Option<&str>) -> Self {
        let Some(tag) = tag else {
            return Self(FLAC.into());
        };
        // The last metadata block in this fixture is a Vorbis comment after
        // the seek table. Its replacement leaves the original audio intact.
        assert_eq!(&FLAC[100..104], &[0x84, 0, 0, 40]);
        let comment = format!("REPLAYGAIN_TRACK_GAIN={tag}");
        let mut flac = FLAC[..100].to_vec();
        let mut header = (12 + comment.len() as u32).to_be_bytes();
        header[0] = 0x84;
        flac.extend(header);
        flac.extend(0_u32.to_le_bytes()); // Empty vendor string.
        flac.extend(1_u32.to_le_bytes());
        flac.extend((comment.len() as u32).to_le_bytes());
        flac.extend(comment.as_bytes());
        flac.extend(&FLAC[144..]);
        Self(flac.into())
    }
}

impl RangeReader for Audio {
    fn byte_len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        self.0
            .get(offset as usize..)
            .unwrap_or_default()
            .read(buffer)
    }
}

pub fn track() -> Track {
    Track {
        recording_mbid: MBID.into(),
        duration: Duration::from_secs(1),
    }
}

pub fn playback(audio: Audio) -> (Arc<Client>, Arc<Notify>, Arc<AtomicUsize>) {
    playback_with_range(move || {
        Response::builder()
            .status(206)
            .header(
                "content-range",
                format!("bytes 0-{}/{}", audio.0.len() - 1, audio.0.len()),
            )
            .body(audio.0.to_vec())
            .unwrap()
    })
}

pub fn playback_with_range(
    range: impl Fn() -> Response<Vec<u8>> + Send + Sync + 'static,
) -> (Arc<Client>, Arc<Notify>, Arc<AtomicUsize>) {
    let (client, beat, ended, _) = build(range, None, None);
    (client, beat, ended)
}

/// Like `playback`, but the play start or heartbeat answers its given status,
/// and a start status of 0 fails in transport. The last value counts starts.
/// The session tests include this file too and never call it.
#[allow(dead_code)]
pub fn refusing(
    audio: Audio,
    start: Option<u16>,
    heartbeat: Option<u16>,
) -> (Arc<Client>, Arc<Notify>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let range = move || {
        Response::builder()
            .status(206)
            .header(
                "content-range",
                format!("bytes 0-{}/{}", audio.0.len() - 1, audio.0.len()),
            )
            .body(audio.0.to_vec())
            .unwrap()
    };
    build(range, start, heartbeat)
}

fn build(
    range: impl Fn() -> Response<Vec<u8>> + Send + Sync + 'static,
    start: Option<u16>,
    heartbeat: Option<u16>,
) -> (Arc<Client>, Arc<Notify>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let beat = Arc::new(Notify::new());
    let ended = Arc::new(AtomicUsize::new(0));
    let plays = Arc::new(AtomicUsize::new(0));
    let client = Client::new("https://api.nntune.com", "ntk_fixture")
        .and_then(|client| client.with_session_id(SESSION_ID))
        .unwrap();
    let notify = beat.clone();
    let count = ended.clone();
    let started = plays.clone();
    let status = |status: u16| Response::builder().status(status).body(Vec::new()).unwrap();
    let client = client.with_fixture(move |request| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let response = match (request.url().path(), start, heartbeat) {
            ("/v1/plays", Some(0), _) => {
                started.fetch_add(1, Ordering::Relaxed);
                return Err(Error::Transport);
            }
            ("/v1/plays", Some(code), _) => {
                started.fetch_add(1, Ordering::Relaxed);
                status(code)
            }
            ("/v1/plays", None, _) => {
                started.fetch_add(1, Ordering::Relaxed);
                Response::new(json!({
                    "grant": "fixture-grant", "play_id": "fixture-play", "lease_epoch": 1,
                    "expires_at": now + 120, "lease_expires_at": now + 45, "heartbeat_interval_secs": 1,
                    "stream_url": format!("https://stream.nntune.com/play/{MBID}"),
                }).to_string().into_bytes())
            }
            ("/v1/plays/heartbeat", _, Some(code)) => status(code),
            ("/v1/plays/heartbeat", _, None) => {
                notify.notify_one();
                Response::new(json!({"lease": "active", "lease_epoch": 1, "lease_expires_at": now + 45}).to_string().into_bytes())
            }
            ("/v1/plays/fixture-play/end", ..) => {
                let body: serde_json::Value =
                    serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
                assert_eq!(body, json!({"session_id": SESSION_ID, "lease_epoch": 1}));
                count.fetch_add(1, Ordering::Relaxed);
                Response::new(json!({"lease": "released", "lease_epoch": 1}).to_string().into_bytes())
            }
            (path, ..) if path == format!("/play/{MBID}") => range(),
            _ => return Err(Error::Contract),
        };
        Ok(reqwest::Response::from(response))
    });
    (Arc::new(client), beat, ended, plays)
}
