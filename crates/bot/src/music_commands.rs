//! `/music` commands: two-bot's side of the TWO Music signed control path.
//!
//! Search text goes only to the music Worker's local catalogue index, signed
//! with the shared control envelope and sent over the two-bot Worker's
//! outbound route. It never goes to NNTune or the public internet.

use std::{future::Future, pin::Pin, time::Duration};

use http_body_util::{BodyExt, Empty, Limited};
use hyper::{body::Bytes, Request, Uri};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use music_core::control::{Direction, Envelope};
use two_bot_core::Secret;

pub type Pending<'a, T> = Pin<Box<dyn Future<Output = Result<T, ControlError>> + Send + 'a>>;
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Song {
    pub mbid: String,
    pub title: String,
    pub artist: String,
}

/// Who asked, and the voice channel they were in when they asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub guild_id: u64,
    pub channel_id: u64,
    pub member_id: u64,
    pub roles: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    Play(String),
    Queue(u32),
    NowPlaying,
    Pause,
    Resume,
    Skip,
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Done,
    NowPlaying(Option<Song>),
    Queue {
        page: u32,
        pages: u32,
        songs: Vec<Song>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlError {
    /// No control route is configured, reachable or answering validly.
    Unavailable,
    /// The member is not in the session's voice channel.
    OtherChannel,
    MemberCap,
    TrackTooLong,
}

/// The music Worker as two-bot sees it; tests substitute a fixture double.
pub trait MusicControl: Send + Sync {
    fn search<'a>(&'a self, query: &'a str) -> Pending<'a, Vec<Song>>;
    fn control(&self, at: Invocation, control: Control) -> Pending<'_, Reply>;
}

/// Signed HTTP to the music Worker through the two-bot Worker's outbound route.
pub struct SignedMusic {
    origin: Uri,
    key: Secret<[u8; 32]>,
    client: Client<HttpConnector, Empty<Bytes>>,
}

impl SignedMusic {
    /// Accepts only a bare `http://<name>.internal` origin, which the outbound
    /// route intercepts, and a 32-byte hex key.
    #[must_use]
    pub fn new(origin: &str, key: &str) -> Option<Self> {
        let url = url::Url::parse(origin).ok()?;
        let host = url.host_str()?;
        let mut bytes = [0; 32];
        if url.scheme() != "http"
            || !host.ends_with(".internal")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
            || hex::decode_to_slice(key, &mut bytes).is_err()
        {
            return None;
        }
        Some(Self {
            origin: format!("http://{host}").parse().ok()?,
            key: Secret::new(bytes),
            client: Client::builder(TokioExecutor::new())
                .retry_canceled_requests(false)
                .build_http(),
        })
    }

    fn signed_get(&self, target: &str, now: u64) -> Option<Request<Empty<Bytes>>> {
        let nonce: [u8; 16] = rand::random();
        let envelope = Envelope {
            method: "GET",
            target,
            body: b"",
            timestamp: now,
            nonce,
        };
        let signature = envelope.sign(self.key.expose(), Direction::ToMusic);
        Request::get(format!("{}{target}", self.origin))
            .header("x-music-timestamp", now.to_string())
            .header("x-music-nonce", hex::encode(nonce))
            .header("x-music-signature", hex::encode(signature))
            .body(Empty::new())
            .ok()
    }

    async fn get(&self, target: &str) -> Option<Bytes> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let request = self.signed_get(target, u64::try_from(now).ok()?)?;
        let response = self.client.request(request).await.ok()?;
        if response.status() != hyper::StatusCode::OK {
            return None;
        }
        let body = Limited::new(response.into_body(), MAX_RESPONSE);
        Some(body.collect().await.ok()?.to_bytes())
    }
}

impl MusicControl for SignedMusic {
    fn search<'a>(&'a self, query: &'a str) -> Pending<'a, Vec<Song>> {
        Box::pin(async move {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("q", query)
                .finish();
            let target = format!("/internal/search?{query}");
            let body = tokio::time::timeout(TIMEOUT, self.get(&target)).await;
            let body = body.ok().flatten().ok_or(ControlError::Unavailable)?;
            let songs: Vec<Song> =
                serde_json::from_slice(&body).map_err(|_| ControlError::Unavailable)?;
            Ok(songs.into_iter().take(25).collect())
        })
    }

    /// Unavailable until the music Worker's control routes are merged.
    fn control(&self, _: Invocation, _: Control) -> Pending<'_, Reply> {
        Box::pin(async { Err(ControlError::Unavailable) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_internal_http_origin_and_a_32_byte_key_are_accepted() {
        let key = hex::encode(rand::random::<[u8; 32]>());
        for origin in [
            "https://music.internal",
            "http://music.example",
            "http://music.internal:8080",
            "http://user@music.internal",
            "http://music.internal/x",
            "http://music.internal/?q=1",
        ] {
            assert!(SignedMusic::new(origin, &key).is_none(), "{origin}");
        }
        assert!(SignedMusic::new("http://music.internal", "ab").is_none());
        assert!(SignedMusic::new("http://music.internal/", &key).is_some());
    }

    #[test]
    fn search_requests_carry_a_to_music_envelope_over_the_exact_target() {
        let key: [u8; 32] = rand::random();
        let music = SignedMusic::new("http://music.internal", &hex::encode(key)).unwrap();
        let target = "/internal/search?q=a+b%26c";
        let request = music.signed_get(target, 1_000).unwrap();
        assert_eq!(
            request.uri(),
            "http://music.internal/internal/search?q=a+b%26c"
        );
        let header = |name| request.headers()[name].to_str().unwrap().to_owned();
        let mut nonce = [0; 16];
        hex::decode_to_slice(header("x-music-nonce"), &mut nonce).unwrap();
        let envelope = Envelope {
            method: "GET",
            target,
            body: b"",
            timestamp: header("x-music-timestamp").parse().unwrap(),
            nonce,
        };
        let tag = hex::decode(header("x-music-signature")).unwrap();
        assert!(envelope.verify(&key, Direction::ToMusic, 1_000, &tag, |_, _| true));
        assert!(!envelope.verify(&key, Direction::ToBot, 1_000, &tag, |_, _| true));
        let again = music.signed_get(target, 1_000).unwrap();
        assert_ne!(again.headers()["x-music-nonce"], header("x-music-nonce"));
    }
}
