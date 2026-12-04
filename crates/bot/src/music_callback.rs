//! Signed voice and member data callbacks for the music service.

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
use hmac::{Hmac, KeyInit, Mac};
use music_core::control::{Direction, Envelope};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use sqlx::PgPool;
use tokio::sync::{RwLock, Semaphore};
use twilight_model::{
    channel::ChannelType,
    id::{marker::ChannelMarker, Id},
};
use two_bot_core::{internal_actions::NonceCache, ClockGuard, Secret};
use two_bot_cutover::music_member::{self, Candidate};
use two_bot_discord::SharedCache;

use crate::gateway::GatewayState;

const PATH: &str = "/internal/music/channel-members";
const FAVORITES: &str = "/internal/music/favorites-for";
const CONFIRM: &str = "/internal/music/confirm";
const MAX_NONCES: usize = 1024;
const MAX_MEMBERS: usize = 1024;
// 350 records with a 20-digit user, UUID and 64 hex digits fit the relay's 64 KiB.
const MAX_CANDIDATES: i64 = 350;
const DB_BUDGET: Duration = Duration::from_secs(2);

pub(crate) struct Readback {
    guild: u64,
    key: Secret<[u8; 32]>,
    cache: Arc<SharedCache>,
    replay: Mutex<(ClockGuard, NonceCache)>,
    capacity: Semaphore,
    actor: Option<crate::music_commands::SignedMusic>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Favorites {
    guild_id: String,
    user_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    guild_id: String,
    user_id: String,
    recording_mbid: String,
    candidate_version: String,
    attempt_id: String,
}

impl Readback {
    pub(crate) fn from_env(guild: Option<u64>, cache: Arc<SharedCache>) -> Option<Self> {
        // The Worker forwards this secret to the container only while music routing is enabled.
        let key = std::env::var("MUSIC_CONTROL_HMAC").ok()?;
        let mut readback = Self::new(guild.filter(|id| *id != 0)?, lowercase_hex(&key)?, cache);
        readback.actor = crate::music_commands::SignedMusic::new(&key);
        Some(readback)
    }

    fn new(guild: u64, key: [u8; 32], cache: Arc<SharedCache>) -> Self {
        Self {
            guild,
            key: Secret::new(key),
            cache,
            replay: Mutex::new((ClockGuard::new(), NonceCache::for_skew(121, 60))),
            capacity: Semaphore::new(4),
            actor: None,
        }
    }

