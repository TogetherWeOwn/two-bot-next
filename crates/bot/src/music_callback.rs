//! Signed, read-only voice roster for the music service's candidate lookup.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use music_core::control::{Direction, Envelope};
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, Semaphore};
use twilight_model::{
    channel::ChannelType,
    id::{marker::ChannelMarker, Id},
};
use two_bot_core::{internal_actions::NonceCache, ClockGuard, Secret};
use two_bot_discord::SharedCache;

use crate::gateway::GatewayState;

const PATH: &str = "/internal/music/channel-members";
const MAX_NONCES: usize = 1024;
const MAX_MEMBERS: usize = 1024;

pub(crate) struct Readback {
    guild: u64,
    key: Secret<[u8; 32]>,
    cache: Arc<SharedCache>,
    replay: Mutex<(ClockGuard, NonceCache)>,
    capacity: Semaphore,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    guild_id: String,
    channel_id: String,
}

#[derive(Serialize)]
struct Roster {
    user_ids: Vec<String>,
}

impl Readback {
    pub(crate) fn from_env(guild: Option<u64>, cache: Arc<SharedCache>) -> Option<Self> {
        // The Worker forwards this secret to the container only while music routing is enabled.
        let key = std::env::var("MUSIC_CONTROL_HMAC").ok()?;
        Some(Self::new(
            guild.filter(|id| *id != 0)?,
            lowercase_hex(&key)?,
            cache,
        ))
    }

    fn new(guild: u64, key: [u8; 32], cache: Arc<SharedCache>) -> Self {
        Self {
            guild,
            key: Secret::new(key),
            cache,
            replay: Mutex::new((ClockGuard::new(), NonceCache::for_skew(121, 60))),
            capacity: Semaphore::new(4),
        }
    }

    fn authorized(&self, headers: &HeaderMap, body: &[u8], now_ms: u64) -> Option<()> {
        let value = |name| headers.get(name)?.to_str().ok();
        let nonce = value("x-music-nonce")?;
        let signature = lowercase_hex::<32>(value("x-music-signature")?)?;
        let timestamp = value("x-music-timestamp")?;
        let at = timestamp.parse::<u64>().ok()?;
        (timestamp.len() <= 12 && at.to_string() == timestamp).then_some(())?;
        let envelope = Envelope {
            method: "POST",
            target: PATH,
            body,
            timestamp: at,
            nonce: lowercase_hex(nonce)?,
        };
        let mut replay = self.replay.lock().ok()?;
        let (clock, nonces) = &mut *replay;
        let guarded = clock.evaluate(now_ms).ok()?;
        envelope
            .verify(
                self.key.expose(),
                Direction::ToBot,
                guarded / 1000,
                &signature,
                |_, _| {
                    nonces.sweep(guarded);
                    nonces.len() < MAX_NONCES && nonces.offer(nonce, guarded)
                },
            )
            .then_some(())
    }

    fn read(&self, channel: Id<ChannelMarker>, gateway: &RwLock<GatewayState>) -> Option<Roster> {
        let ready = gateway.try_read().ok()?;
        if *ready != GatewayState::Connected {
            return None;
        }
        let guild = Id::new(self.guild);
        self.cache.with_guild_snapshot(self.guild, |cache| {
            (cache.guild(guild)?.unavailable() != Some(true)).then_some(())?;
            let room = cache.channel(channel)?;
            (room.guild_id == Some(guild) && room.kind == ChannelType::GuildVoice).then_some(())?;
            let roster = cache.guild_voice_states(guild);
            let mut ids = Vec::new();
            for user in roster.as_deref().into_iter().flatten() {
                if cache.voice_state(*user, guild)?.channel_id() == channel
                    && !cache.user(*user)?.bot
                {
                    if ids.len() == MAX_MEMBERS {
                        return None;
                    }
                    ids.push(user.get());
                }
            }
            ids.sort_unstable();
            Some(Roster {
                user_ids: ids.into_iter().map(|id| id.to_string()).collect(),
            })
        })?
    }
}

fn lowercase_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != 2 * N
        || !value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let mut decoded = [0; N];
    hex::decode_to_slice(value, &mut decoded).ok()?;
    Some(decoded)
}

fn snowflake(value: &str) -> Option<u64> {
    let id = value.parse::<u64>().ok()?;
    (id != 0 && id.to_string() == value).then_some(id)
}

pub(crate) fn router(
    readback: Option<Arc<Readback>>,
    gateway: Arc<RwLock<GatewayState>>,
) -> Router {
    let Some(readback) = readback else {
        return Router::new();
    };
    Router::new()
        .route(PATH, post(handle))
        .with_state((readback, gateway))
}

async fn handle(
    State((readback, gateway)): State<(Arc<Readback>, Arc<RwLock<GatewayState>>)>,
    request: Request,
) -> Response {
    let outcome = serve(&readback, &gateway, request).await.map(Json);
    ([(header::CACHE_CONTROL, "no-store")], outcome).into_response()
}

