use std::{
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

const MBID: &str = "10000000-0000-4000-8000-000000000001";
const FLAC: &[u8] = include_bytes!("../../../music-audio/tests/fixtures/tone-44100.flac");

pub fn track() -> Track {
    Track {
        recording_mbid: MBID.into(),
        duration: Duration::from_secs(1),
    }
}

pub fn playback() -> (Arc<Client>, Arc<Notify>, Arc<AtomicUsize>) {
    let beat = Arc::new(Notify::new());
    let ended = Arc::new(AtomicUsize::new(0));
    let client = Client::new("https://api.nntune.com", "ntk_fixture").unwrap();
    let notify = beat.clone();
    let count = ended.clone();
    let client = client.with_fixture(move |request| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let response = match request.url().path() {
            "/v1/plays" => Response::new(json!({
                "grant": "fixture-grant", "play_id": "fixture-play", "lease_epoch": 1,
                "expires_at": now + 120, "lease_expires_at": now + 45, "heartbeat_interval_secs": 1,
                "stream_url": format!("https://stream.nntune.com/play/{MBID}"),
            }).to_string().into_bytes()),
            "/v1/plays/heartbeat" => {
                notify.notify_one();
                Response::new(json!({"lease": "active", "lease_epoch": 1, "lease_expires_at": now + 45}).to_string().into_bytes())
            }
            "/v1/plays/fixture-play/end" => {
                count.fetch_add(1, Ordering::Relaxed);
                Response::new(json!({"lease": "released", "lease_epoch": 1}).to_string().into_bytes())
            }
            path if path == format!("/play/{MBID}") => Response::builder().status(206)
                .header("content-range", format!("bytes 0-{}/{}", FLAC.len() - 1, FLAC.len()))
                .body(FLAC.to_vec()).unwrap(),
            _ => return Err(Error::Contract),
        };
        Ok(reqwest::Response::from(response))
    });
    (Arc::new(client), beat, ended)
}
