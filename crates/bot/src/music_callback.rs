//! Signed voice and member data callbacks for the music service.

use std::{
    sync::{Arc, Mutex, OnceLock},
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
use music_core::{
    control::{Direction, Envelope},
    occupancy::Presence,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use sqlx::PgPool;
use tokio::sync::{RwLock, Semaphore};
use twilight_model::{
    channel::ChannelType,
    id::{marker::ChannelMarker, Id},
};
use two_bot::music_commands::SignedMusic;
use two_bot_core::{internal_actions::NonceCache, ClockGuard, Secret};
use two_bot_cutover::music_history::{self, HistoryEntry};
use two_bot_cutover::music_member::{self, Candidate, MusicWrite};
use two_bot_discord::{command_identity::CommandIdentities, SharedCache};

use crate::gateway::GatewayState;

const PATH: &str = "/internal/music/channel-members";
const HUMANS: &str = "/internal/music/humans-present";
const REQUESTERS: &str = "/internal/music/requesters";
const FAVORITES: &str = "/internal/music/favorites-for";
const FAVORITE: &str = "/internal/music/favorite";
const CONFIRM: &str = "/internal/music/confirm";
const HISTORY: &str = "/internal/music/history";
const COMMAND: &str = "/internal/music/command";
const MAX_NONCES: usize = 1024;
const MAX_MEMBERS: usize = 1024;
const MAX_CANDIDATES: i64 = 350;
const DB_BUDGET: Duration = Duration::from_secs(2);

pub(crate) struct Readback {
    guild: u64,
    key: Secret<[u8; 32]>,
    cache: Arc<SharedCache>,
    replay: Mutex<(ClockGuard, NonceCache)>,
    capacity: Semaphore,
    actor: Option<Actor>,
    /// The published guild commands, known once the gateway's command runtime exists.
    identities: OnceLock<CommandIdentities>,
}

enum Actor {
    Worker(Box<SignedMusic>),
    #[cfg(test)]
    Fixture(fixture::Actor),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    guild_id: String,
    channel_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Guild {
    guild_id: String,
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
struct Requesters {
    guild_id: String,
    user_ids: Vec<String>,
    opened_ms: i64,
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum FavoriteAction {
    Add,
    Remove,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Favorite {
    guild_id: String,
    user_id: String,
    recording_mbid: String,
    interaction_id: String,
    action: FavoriteAction,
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

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum HistoryAction {
    Record {
        play: HistoryEntry,
        requested_at_ms: Option<i64>,
    },
    Recent,
    Clear,
}

impl Readback {
    pub(crate) fn from_env(guild: Option<u64>, cache: Arc<SharedCache>) -> Option<Self> {
        let key = std::env::var("MUSIC_CONTROL_HMAC").ok()?;
        let mut readback = Self::new(guild.filter(|id| *id != 0)?, lowercase_hex(&key)?, cache);
        readback.actor = SignedMusic::new(&key).map(|worker| Actor::Worker(Box::new(worker)));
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
            identities: OnceLock::new(),
        }
    }

    pub(crate) fn set_identities(&self, identities: CommandIdentities) {
        let _ = self.identities.set(identities);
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
        #[expect(
            clippy::expect_used,
            reason = "HMAC-SHA256 accepts keys of any length; InvalidLength is unreachable"
        )]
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
        self.cache
            .with_continuous_voice_snapshot(self.guild, |cache| {
                (cache.guild(guild)?.unavailable() != Some(true)).then_some(())?;
                let room = cache.channel(channel)?;
                (room.guild_id == Some(guild) && room.kind == ChannelType::GuildVoice)
                    .then_some(())?;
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

fn recording_mbid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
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
        .route(HUMANS, post(handle))
        .route(FAVORITES, post(handle))
        .route(REQUESTERS, post(handle))
        .route(FAVORITE, post(handle))
        .route(CONFIRM, post(handle))
        .route(HISTORY, post(handle))
        .route(COMMAND, post(handle))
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
        CONFIRM | REQUESTERS => 384,
        HISTORY => 512,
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
    if path != PATH && path != HUMANS {
        return tokio::time::timeout(
            DB_BUDGET,
            member_data(readback, pool, path, &bytes, &parts.headers, now),
        )
        .await
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
    }
    let target: Target = serde_json::from_slice(&bytes).map_err(|_| Code::BAD_REQUEST)?;
    if snowflake(&target.guild_id) != Some(readback.guild) {
        return Err(Code::BAD_REQUEST);
    }
    let channel = snowflake(&target.channel_id).ok_or(Code::BAD_REQUEST)?;
    let roster = readback.read(Id::new(channel), gateway);
    if path == HUMANS {
        let presence = match roster {
            Some(roster) if roster.user_ids.is_empty() => Presence::Empty,
            Some(_) => Presence::Occupied,
            None => Presence::Unverifiable,
        };
        return Ok(Json(json!({"presence": presence})).into_response());
    }
    roster
        .map(|roster| Json(roster).into_response())
        .ok_or(Code::SERVICE_UNAVAILABLE)
}

async fn member_data(
    readback: &Readback,
    pool: Option<&PgPool>,
    path: &str,
    bytes: &[u8],
    headers: &HeaderMap,
    now: u64,
) -> Result<Response, StatusCode> {
    use StatusCode as Code;
    if path == HISTORY {
        return history(readback.guild, pool, bytes).await;
    }
    if path == COMMAND {
        let input: Guild = serde_json::from_slice(bytes).map_err(|_| Code::BAD_REQUEST)?;
        if snowflake(&input.guild_id) != Some(readback.guild) {
            return Err(Code::BAD_REQUEST);
        }
        let id = readback
            .identities
            .get()
            .and_then(|identities| identities.slash_id(readback.guild, "music"))
            .ok_or(Code::NOT_FOUND)?;
        return Ok(Json(json!({"music": id.to_string()})).into_response());
    }
    if path == REQUESTERS {
        let input: Requesters = serde_json::from_slice(bytes).map_err(|_| Code::BAD_REQUEST)?;
        if snowflake(&input.guild_id) != Some(readback.guild)
            || input.user_ids.len() > 6
            || input.user_ids.iter().any(|id| snowflake(id).is_none())
            || !(1..=now.saturating_add(1_000) as i64).contains(&input.opened_ms)
        {
            return Err(Code::BAD_REQUEST);
        }
        let visible = music_member::requester_tags(
            pool.ok_or(Code::SERVICE_UNAVAILABLE)?,
            &input.guild_id,
            &input.user_ids,
            input.opened_ms,
            input.refresh,
        )
        .await
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
        return Ok(Json(visible).into_response());
    }
    if path == FAVORITE {
        let input: Favorite = serde_json::from_slice(bytes).map_err(|_| Code::BAD_REQUEST)?;
        let interaction = snowflake(&input.interaction_id).ok_or(Code::BAD_REQUEST)?;
        if snowflake(&input.guild_id) != Some(readback.guild)
            || snowflake(&input.user_id).is_none()
            || !recording_mbid(&input.recording_mbid)
        {
            return Err(Code::BAD_REQUEST);
        }
        let change = match input.action {
            FavoriteAction::Add => MusicWrite::Favorite(&input.recording_mbid),
            FavoriteAction::Remove => MusicWrite::RemoveFavorite(&input.recording_mbid),
        };
        music_member::write(
            pool.ok_or(Code::SERVICE_UNAVAILABLE)?,
            &input.guild_id,
            &input.user_id,
            interaction,
            change,
        )
        .await
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?
        .map_err(|_| Code::CONFLICT)?;
        return Ok(Code::NO_CONTENT.into_response());
    }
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
    if snowflake(&input.guild_id) != Some(readback.guild)
        || snowflake(&input.user_id).is_none()
        || headers
            .get("x-music-nonce")
            .and_then(|value| value.to_str().ok())
            != Some(&input.attempt_id)
        || !recording_mbid(&input.recording_mbid)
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
        async {
            match actor {
                Actor::Worker(worker) => worker.reserve_autoplay(bytes, &input.attempt_id).await,
                #[cfg(test)]
                Actor::Fixture(actor) => actor.reserve(&input.attempt_id).await,
            }
        },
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

async fn history(guild: u64, pool: Option<&PgPool>, bytes: &[u8]) -> Result<Response, StatusCode> {
    use StatusCode as Code;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        guild_id: String,
        operation: HistoryAction,
    }
    let input: Input = serde_json::from_slice(bytes).map_err(|_| Code::BAD_REQUEST)?;
    if snowflake(&input.guild_id) != Some(guild) {
        return Err(Code::BAD_REQUEST);
    }
    let pool = pool.ok_or(Code::SERVICE_UNAVAILABLE)?;
    let guild = &input.guild_id;
    let result = match input.operation {
        HistoryAction::Recent => music_history::recent(pool, guild)
            .await
            .map(|rows| Json(rows).into_response()),
        HistoryAction::Clear => music_history::clear(pool, guild)
            .await
            .map(|()| Code::NO_CONTENT.into_response()),
        HistoryAction::Record {
            play,
            requested_at_ms,
        } => {
            let valid_time = |millis| (1_420_070_400_000..10_000_000_000_000).contains(&millis);
            if !recording_mbid(&play.recording_mbid)
                || !valid_time(play.played_at_us / 1000)
                || requested_at_ms.is_some_and(|time| !valid_time(time))
                || !matches!(play.source.as_str(), "queue" | "similar" | "radio")
                || play.requester_user_id.as_deref().is_some_and(|id| {
                    snowflake(id).is_none() || play.source != "queue" || requested_at_ms.is_none()
                })
            {
                return Err(Code::BAD_REQUEST);
            }
            music_history::record(pool, guild, &play, requested_at_ms)
                .await
                .map(|_| Code::NO_CONTENT.into_response())
        }
    };
    result.map_err(|_| Code::SERVICE_UNAVAILABLE)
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
    use twilight_model::gateway::{
        event::Event,
        payload::incoming::{GuildCreate, UnavailableGuild},
    };

    #[tokio::test]
    async fn history_callback_requires_the_signed_guild() {
        let Some(db) = fixture::database().await else {
            return;
        };
        let key = rand::random();
        let reader = Readback::new(100, key, Arc::default());
        let app = router(
            Some(Arc::new(reader)),
            Arc::new(RwLock::new(GatewayState::Connected)),
            Some(db.pool().clone()),
        );
        let now = UNIX_EPOCH.elapsed().unwrap().as_micros();
        let record = json!({"action":"record","play":{
            "recording_mbid":fixture::SONG,"played_at_us":now,"source":"radio"
        }});
        let mut named_radio = record.clone();
        named_radio["play"]["requester_user_id"] = json!("200");
        let recent = json!({"action":"recent"});
        let clear = json!({"action":"clear"});
        use StatusCode as Code;
        for (guild, operation, status, rows) in [
            ("100", named_radio, Code::BAD_REQUEST, None),
            ("101", record.clone(), Code::BAD_REQUEST, None),
            ("100", record, Code::NO_CONTENT, None),
            ("100", recent.clone(), Code::OK, Some(1)),
            ("101", recent.clone(), Code::BAD_REQUEST, None),
            ("101", clear.clone(), Code::BAD_REQUEST, None),
            ("100", clear, Code::NO_CONTENT, None),
            ("100", recent, Code::OK, Some(0)),
        ] {
            let body = json!({"guild_id":guild,"operation":operation});
            let request = fixture::signed(HISTORY, body.to_string(), &key, rand::random());
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            if let Some(rows) = rows {
                let data = fixture::json_response(response).await;
                assert_eq!(data.as_array().unwrap().len(), rows);
                assert!(data[0]["requester_user_id"].is_null());
            }
        }
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn command_callback_names_the_published_music_command() {
        let key = rand::random();
        let reader = Arc::new(Readback::new(100, key, Arc::default()));
        let app = router(
            Some(Arc::clone(&reader)),
            Arc::new(RwLock::new(GatewayState::Connected)),
            None,
        );
        let ask = |guild, nonce| {
            let body = json!({"guild_id": guild}).to_string();
            app.clone()
                .oneshot(fixture::signed(COMMAND, body, &key, nonce))
        };
        let status = |response: Response| response.status();
        assert_eq!(
            status(ask("100", rand::random()).await.unwrap()),
            StatusCode::NOT_FOUND
        );
        let mut music = two_bot_discord::publish_commands(&[two_bot_core::CommandDefinition::new(
            "music",
            "Play music",
        )])
        .remove(0);
        music.id = Some(Id::new(9001));
        music.application_id = Some(Id::new(7));
        music.guild_id = Some(Id::new(100));
        let identities = CommandIdentities::default();
        identities.replace_guild(7, 100, &[music]).unwrap();
        reader.set_identities(identities);
        let found = ask("100", rand::random()).await.unwrap();
        assert_eq!(
            fixture::json_response(found).await,
            json!({"music": "9001"})
        );
        assert_eq!(
            status(ask("101", rand::random()).await.unwrap()),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn callback_authentication_binds_direction_body_and_nonce() {
        let key = rand::random();
        let reader = Readback::new(100, key, Arc::default());
        let body = br#"{"guild_id":"100","channel_id":"200"}"#;
        let mut headers = HeaderMap::new();
        let nonce = rand::random::<[u8; 16]>();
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

        let key = rand::random();
        let [lookup, anonymous, refused, named, erased, readded, stale] = rand::random();
        let mut reader = Readback::new(100, key, Arc::default());
        reader.actor = Some(Actor::Fixture(fixture::Actor::new(pool.clone(), refused)));
        let app = router(
            Some(Arc::new(reader)),
            Arc::new(RwLock::new(GatewayState::Connected)),
            Some(pool.clone()),
        );
        let call = |path, input: serde_json::Value, nonce| {
            app.clone()
                .oneshot(fixture::signed(path, input.to_string(), &key, nonce))
        };
        let list = || json!({"guild_id":"100","user_ids":["200"]});
        let read = fixture::json_response;
        let response = call(FAVORITES, list(), lookup).await.unwrap();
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
            "candidate_version":version,"attempt_id":hex::encode(nonce)})
        };
        assert_eq!(
            read(call(CONFIRM, pick(anonymous), anonymous).await.unwrap()).await["show_name"],
            false
        );
        let status =
            |nonce| async move { call(CONFIRM, pick(nonce), nonce).await.unwrap().status() };
        assert_eq!(status(anonymous).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(refused).await, StatusCode::SERVICE_UNAVAILABLE);
        fixture::enable_name(pool).await;
        assert_eq!(
            read(call(CONFIRM, pick(named), named).await.unwrap()).await["show_name"],
            true
        );
        music_member::erase_departed_member(pool, "100", "200")
            .await
            .unwrap();
        assert_eq!(status(erased).await, StatusCode::CONFLICT);
        fixture::save(pool).await;
        assert_ne!(
            read(call(FAVORITES, list(), readded).await.unwrap()).await["favorites"][0]
                ["candidate_version"],
            *version
        );
        assert_eq!(status(stale).await, StatusCode::CONFLICT);
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn card_recheck_keeps_an_opted_out_departure_hidden() {
        let Some(db) = fixture::database().await else {
            return;
        };
        let pool = db.pool();
        let guild = "100000000000000001";
        let member = "200000000000000001";
        let other = "200000000000000002";
        let key = rand::random();
        let reader = Readback::new(guild.parse().unwrap(), key, Arc::default());
        let app = router(
            Some(Arc::new(reader)),
            Arc::new(RwLock::new(GatewayState::Connected)),
            Some(pool.clone()),
        );
        let opened = UNIX_EPOCH.elapsed().unwrap().as_millis();
        let visible = async |refresh: bool| {
            let mut body = json!({"guild_id":guild,"user_ids":[member,other],"opened_ms":opened});
            if refresh {
                body["refresh"] = json!(true);
            }
            let req = fixture::signed(REQUESTERS, body.to_string(), &key, rand::random());
            fixture::json_response(app.clone().oneshot(req).await.unwrap()).await
        };
        assert_eq!(visible(false).await, json!([member, other]));
        let cutover = two_bot_cutover::CutoverDb::from_pool(pool.clone());
        two_bot_cutover::privacy::opt_out_member(&cutover, guild, member, "fixture-music-opt-out")
            .await
            .unwrap();
        music_member::erase_departed_member(pool, guild, member)
            .await
            .unwrap();
        assert_eq!(visible(true).await, json!([other]));
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn signed_requester_display_checks_pending_and_fulfilled_erasure() {
        use two_bot_cutover::{
            deletion_intake::request_member_deletion, retention::fulfill_user_deletion,
        };

        let Some(db) = fixture::database().await else {
            return;
        };
        let pool = db.pool();
        let guild = "100000000000000001";
        let member = "200000000000000001";
        let other = "200000000000000002";
        let key = rand::random();
        let reader = Readback::new(guild.parse().unwrap(), key, Arc::default());
        let app = router(
            Some(Arc::new(reader)),
            Arc::new(RwLock::new(GatewayState::Connected)),
            Some(pool.clone()),
        );
        let body = json!({"guild_id":guild,"user_ids":[member,other],"opened_ms":UNIX_EPOCH.elapsed().unwrap().as_millis()}).to_string();
        let visible = || async {
            let req = fixture::signed(REQUESTERS, body.clone(), &key, rand::random());
            fixture::json_response(app.clone().oneshot(req).await.unwrap()).await
        };
        assert_eq!(visible().await, json!([member, other]));
        let request_id = request_member_deletion(pool, guild, member, "300")
            .await
            .unwrap()
            .request_id;
        assert_eq!(visible().await, json!([other]));
        fulfill_user_deletion(pool, &request_id).await.unwrap();
        assert_eq!(visible().await, json!([other]));
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn signed_favorite_actions_preserve_scope_and_erasure_ordering() {
        fixture::exercise_favorite_actions().await;
    }

    fn voice(user: &str, channel: Option<&str>) -> Event {
        Event::VoiceStateUpdate(Box::new(serde_json::from_value(json!({
            "guild_id": "100", "user_id": user, "channel_id": channel, "session_id": "fixture",
            "deaf": false, "mute": true, "self_deaf": false, "self_mute": false, "self_video": false, "suppress": false
        })).unwrap()))
    }

    fn guild_snapshot() -> Event {
        let mut guild: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/voice_guild.json")).unwrap();
        guild["members"].as_array_mut().unwrap().push(json!({
            "user": {"id":"321","username":"fixture-member","discriminator":"0","bot":false},
            "roles": [], "deaf":false, "mute":true, "joined_at":"2026-09-30T00:00:00.000000+00:00", "flags":0
        }));
        Event::GuildCreate(Box::new(GuildCreate::Available(
            serde_json::from_value(guild).unwrap(),
        )))
    }

    #[tokio::test]
    async fn occupancy_requires_a_continuous_snapshot_and_returns_no_roster() {
        let cache = Arc::new(SharedCache::default());
        let key = rand::random();
        let gateway = Arc::new(RwLock::new(GatewayState::Connected));
        let reader = Arc::new(Readback::new(100, key, Arc::clone(&cache)));
        let app = router(Some(Arc::clone(&reader)), Arc::clone(&gateway), None);
        let presence = || async {
            let response = app
                .clone()
                .oneshot(fixture::signed(
                    HUMANS,
                    json!({"guild_id":"100","channel_id":"200"}).to_string(),
                    &key,
                    rand::random(),
                ))
                .await
                .unwrap();
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            fixture::json_response(response).await
        };
        let unknown = json!({"presence":"unverifiable"});
        assert_eq!(presence().await, unknown);
        let snapshot = guild_snapshot();
        let old_generation = cache.voice_generation();
        cache.update(&snapshot);
        cache.update(&voice("999", Some("200")));
        assert_eq!(presence().await, json!({"presence":"empty"}));
        cache.update(&voice("321", Some("200")));
        assert_eq!(presence().await, json!({"presence":"occupied"}));

        *gateway.write().await = GatewayState::Armed;
        assert_eq!(presence().await, unknown);
        cache.update(&voice("321", None));
        cache.update(&Event::Resumed);
        *gateway.write().await = GatewayState::Connected;
        assert_eq!(presence().await, json!({"presence":"empty"}));

        cache.break_voice_continuity();
        cache.update(&snapshot);
        cache.confirm_voice_snapshot(100, old_generation);
        cache.update(&Event::Resumed);
        assert_eq!(presence().await, unknown);
        assert!(reader.read(Id::new(200), &gateway).is_none());

        let current_generation = cache.voice_generation();
        cache.update(&snapshot);
        cache.confirm_voice_snapshot(100, current_generation);
        cache.update(&voice("999", Some("200")));
        assert_eq!(presence().await, json!({"presence":"empty"}));
        cache.update(&voice("321", Some("200")));
        assert_eq!(presence().await, json!({"presence":"occupied"}));
        cache.update(&voice("777", Some("200")));
        assert_eq!(presence().await, unknown);
        cache.update(&Event::UnavailableGuild(UnavailableGuild {
            id: Id::new(100),
        }));
        assert!(cache.with_continuous_voice_snapshot(100, |_| ()).is_none());
    }

    #[tokio::test]
    async fn roster_requires_live_complete_cache_and_excludes_bots() {
        let cache = Arc::new(SharedCache::default());
        let key = rand::random();
        let reader = Readback::new(100, key, Arc::clone(&cache));
        let active = Arc::new(RwLock::new(GatewayState::Connected));
        assert!(reader.read(Id::new(200), &active).is_none());

        cache.update(&guild_snapshot());
        for id in ["321", "999"] {
            cache.update(&voice(id, Some("200")));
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
