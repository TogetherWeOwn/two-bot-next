#![cfg(test)]

use super::*;
use sqlx::ConnectOptions;
use tokio::sync::Notify;
use twilight_model::{channel::Channel, guild::Permissions};
use two_bot::voice_rooms::{RoomWrites, VoiceEventSink, VoiceRuntime, WriteGuard};
use two_bot_core::{
    voice_rooms::{CreatorChannel, NewRoomSpec, VoiceRoom},
    voice_text_channel::TextChannelPlan,
    Snowflake,
};
use two_bot_cutover::voice_rooms::PgRoomStore;
use two_bot_discord::voice_rooms::{RoomChannelAttributes, RoomHttpError};

#[path = "retention.rs"]
mod retention;

const VOICE_GUILD: &str = "444444444444444444";
const VOICE_GUILD_ID: u64 = 444444444444444444;

#[derive(Clone, Default)]
struct DeleteOnly(Arc<AtomicU64>);

impl RoomWrites for DeleteOnly {
    async fn create(
        &self,
        _: u64,
        _: &str,
        _: &RoomChannelAttributes,
        _: WriteGuard,
    ) -> Result<Channel, RoomHttpError> {
        panic!("reconciliation must not create a room");
    }
    async fn move_member(
        &self,
        _: u64,
        _: u64,
        _: u64,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        panic!("reconciliation must not move a member");
    }
    async fn disconnect(&self, _: u64, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        panic!("reconciliation must not disconnect a member");
    }
    async fn deny_connect(&self, _: u64, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        panic!("reconciliation must not deny connect");
    }
    async fn delete(&self, channel: u64, guard: WriteGuard) -> Result<(), RoomHttpError> {
        assert_eq!(channel, 700);
        if !guard() {
            return Err(RoomHttpError::Cancelled);
        }
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn rename(&self, _: u64, _: &str) -> Result<(), RoomHttpError> {
        panic!("reconciliation must not rename a room");
    }
    async fn set_user_limit(&self, _: u64, _: u32, _: WriteGuard) -> Result<(), RoomHttpError> {
        panic!("reconciliation must not change a room limit");
    }
    async fn download_attachment(&self, _: &str, _: usize) -> Result<Vec<u8>, RoomHttpError> {
        panic!("reconciliation must not download an import file");
    }

    async fn create_companion(
        &self,
        _: &TextChannelPlan,
        _: Snowflake,
        _: WriteGuard,
    ) -> Result<Channel, RoomHttpError> {
        panic!("reconciliation must not create a companion");
    }
    async fn grant_companion_view(
        &self,
        _: Snowflake,
        _: Snowflake,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        panic!("reconciliation must not grant companion view");
    }
    async fn revoke_companion_view(
        &self,
        _: Snowflake,
        _: Snowflake,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        panic!("reconciliation must not revoke companion view");
    }
}

struct RecordingVoice {
    runtime: VoiceRuntime<PgRoomStore, DeleteOnly>,
    leaves: AtomicU64,
    disconnects: AtomicU64,
}

impl VoiceEventSink for RecordingVoice {
    fn handle(
        &self,
        event: &twilight_gateway::Event,
        cache: &twilight_cache_inmemory::DefaultInMemoryCache,
    ) {
        if matches!(event, twilight_gateway::Event::MemberRemove(_)) {
            self.leaves.fetch_add(1, Ordering::Relaxed);
        }
        self.runtime.handle(event, cache);
    }
    fn presence(&self, update: &twilight_model::gateway::payload::incoming::PresenceUpdate) {
        self.runtime.presence(update);
    }
    fn disconnect(&self) {
        self.disconnects.fetch_add(1, Ordering::Relaxed);
        self.runtime.disconnect();
    }
    fn disconnect_from_drop(&self) {
        self.disconnects.fetch_add(1, Ordering::Relaxed);
        self.runtime.disconnect_from_drop();
    }
    fn needs_bootstrap(&self, cache: &twilight_cache_inmemory::DefaultInMemoryCache) -> bool {
        self.runtime.needs_bootstrap(cache)
    }
}

fn voice_leave(seq: u64) -> Value {
    let mut packet = leave(seq);
    packet["d"]["guild_id"] = json!(VOICE_GUILD);
    packet
}

async fn cold_voice_gateway(
    release_ready: Arc<Notify>,
    rooms_enabled: bool,
    fresh_sequence: u64,
) -> MockGateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let gateway_url = url.clone();
    let (sender, auth) = mpsc::channel(4);
    let task = tokio::spawn(async move {
        for connection in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
            ws.send(Message::text(
                json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string(),
            ))
            .await
            .unwrap();
            while let Some(Ok(message)) = ws.next().await {
                if !message.is_text() {
                    continue;
                }
                let packet: Value = serde_json::from_str(message.as_text().unwrap()).unwrap();
                match packet["op"].as_u64() {
                    Some(1) => ws
                        .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                        .await
                        .unwrap(),
                    Some(2 | 6) => {
                        sender.send(packet).await.unwrap();
                        if connection == 0 {
                            for packet in [
                                voice_leave(2),
                                voice_leave(3),
                                json!({"op":0,"s":4,"t":"RESUMED","d":{}}),
                            ] {
                                ws.send(Message::text(packet.to_string())).await.unwrap();
                            }
                            if !rooms_enabled {
                                let mut live_leave = voice_leave(5);
                                live_leave["d"]["user"]["id"] = json!("78");
                                ws.send(Message::text(live_leave.to_string()))
                                    .await
                                    .unwrap();
                            }
                        } else {
                            release_ready.notified().await;
                            let mut packet = ready(&gateway_url, "voice-session");
                            packet["d"]["guilds"] = json!([{"id":VOICE_GUILD,"unavailable":true}]);
                            ws.send(Message::text(packet.to_string())).await.unwrap();
                            let fixture = include_str!("../../tests/fixtures/voice_guild.json")
                                .replace("\"100\"", &format!("\"{VOICE_GUILD}\""));
                            let mut guild: Value = serde_json::from_str(&fixture).unwrap();
                            let allowed = Permissions::VIEW_CHANNEL
                                | Permissions::CONNECT
                                | Permissions::MANAGE_CHANNELS
                                | Permissions::MOVE_MEMBERS
                                | Permissions::MANAGE_ROLES;
                            guild["roles"][0]["permissions"] = json!(allowed.bits().to_string());
                            guild["channels"].as_array_mut().unwrap().push(json!({
                                "id":"700","guild_id":VOICE_GUILD,"type":2,"name":"tracked room","parent_id":"400","permission_overwrites":[]
                            }));
                            ws.send(Message::text(
                                json!({"op":0,"s":fresh_sequence,"t":"GUILD_CREATE","d":guild})
                                    .to_string(),
                            ))
                            .await
                            .unwrap();
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    MockGateway { url, auth, task }
}

#[tokio::test]
async fn cold_voice_resume_commits_replay_before_identify_and_reconciles_stored_rooms() {
    cold_voice_resume(true, false).await;
    cold_voice_resume(false, false).await;
    cold_voice_resume(true, true).await;
}

async fn cold_voice_resume(rooms_enabled: bool, gap: bool) {
    use crate::voice_snapshot::{new_shared_cache, read_voice_total};
    let mut db = TestDb::new().await;
    db.store = GatewaySessionStore::new(db.pool.clone(), VOICE_GUILD.to_owned(), 0)
        .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
            Some("ws://127.0.0.1:1"),
        ));
    let release = Arc::new(Notify::new());
    let fresh_sequence = 2 + u64::from(gap);
    let mut mock = cold_voice_gateway(release.clone(), rooms_enabled, fresh_sequence).await;
    db.store
        .commit_dispatch(
            &checkpoint("saved-session", 2, &mock.url),
            FunnelBatch {
                events: vec![FunnelEvent {
                    guild_id: VOICE_GUILD_ID,
                    ..event(EventType::MemberLeave, "2026-09-30T00:00:00.000Z")
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let rooms = PgRoomStore::new(db.pool.clone());
    rooms
        .add_creator(&CreatorChannel::new(VOICE_GUILD_ID, 200))
        .await
        .unwrap();
    rooms
        .add_room(&VoiceRoom::from_spec(
            NewRoomSpec {
                guild_id: VOICE_GUILD_ID,
                creator_channel_id: 200,
                owner_id: 300,
                seed: 7,
                created_at: "2026-09-30T00:00:00.000Z".to_owned(),
            },
            700,
        ))
        .await
        .unwrap();
    let writes = DeleteOnly::default();
    let deletions = writes.0.clone();
    let store = rooms.clone();
    let voice = Arc::new(RecordingVoice {
        runtime: VoiceRuntime::new(
            move || (store.clone(), writes.clone()),
            Duration::from_millis(10),
            true,
        )
        .with_empty_grace(Duration::ZERO),
        leaves: AtomicU64::new(0),
        disconnects: AtomicU64::new(0),
    });
    ensure_crypto_provider();
    let saved = load_boot_session(&db.store).await.unwrap();
    let shard = crate::gateway::build_shard(
        TOKEN.into(),
        two_bot_discord::gateway_intents(false),
        saved.as_ref(),
        Some(&mock.url),
    );
    let cache = new_shared_cache();
    let buffer = GatewayFunnelBuffer::from_milestones(db.store.milestones().await.unwrap());
    let pipeline = Arc::new(two_bot_discord::OrderedLevelingPipeline::with_shared_cache(
        buffer.clone(),
        None,
        two_bot_discord::NoInvites,
        buffer,
        cache.clone(),
    ));
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let sink = rooms_enabled.then(|| voice.clone() as Arc<dyn VoiceEventSink>);
    let shard_state = crate::gateway::ShardState::from(state.clone());
    let fact_capture = Arc::clone(&shard_state.fact_capture);
    let runner = tokio::spawn(run_shard(
        shard,
        pipeline.clone(),
        shard_state,
        db.store.clone(),
        None,
        None,
        None,
        None,
        sink,
        std::future::pending(),
    ));
    let resume = mock.authentication().await;
    assert_eq!(resume["op"], 6);
    assert_eq!(resume["d"]["seq"], 2);
    if !rooms_enabled {
        wait_sequence(&db.store, 5).await;
        wait_connected(&state).await;
        let saved = db.store.load().await.unwrap().unwrap();
        assert_eq!(
            (saved.session_id.as_str(), saved.sequence),
            ("saved-session", 5)
        );
        assert_eq!(db.count().await, 3);
        assert!(read_voice_total(&cache, VOICE_GUILD_ID).is_err());
        runner.abort();
        let _ = runner.await;
        mock.task.abort();
        db.close().await;
        return;
    }
    assert_eq!(mock.authentication().await["op"], 2);
    // The resumed session is closed and the new one is not open yet. Nothing
    // shows that an event from now would arrive, so capture starts over.
    let reopening = two_bot_core::funnel::now_millis_for_test();
    let resumed = fact_capture.since_ms().expect("replay received");
    assert!(resumed <= reopening);
    let saved = db.store.load().await.unwrap().unwrap();
    assert_eq!(
        (saved.session_id.as_str(), saved.sequence),
        ("saved-session", 4)
    );
    assert_eq!(db.count().await, 2);
    assert_eq!(voice.leaves.load(Ordering::Relaxed), 1);
    assert_eq!(*state.read().await, GatewayState::Armed);
    assert!(pipeline.cache().current_user().is_none());
    assert!(voice.runtime.worker_status(VOICE_GUILD_ID).await.is_none());
    assert!(voice.disconnects.load(Ordering::Relaxed) >= 1);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !rooms
            .rooms_in_guild(VOICE_GUILD_ID)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("authoritative snapshot reconciles tracked room");
    assert_eq!(deletions.load(Ordering::Relaxed), 1);
    assert_eq!(pipeline.cache().current_user().unwrap().id.get(), 999);
    assert_eq!(
        voice
            .runtime
            .worker_status(VOICE_GUILD_ID)
            .await
            .unwrap()
            .tracked_rooms,
        0
    );
    wait_sequence(&db.store, fresh_sequence).await;
    assert_eq!(
        db.store.load().await.unwrap().unwrap().session_id,
        "voice-session"
    );
    wait_connected(&state).await;
    assert!(fact_capture.since_ms().expect("fresh session") >= reopening);
    assert_eq!(cache.voice_generation(), u64::from(gap));
    assert_eq!(
        cache.with_continuous_voice_snapshot(VOICE_GUILD_ID, |_| ()),
        Some(())
    );
    let disconnects = voice.disconnects.load(Ordering::Relaxed);
    runner.abort();
    let _ = runner.await;
    assert!(voice.disconnects.load(Ordering::Relaxed) > disconnects);
    mock.task.abort();
    drop(voice);
    db.close().await;
}

#[tokio::test]
async fn voice_startup_uses_dml_role_without_migration_ledger_access() {
    let db = TestDb::new().await;
    let role = format!("{}_runtime", db.schema);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {role} NOLOGIN; GRANT USAGE ON SCHEMA {schema} TO {role}; GRANT SELECT, INSERT, UPDATE, DELETE ON {schema}.voice_creators, {schema}.voice_rooms TO {role}", schema = db.schema
    ))).execute(&db.admin).await.unwrap();
    let mut url = database_guard::test_options().to_url_lossy();
    url.query_pairs_mut().append_pair(
        "options",
        &format!("-c search_path={} -c role={role}", db.schema),
    );
    let restricted = PgPoolOptions::new()
        .max_connections(1)
        .connect(url.as_str())
        .await
        .unwrap();
    let current: String = sqlx::query_scalar("SELECT current_user")
        .fetch_one(&restricted)
        .await
        .unwrap();
    let ledger = sqlx::query("SELECT * FROM _sqlx_migrations")
        .execute(&restricted)
        .await;
    let config = two_bot_core::Config {
        discord_token: Some(two_bot_core::Secret::new(TOKEN.to_owned())),
        database_url: Some(two_bot_core::Secret::new(url.to_string())),
        listen_addr: "127.0.0.1:0".to_owned(),
        guild_id: Some(100),
    };
    let (shutdown, latched) = tokio::sync::watch::channel(false);
    let boot = crate::gateway::connect_voice_runtime(&config, true).await;
    let sink = crate::gateway::build_voice_runtime(boot, latched).await;
    let enabled = sink.is_some();
    if let Some((_, flush)) = sink {
        shutdown.send(true).expect("flush loop holds the receiver");
        flush.await.expect("flush loop joins after shutdown");
    }
    restricted.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP OWNED BY {role}; DROP ROLE {role}"
    )))
    .execute(&db.admin)
    .await
    .unwrap();
    db.close().await;
    assert_eq!(current, role);
    assert!(
        matches!(ledger, Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42501"))
    );
    assert!(
        enabled,
        "DML-only voice startup must not attempt migrations"
    );
}

#[tokio::test]
async fn voice_startup_failure_closes_voice_pool() {
    let db = TestDb::new().await;
    let url = database_guard::test_options().to_url_lossy();
    let config = two_bot_core::Config {
        discord_token: Some(two_bot_core::Secret::new("bad\ntoken".to_owned())),
        database_url: Some(two_bot_core::Secret::new(url.to_string())),
        listen_addr: "127.0.0.1:0".to_owned(),
        guild_id: None,
    };
    let boot = crate::gateway::connect_voice_runtime(&config, true)
        .await
        .expect("voice pool connects before setup fails");
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(boot.pool())
        .await
        .expect("records voice pool backend pid");
    let (_shutdown, latched) = tokio::sync::watch::channel(false);
    let sink = crate::gateway::build_voice_runtime(Some(boot), latched).await;
    assert!(sink.is_none(), "invalid voice setup must disable voice");

    let mut remaining = 1_i64;
    for _ in 0..250 {
        remaining = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE pid = $1")
            .bind(pid)
            .fetch_one(&db.admin)
            .await
            .expect("reads pg_stat_activity");
        if remaining == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    db.close().await;
    assert_eq!(
        remaining, 0,
        "voice startup failure must close the voice pool backend (pid {pid})"
    );
}

#[tokio::test]
async fn voice_runtime_gives_back_its_idle_connections() {
    let url = database_guard::test_options().to_url_lossy();
    let config = two_bot_core::Config {
        discord_token: Some(two_bot_core::Secret::new(TOKEN.to_owned())),
        database_url: Some(two_bot_core::Secret::new(url.to_string())),
        listen_addr: "127.0.0.1:0".to_owned(),
        guild_id: None,
    };
    let boot = crate::gateway::connect_voice_runtime(&config, true)
        .await
        .expect("voice pool connects");
    let pool = boot.pool().clone();
    let (shutdown, latched) = tokio::sync::watch::channel(false);
    let (sink, flush) = crate::gateway::build_voice_runtime(Some(boot), latched)
        .await
        .expect("voice runtime builds");

    let all = || futures_util::future::try_join_all((0..5).map(|_| pool.acquire()));
    let settles_at = async |size: u32| {
        for _ in 0..500 {
            if pool.size() == size && pool.num_idle() == size as usize - 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pool.size()
    };

    let mut burst = all().await.expect("acquire five connections");
    let mut in_use = burst.pop().expect("five connections");
    drop(burst);
    assert_eq!(settles_at(5).await, 5, "one is in use and four are idle");

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::time::resume();
    assert_eq!(settles_at(2).await, 2, "one is in use and one stays ready");
    sqlx::query("SELECT 1")
        .execute(&mut *in_use)
        .await
        .expect("in-use connection still works");
    drop(in_use);

    assert_eq!(
        all().await.expect("regrow to five").len(),
        5,
        "the pool can grow again"
    );
    shutdown.send(true).expect("flush loop holds the receiver");
    flush.await.expect("flush loop joins after shutdown");
    drop(sink);
    pool.close().await;
}