    fn authorized(&self, path: &str, headers: &HeaderMap, body: &[u8], now_ms: u64) -> Option<()> {
        let value = |name| headers.get(name)?.to_str().ok();
        let nonce = value("x-music-nonce")?;
        let signature = lowercase_hex::<32>(value("x-music-signature")?)?;
        let timestamp = value("x-music-timestamp")?;
        let at = timestamp.parse::<u64>().ok()?;
        (timestamp.len() <= 12 && at.to_string() == timestamp).then_some(())?;
        let envelope = Envelope {
            method: "POST",
            target: path,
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

    fn version(&self, candidate: &Candidate) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.key.expose()).expect("32-byte HMAC key");
        mac.update(b"two-music-candidate-v1");
        mac.update(&candidate.fingerprint);
        mac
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
    pool: Option<PgPool>,
) -> Router {
    let Some(readback) = readback else {
        return Router::new();
    };
    Router::new()
        .route(PATH, post(handle))
        .route(FAVORITES, post(handle))
        .route(CONFIRM, post(handle))
        .with_state((readback, gateway, pool))
}

type CallbackState = (Arc<Readback>, Arc<RwLock<GatewayState>>, Option<PgPool>);

async fn handle(
    State((readback, gateway, pool)): State<CallbackState>,
    request: Request,
) -> Response {
    let outcome = serve(&readback, &gateway, pool.as_ref(), request).await;
    ([(header::CACHE_CONTROL, "no-store")], outcome).into_response()
}

async fn serve(
    readback: &Readback,
    gateway: &RwLock<GatewayState>,
    pool: Option<&PgPool>,
    request: Request,
) -> Result<Response, StatusCode> {
    use StatusCode as Code;
    if request.uri().query().is_some() {
        return Err(Code::NOT_FOUND);
    }
    let _permit = readback
        .capacity
        .try_acquire()
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
    let (parts, body) = request.into_parts();
    let path = parts.uri.path();
    let limit = match path {
        FAVORITES => 24 * 1024,
        CONFIRM => 384,
        _ => 256,
    };
    let bytes = tokio::time::timeout(Duration::from_secs(2), to_bytes(body, limit))
        .await
        .map_err(|_| Code::REQUEST_TIMEOUT)?
        .map_err(|_| Code::PAYLOAD_TOO_LARGE)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .ok_or(Code::SERVICE_UNAVAILABLE)?;
    readback
        .authorized(path, &parts.headers, &bytes, now)
        .ok_or(Code::UNAUTHORIZED)?;
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(Code::BAD_REQUEST);
    }
    if path != PATH {
        return tokio::time::timeout(
            DB_BUDGET,
            member_data(readback, pool, path, &bytes, &parts.headers),
        )
        .await
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
    }
    let target: Target = serde_json::from_slice(&bytes).map_err(|_| Code::BAD_REQUEST)?;
    if snowflake(&target.guild_id) != Some(readback.guild) {
        return Err(Code::BAD_REQUEST);
    }
    let channel = snowflake(&target.channel_id).ok_or(Code::BAD_REQUEST)?;
    readback
        .read(Id::new(channel), gateway)
        .map(|roster| Json(roster).into_response())
        .ok_or(Code::SERVICE_UNAVAILABLE)
}

async fn member_data(
    readback: &Readback,
    pool: Option<&PgPool>,
    path: &str,
    bytes: &[u8],
    headers: &HeaderMap,
) -> Result<Response, StatusCode> {
    use StatusCode as Code;
    if path == FAVORITES {
        let input: Favorites = serde_json::from_slice(bytes).map_err(|_| Code::BAD_REQUEST)?;
        if snowflake(&input.guild_id) != Some(readback.guild)
            || input.user_ids.len() > MAX_MEMBERS
            || input.user_ids.iter().any(|id| snowflake(id).is_none())
        {
            return Err(Code::BAD_REQUEST);
        }
        let rows = music_member::favorites(
            pool.ok_or(Code::SERVICE_UNAVAILABLE)?,
            &input.guild_id,
            &input.user_ids,
            MAX_CANDIDATES + 1,
        )
        .await
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
        if rows.len() > MAX_CANDIDATES as usize {
            return Err(Code::PAYLOAD_TOO_LARGE);
        }
        let favorites: Vec<_> = rows.into_iter().map(|row| json!({
            "user_id": row.user_id,
            "recording_mbid": row.recording_mbid,
            "candidate_version": hex::encode(readback.version(&row).finalize().into_bytes()),
        })).collect();
        return Ok(Json(json!({"favorites": favorites})).into_response());
    }
    let input: Confirmation = serde_json::from_slice(bytes).map_err(|_| Code::BAD_REQUEST)?;
    let version = lowercase_hex::<32>(&input.candidate_version).ok_or(Code::BAD_REQUEST)?;
    // The attempt is the envelope's single-use nonce, even if a retry is re-signed.
    if snowflake(&input.guild_id) != Some(readback.guild)
        || snowflake(&input.user_id).is_none()
        || headers
            .get("x-music-nonce")
            .and_then(|value| value.to_str().ok())
            != Some(&input.attempt_id)
        || input.recording_mbid.len() != 36
        || !input
            .recording_mbid
            .bytes()
            .enumerate()
            .all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
            })
    {
        return Err(Code::BAD_REQUEST);
    }
    let actor = readback.actor.as_ref().ok_or(Code::SERVICE_UNAVAILABLE)?;
    let result = music_member::confirm(
        pool.ok_or(Code::SERVICE_UNAVAILABLE)?,
        &input.guild_id,
        input.user_id,
        &input.recording_mbid,
        |row| readback.version(row).verify_slice(&version).is_ok(),
        actor.reserve_autoplay(bytes, &input.attempt_id),
    )
    .await
    .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
    let show_name = match result {
        music_member::Confirmation::Accepted { show_name } => show_name,
        music_member::Confirmation::Stale => return Err(Code::CONFLICT),
        music_member::Confirmation::Refused => return Err(Code::SERVICE_UNAVAILABLE),
    };
    Ok(Json(json!({"attempt_id": input.attempt_id, "show_name": show_name})).into_response())
}

