//! Offline playback contract tape with times relative to the request sample.
use music_core::queue::{Limits, Queue, Track};
use reqwest::Response;
use serde::Deserialize;
use serde_json::Value;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

#[derive(Clone, Deserialize)]
pub struct Frame {
    pub target: String,
    pub status: u16,
    pub body: Value,
    pub session: Option<String>,
    pub range: Option<String>,
    response: String,
}

impl Frame {
    pub fn response(self) -> Option<Response> {
        if self.status == 0 {
            return None;
        }
        let mut reply = http::Response::builder().status(self.status);
        if let Some(range) = self.range {
            reply = reply.header("content-range", range);
        }
        let mut data = self.response;
        if let Ok(mut json) = serde_json::from_str::<Value>(&data) {
            for field in ["expires_at", "lease_expires_at"] {
                if let Some(ttl) = json[field].as_u64() {
                    json[field] = Value::from(crate::now() + ttl);
                }
            }
            data = json.to_string();
        }
        Some(reply.body(data).unwrap().into())
    }
}

#[derive(Deserialize)]
pub struct Tape {
    pub track: String,
    requester: NonZeroU64,
    pub steps: Vec<(usize, String, String)>,
    pub requests: Vec<Frame>,
}

pub fn load() -> Tape {
    serde_json::from_str(include_str!("playback.json")).unwrap()
}

impl Tape {
    pub fn canary_queue(&self) -> Queue {
        let duration = Duration::from_secs(180);
        let mut queue = Queue::new(Limits {
            per_member: 1,
            max_track_length: duration,
            fair: false,
        });
        let track = Track {
            recording_mbid: self.track.clone(),
            duration,
        };
        queue.add(self.requester, track, false).unwrap();
        queue
    }
}

pub fn request_json(request: &reqwest::Request) -> Value {
    let bytes = request.body().and_then(reqwest::Body::as_bytes);
    serde_json::from_slice(bytes.unwrap_or(b"null")).unwrap()
}

pub fn make_due(slot: &mut crate::Playback, action: &str) {
    match action {
        "renew" => slot.play.as_mut().unwrap().expires_at = crate::now() + 1,
        "heartbeat" => slot.play.as_mut().unwrap().heartbeat_at = 0,
        "lease_expired" => slot.play.as_mut().unwrap().lease_expires_at = crate::now(),
        "quarantine_elapsed" => slot.uncertain.as_mut().unwrap().0 = Instant::now(),
        _ => {}
    }
}

pub fn request_target(request: &reqwest::Request) -> String {
    let (method, url) = (request.method(), request.url());
    let token = request.headers()["authorization"].to_str().unwrap();
    format!("{method} {url} {token}")
}