async fn serve(
    readback: &Readback,
    gateway: &RwLock<GatewayState>,
    request: Request,
) -> Result<Roster, StatusCode> {
    use StatusCode as Code;
    if request.uri().query().is_some() {
        return Err(Code::NOT_FOUND);
    }
    let _permit = readback
        .capacity
        .try_acquire()
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
    let (parts, body) = request.into_parts();
    let bytes = tokio::time::timeout(Duration::from_secs(2), to_bytes(body, 256))
        .await
        .map_err(|_| Code::REQUEST_TIMEOUT)?
        .map_err(|_| Code::PAYLOAD_TOO_LARGE)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .ok_or(Code::SERVICE_UNAVAILABLE)?;
    readback
        .authorized(&parts.headers, &bytes, now)
        .ok_or(Code::UNAUTHORIZED)?;
    let target: Target = serde_json::from_slice(&bytes).map_err(|_| Code::BAD_REQUEST)?;
    if snowflake(&target.guild_id) != Some(readback.guild) {
        return Err(Code::BAD_REQUEST);
    }
    let channel = snowflake(&target.channel_id).ok_or(Code::BAD_REQUEST)?;
    readback
        .read(Id::new(channel), gateway)
        .ok_or(Code::SERVICE_UNAVAILABLE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use serde_json::json;
    use tower::ServiceExt;
    use twilight_model::gateway::{event::Event, payload::incoming::GuildCreate};

    #[test]
    fn callback_authentication_binds_direction_body_and_nonce() {
        let reader = Readback::new(100, [9; 32], Arc::default());
        let body = br#"{"guild_id":"100","channel_id":"200"}"#;
        let mut headers = HeaderMap::new();
        let nonce = [2; 16];
        let envelope = Envelope {
            method: "POST",
            target: PATH,
            body,
            timestamp: 1000,
            nonce,
        };
        headers.insert("x-music-timestamp", "1000".parse().unwrap());
        headers.insert("x-music-nonce", hex::encode(nonce).parse().unwrap());
        let signature = |direction| {
            hex::encode(envelope.sign(&[9; 32], direction))
                .parse()
                .unwrap()
        };
        headers.insert("x-music-signature", signature(Direction::ToMusic));
        assert!(reader.authorized(&headers, body, 1_000_000).is_none());
        headers.insert("x-music-signature", signature(Direction::ToBot));
        assert!(reader.authorized(&headers, b"{}", 1_000_000).is_none());
        assert!(reader.authorized(&headers, body, 1_000_000).is_some());
        assert!(reader.authorized(&headers, body, 1_000_001).is_none());
        let fresh_reader = Readback::new(100, [9; 32], Arc::default());
        assert!(fresh_reader.authorized(&headers, body, 1_061_000).is_none());
    }

    #[tokio::test]
    async fn roster_requires_live_complete_cache_and_excludes_bots() {
        let cache = Arc::new(SharedCache::default());
        let reader = Readback::new(100, [9; 32], Arc::clone(&cache));
        let active = Arc::new(RwLock::new(GatewayState::Connected));
        assert!(reader.read(Id::new(200), &active).is_none());

        let mut guild: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/voice_guild.json")).unwrap();
        guild["members"].as_array_mut().unwrap().push(json!({
            "user": {"id":"321","username":"fixture-member","discriminator":"0","bot":false},
            "roles": [], "deaf":false, "mute":true, "joined_at":"2026-09-30T00:00:00.000000+00:00", "flags":0
        }));
        cache.update(&Event::GuildCreate(Box::new(GuildCreate::Available(
            serde_json::from_value(guild).unwrap(),
        ))));
        for id in ["321", "999"] {
            cache.update(&Event::VoiceStateUpdate(Box::new(serde_json::from_value(json!({
                "guild_id": "100", "user_id": id, "channel_id": "200", "session_id": "fixture",
                "deaf": false, "mute": true, "self_deaf": false, "self_mute": false, "self_video": false, "suppress": false
            })).unwrap())));
        }
        assert!(reader.read(Id::new(400), &active).is_none());
        assert!(reader
            .read(Id::new(200), &RwLock::new(GatewayState::Armed))
            .is_none());

        let app = router(Some(Arc::new(reader)), Arc::clone(&active));
        let body = r#"{"guild_id":"100","channel_id":"200"}"#;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let request = |body: &str, nonce| {
            let signature = Envelope {
                method: "POST",
                target: PATH,
                body: body.as_bytes(),
                timestamp,
                nonce,
            }
            .sign(&[9; 32], Direction::ToBot);
            axum::http::Request::post(PATH)
                .header("x-music-timestamp", timestamp)
                .header("x-music-nonce", hex::encode(nonce))
                .header("x-music-signature", hex::encode(signature))
                .body(Body::from(body.to_owned()))
                .unwrap()
        };
        let response = app.clone().oneshot(request(body, [3; 16])).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let bytes = to_bytes(response.into_body(), 256).await.unwrap();
        let roster: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(roster, json!({"user_ids": ["321"]}));
        assert_eq!(
            app.clone()
                .oneshot(request(body, [3; 16]))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        for (nonce, (input, status)) in (4u8..).zip([
            ("{}", StatusCode::BAD_REQUEST),
            (
                r#"{"guild_id":"101","channel_id":"200"}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"guild_id":"100","channel_id":"0200"}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                r#"{"guild_id":"100","channel_id":"400"}"#,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (&"x".repeat(257), StatusCode::PAYLOAD_TOO_LARGE),
        ]) {
            let response = app
                .clone()
                .oneshot(request(input, [nonce; 16]))
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        assert_eq!(
            router(None, active)
                .oneshot(request(body, [3; 16]))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
}