#[cfg(test)]
#[path = "../tests/fixtures/music_callback.rs"]
mod fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use serde_json::json;
    use tower::ServiceExt;
    use twilight_model::gateway::{event::Event, payload::incoming::GuildCreate};

    #[test]
    fn callback_authentication_binds_direction_body_and_nonce() {
        let key = rand::random();
        let reader = Readback::new(100, key, Arc::default());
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
        let signature = |direction| hex::encode(envelope.sign(&key, direction)).parse().unwrap();
        headers.insert("x-music-signature", signature(Direction::ToMusic));
        assert!(reader.authorized(PATH, &headers, body, 1_000_000).is_none());
        headers.insert("x-music-signature", signature(Direction::ToBot));
        assert!(reader
            .authorized(FAVORITES, &headers, body, 1_000_000)
            .is_none());
        assert!(reader
            .authorized(PATH, &headers, b"{}", 1_000_000)
            .is_none());
        assert!(reader.authorized(PATH, &headers, body, 1_000_000).is_some());
        assert!(reader.authorized(PATH, &headers, body, 1_000_001).is_none());
        let fresh_reader = Readback::new(100, key, Arc::default());
        assert!(fresh_reader
            .authorized(PATH, &headers, body, 1_061_000)
            .is_none());
    }

    #[tokio::test]
    async fn favorites_and_confirmation_share_the_member_write_fence() {
        let Some(db) = fixture::database().await else {
            return;
        };
        let pool = db.pool();
        fixture::save(pool).await;

        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let key = rand::random();
        let mut reader = Readback::new(100, key, Arc::default());
        reader.actor = Some(
            crate::music_commands::SignedMusic::new(&hex::encode(key))
                .unwrap()
                .at_fixture(socket.local_addr().unwrap()),
        );
        let actor = fixture::actor(socket, pool.clone());
        let app = router(
            Some(Arc::new(reader)),
            Arc::new(RwLock::new(GatewayState::Connected)),
            Some(pool.clone()),
        );
        let call = |path, input: serde_json::Value, nonce| {
            app.clone()
                .oneshot(fixture::signed(path, input.to_string(), &key, [nonce; 16]))
        };
        let list = || json!({"guild_id":"100","user_ids":["200"]});
        let read = fixture::json_response;
        let response = call(FAVORITES, list(), 10).await.unwrap();
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let rows = read(response).await;
        let version = &rows["favorites"][0]["candidate_version"];
        assert_eq!(
            rows,
            json!({"favorites":[{"user_id":"200","recording_mbid":fixture::SONG,"candidate_version":version}]})
        );
        assert_eq!(version.as_str().unwrap().len(), 64);
        let pick = |nonce| {
            json!({"guild_id":"100","user_id":"200","recording_mbid":fixture::SONG,
            "candidate_version":version,"attempt_id":hex::encode([nonce; 16])})
        };
        assert_eq!(
            read(call(CONFIRM, pick(11), 11).await.unwrap()).await["show_name"],
            false
        );
        let status =
            |body, nonce| async move { call(CONFIRM, body, nonce).await.unwrap().status() };
        assert_eq!(status(pick(11), 11).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(pick(16), 16).await, StatusCode::SERVICE_UNAVAILABLE);
        sqlx::query(
            "INSERT INTO music_member_settings (guild_id, member_user_id, show_name)
            VALUES ('100', '200', true)",
        )
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(
            read(call(CONFIRM, pick(12), 12).await.unwrap()).await["show_name"],
            true
        );
        music_member::erase_departed_member(pool, "100", "200")
            .await
            .unwrap();
        assert_eq!(status(pick(13), 13).await, StatusCode::CONFLICT);
        fixture::save(pool).await;
        assert_ne!(
            read(call(FAVORITES, list(), 14).await.unwrap()).await["favorites"][0]
                ["candidate_version"],
            *version
        );
        assert_eq!(status(pick(15), 15).await, StatusCode::CONFLICT);
        actor.abort();
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn roster_requires_live_complete_cache_and_excludes_bots() {
        let cache = Arc::new(SharedCache::default());
        let key = rand::random();
        let reader = Readback::new(100, key, Arc::clone(&cache));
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

        let app = router(Some(Arc::new(reader)), Arc::clone(&active), None);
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
            .sign(&key, Direction::ToBot);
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
            router(None, active, None)
                .oneshot(request(body, [3; 16]))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
}
