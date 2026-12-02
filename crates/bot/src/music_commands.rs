//! `/music` commands: two-bot's side of the TWO Music signed control path.
//!
//! Search text goes only to the music Worker's local catalogue index, signed
//! with the shared control envelope and sent over the two-bot Worker's
//! outbound route. It never goes to NNTune or the public internet.

use std::{future::Future, pin::Pin, time::Duration};

use http_body_util::{BodyExt, Empty, Limited};
use hyper::{body::Bytes, Request};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use music_core::control::{Direction, Envelope};
use two_bot_core::Secret;

pub type Pending<'a, T> = Pin<Box<dyn Future<Output = Result<T, ControlError>> + Send + 'a>>;
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE: usize = 64 * 1024;
const MAX_QUERY: usize = 1024;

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
    origin: String,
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
        // The Worker accepts only lowercase hex, so refuse a key it would reject.
        let lowercase = key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        let bytes: [u8; 32] = hex::decode(key)
            .ok()
            .filter(|_| lowercase)?
            .try_into()
            .ok()?;
        if url.scheme() != "http"
            || !host.ends_with(".internal")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        Some(Self {
            origin: format!("http://{host}"),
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

/// `q=<text>` cut to whole characters so `?q=...` stays within the Worker's
/// 1,024-byte query limit; 160 multibyte characters can encode longer.
fn bounded_query(text: &str) -> String {
    let mut end = text.len();
    loop {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", &text[..end])
            .finish();
        if query.len() < MAX_QUERY {
            return query;
        }
        end = text[..end]
            .char_indices()
            .last()
            .map_or(0, |(index, _)| index);
    }
}

impl MusicControl for SignedMusic {
    fn search<'a>(&'a self, query: &'a str) -> Pending<'a, Vec<Song>> {
        Box::pin(async move {
            let target = format!("/internal/search?{}", bounded_query(query));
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
#[path = "music_commands_tests.rs"]
mod tests;
