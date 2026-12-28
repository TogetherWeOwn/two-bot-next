#![cfg(test)]

//! Real websocket dispatch acceptance; no direct invocation of retention hooks
//! substitutes for queue/cancel assertions. Nested under voice to reuse its
//! no-network RoomWrites fixture without modifying any prior assertions.
use super::*;
use crate::gateway::ShardState;
use crate::membership::Membership;
use tokio::sync::watch;
use two_bot_cutover::gateway_session::GatewayCapture;
use two_bot_cutover::retention::{
    handle_guild_delete, request_user_deletion, run_retention, run_retention_with_cutover,
    RetentionMode, V12Cutover,
};
use two_bot_testsupport::TestDatabase;

const RETENTION_GUILD: &str = "111111111111111111";
const RETENTION_GUILD_ID: u64 = 111111111111111111;
const RETENTION_MEMBER: &str = "333333333333333333";

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure retention gateway fixtures"
            );
            eprintln!("SKIP retention gateway database fixture: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("guarded retention gateway fixture"),
    )
}

struct Peer {
    url: String,
    packets: mpsc::Sender<Value>,
    auth: mpsc::Receiver<Value>,
    #[allow(dead_code)]
    heartbeat_sequence: watch::Receiver<Option<u64>>,
    task: JoinHandle<()>,
}
impl Peer {
    async fn new() -> Self {
        Self::with_heartbeat_interval(45_000).await
    }
    async fn with_heartbeat_interval(heartbeat_interval_ms: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (packets, mut input) = mpsc::channel::<Value>(16);
        let (auth_tx, auth) = mpsc::channel(2);
        let (heartbeat_tx, heartbeat_sequence) = watch::channel(None);
        let task = tokio::spawn(async move {
            // A closed connection is followed by the next one, as after a reconnect.
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
                ws.send(Message::text(
                    json!({"op":10,"d":{"heartbeat_interval":heartbeat_interval_ms}}).to_string(),
                ))
                .await
                .unwrap();
                loop {
                    tokio::select! {
                        packet = input.recv() => match packet {
                            Some(packet) => { if ws.send(Message::text(packet.to_string())).await.is_err() { break; } }
                            None => return,
                        },
                        message = ws.next() => {
                            let Some(Ok(message)) = message else { break };
                            if message.is_close() { break; }
                            if !message.is_text() { continue; }
                            let packet: Value = serde_json::from_str(message.as_text().unwrap()).unwrap();
                            let op = packet["op"].as_u64();
                            if op == Some(1) {
                                let _ = heartbeat_tx.send_replace(packet["d"].as_u64());
                            }
                            if op == Some(1)
                                && ws
                                    .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                            if matches!(op, Some(2 | 6)) && auth_tx.send(packet).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        Self {
            url,
            packets,
            auth,
            heartbeat_sequence,
            task,
        }
    }
    async fn authentication(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), self.auth.recv())
            .await
            .expect("gateway handshake deadline")
            .expect("gateway authenticates")
    }
    async fn send(&self, packet: Value) {
        self.packets.send(packet).await.unwrap();
    }
    async fn close(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

fn delete(seq: u64, unavailable: Option<bool>) -> Value {
    let mut data = json!({"id":RETENTION_GUILD});
    if let Some(value) = unavailable {
        data["unavailable"] = json!(value);
    }
    json!({"op":0,"s":seq,"t":"GUILD_DELETE","d":data})
}

fn create(seq: u64, unavailable: bool) -> Value {
    let data = if unavailable {
        json!({"id":RETENTION_GUILD,"unavailable":true})
    } else {
        let fixture = include_str!("../../tests/fixtures/voice_guild.json")
            .replace("\"100\"", &format!("\"{RETENTION_GUILD}\""));
        let mut guild: Value = serde_json::from_str(&fixture).unwrap();
        guild["channels"].as_array_mut().unwrap().push(json!({"id":"700","guild_id":RETENTION_GUILD,"type":2,"name":"fixture room","parent_id":"400","position":1,"permission_overwrites":[],"user_limit":0,"bitrate":64000}));
        guild
    };
    json!({"op":0,"s":seq,"t":"GUILD_CREATE","d":data})
}

struct RunningGateway {
    store: GatewaySessionStore,
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<(), sqlx::Error>>,
    #[allow(dead_code)]
    state: Arc<RwLock<GatewayState>>,
    fresh: bool,
}

async fn start_runner(
    pool: &PgPool,
    peer: &Peer,
    voice: Option<Arc<dyn VoiceEventSink>>,
) -> RunningGateway {
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    start_runner_with(pool, peer, voice, state.into()).await
}

async fn start_runner_with(
    pool: &PgPool,
    peer: &Peer,
    voice: Option<Arc<dyn VoiceEventSink>>,
    shard_state: ShardState,
) -> RunningGateway {
    ensure_crypto_provider();
    let store = GatewaySessionStore::new(pool.clone(), RETENTION_GUILD.to_owned(), 0)
        .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
            Some(&peer.url),
        ));
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
        .bind(&peer.url)
        .execute(pool)
        .await
        .unwrap();
    let saved = load_boot_session(&store).await.unwrap();
    let shard = transport::test_shard(saved.as_ref(), &peer.url, None)
        .expect("retention fixture uses a loopback gateway");
    let pipeline = Arc::new(build_pipeline(store.milestones().await.unwrap(), None));
    let state = Arc::clone(&shard_state.readiness);
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(run_shard(
        shard,
        pipeline,
        shard_state,
        store.clone(),
        None,
        None,
        None,
        None,
        voice,
        crate::server::shutdown_requested(rx),
    ));
    RunningGateway {
        store,
        stop,
        task,
        state,
        fresh: saved.is_none(),
    }
}

async fn runner(
    pool: &PgPool,
    peer: &mut Peer,
    voice: Option<Arc<dyn VoiceEventSink>>,
) -> (
    GatewaySessionStore,
    watch::Sender<bool>,
    JoinHandle<Result<(), sqlx::Error>>,
    Value,
) {
    let RunningGateway {
        store,
        stop,
        task,
        fresh,
        ..
    } = start_runner(pool, peer, voice).await;
    let auth = peer.authentication().await;
    if fresh {
        assert_eq!(auth["op"], 2);
        peer.send(ready(&peer.url, "retention-session")).await;
        wait_sequence(&store, 1).await;
    }
    (store, stop, task, auth)
}

async fn stop_runner(stop: watch::Sender<bool>, task: JoinHandle<Result<(), sqlx::Error>>) {
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("gateway shutdown joins writer")
        .unwrap()
        .unwrap();
}

async fn queued(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM retention_guild_purge_queue WHERE guild_id = $1")
        .bind(RETENTION_GUILD)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn seed_long_term(pool: &PgPool) {
    sqlx::query("INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at) VALUES ($1, $2, 150, 150, now() - interval '90 days')")
        .bind(RETENTION_GUILD).bind(RETENTION_MEMBER).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO member_ranks (guild_id, member_id, updated_at) VALUES ($1, $2, now() - interval '90 days')")
        .bind(RETENTION_GUILD).bind(RETENTION_MEMBER).execute(pool).await.unwrap();
}

async fn long_term(pool: &PgPool) -> (Value, Value) {
    let levels = sqlx::query_scalar("SELECT to_jsonb(r) FROM member_levels r WHERE guild_id = $1")
        .bind(RETENTION_GUILD)
        .fetch_one(pool)
        .await
        .unwrap();
    let ranks = sqlx::query_scalar("SELECT to_jsonb(r) FROM member_ranks r WHERE guild_id = $1")
        .bind(RETENTION_GUILD)
        .fetch_one(pool)
        .await
        .unwrap();
    (levels, ranks)
}

#[tokio::test]
async fn real_delete_flag_matrix_preserves_voice_cleanup_and_available_rejoin() {
    for unavailable in [None, Some(false), Some(true)] {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        seed_long_term(pool).await;
        let before = long_term(pool).await;
        let rooms = PgRoomStore::new(pool.clone());
        rooms
            .add_creator(&CreatorChannel::new(RETENTION_GUILD_ID, 200))
            .await
            .unwrap();
        rooms
            .add_room(&VoiceRoom::from_spec(
                NewRoomSpec {
                    guild_id: RETENTION_GUILD_ID,
                    creator_channel_id: 200,
                    owner_id: 300,
                    seed: 7,
                    created_at: "2026-10-01T00:00:00Z".into(),
                },
                700,
            ))
            .await
            .unwrap();
        let writes = DeleteOnly::default();
        let (factory_rooms, factory_writes) = (rooms.clone(), writes.clone());
        let voice = Arc::new(VoiceRuntime::new(
            move || (factory_rooms.clone(), factory_writes.clone()),
            Duration::from_secs(86400),
            true,
        ));
        let mut peer = Peer::new().await;
        let (store, stop, task, _) = runner(pool, &mut peer, Some(voice.clone())).await;
        peer.send(create(2, false)).await;
        wait_sequence(&store, 2).await;
        assert!(
            voice.worker_status(RETENTION_GUILD_ID).await.is_some(),
            "real create must establish the actor"
        );
        peer.send(delete(3, unavailable)).await;
        wait_sequence(&store, 3).await;
        assert!(
            voice.worker_status(RETENTION_GUILD_ID).await.is_none(),
            "every deletion, including outage=true, invalidates the actor"
        );
        assert_eq!(
            queued(pool).await,
            i64::from(unavailable != Some(true)),
            "preserve Option<bool>: {unavailable:?}"
        );
        assert!(
            rooms
                .room_for(RETENTION_GUILD_ID, 700)
                .await
                .unwrap()
                .is_some(),
            "gateway cleanup is not durable room deletion"
        );
        assert_eq!(writes.0.load(Ordering::Relaxed), 0);
        peer.send(create(4, true)).await;
        wait_sequence(&store, 4).await;
        assert!(voice.worker_status(RETENTION_GUILD_ID).await.is_none());
        assert_eq!(
            queued(pool).await,
            i64::from(unavailable != Some(true)),
            "unavailable create cannot cancel a queued purge"
        );
        peer.send(create(5, false)).await;
        wait_sequence(&store, 5).await;
        assert!(voice.worker_status(RETENTION_GUILD_ID).await.is_some());
        assert_eq!(
            queued(pool).await,
            0,
            "available rejoin cancels before acknowledgement"
        );
        run_retention(pool, RetentionMode::Execute).await.unwrap();
        assert_eq!(
            long_term(pool).await,
            before,
            "rejoined long-term rows survive an actual retention run"
        );
        assert!(rooms
            .room_for(RETENTION_GUILD_ID, 700)
            .await
            .unwrap()
            .is_some());
        stop_runner(stop, task).await;
        peer.close().await;
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn queued_delete_then_create_is_ordered_before_durable_checkpoint() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed_long_term(pool).await;
    let before = long_term(pool).await;
    let mut peer = Peer::new().await;
    let (store, stop, task, _) = runner(pool, &mut peer, None).await;
    let independent = db.independent_pool().await.unwrap();
    let mut held = independent.begin().await.unwrap();
    sqlx::query("LOCK TABLE retention_guild_purge_queue IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    peer.send(delete(2, None)).await;
    peer.send(create(3, false)).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_locks WHERE relation = 'retention_guild_purge_queue'::regclass AND NOT granted)").fetch_one(pool).await.unwrap();
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("gateway must attempt the queue write before acknowledging delete/create");
    assert_eq!(store.load().await.unwrap().unwrap().sequence, 1);
    held.rollback().await.unwrap();
    wait_sequence(&store, 3).await;
    assert_eq!(queued(pool).await, 0);
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(long_term(pool).await, before);
    stop_runner(stop, task).await;
    peer.close().await;
    independent.close().await;
    db.close().await.unwrap();
}

/// A pool whose connections run as a fresh role missing exactly the
/// privileges `revoked` (a test-local literal) on the purge queue, plus the
/// role name so the caller can drop it with [`drop_limited_role`].
async fn limited_pool(pool: &PgPool, revoked: &str) -> (PgPool, String) {
    assert!(matches!(revoked, "UPDATE, DELETE" | "INSERT"));
    static NEXT_ROLE: AtomicU64 = AtomicU64::new(0);
    let role = format!(
        "retention_rejoin_{}_{}",
        std::process::id(),
        NEXT_ROLE.fetch_add(1, Ordering::Relaxed)
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {role} NOLOGIN;
         GRANT USAGE ON SCHEMA public TO {role};
         GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA public TO {role};
         GRANT ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public TO {role};
         GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA public TO {role};
         REVOKE {revoked} ON TABLE retention_guild_purge_queue FROM {role}"
    )))
    .execute(pool)
    .await
    .unwrap();
    let runtime_role = role.clone();
    let limited = PgPoolOptions::new()
        .max_connections(3)
        .after_connect(move |connection, _| {
            let role = runtime_role.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    (limited, role)
}

async fn drop_limited_role(pool: &PgPool, role: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA public FROM {role};
         REVOKE ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public FROM {role};
         REVOKE ALL PRIVILEGES ON ALL FUNCTIONS IN SCHEMA public FROM {role};
         REVOKE USAGE ON SCHEMA public FROM {role};
         DROP ROLE {role}"
    )))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_rejoin_cancel_grant_holds_cursor_but_delete_insert_commits() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let (limited, role) = limited_pool(pool, "UPDATE, DELETE").await;
    let mut peer = Peer::new().await;
    let (store, stop, mut task, _) = runner(&limited, &mut peer, None).await;

    peer.send(delete(2, None)).await;
    wait_sequence(&store, 2).await;
    assert_eq!(queued(&limited).await, 1, "real deletion should queue");

    peer.send(create(3, false)).await;
    let result = tokio::time::timeout(Duration::from_secs(15), &mut task)
        .await
        .expect("missing rejoin-cancel grant must stop the gateway")
        .unwrap();
    assert!(result.is_err(), "42501 on rejoin must fail the dispatch");
    assert_eq!(
        store.load().await.unwrap().unwrap().sequence,
        2,
        "failed rejoin-cancel must leave the checkpoint before GUILD_CREATE"
    );

    peer.close().await;
    limited.close().await;
    drop_limited_role(pool, &role).await;
    db.close().await.unwrap();
    let _ = stop;
}

#[tokio::test]
async fn missing_queue_insert_grant_skips_real_delete_and_gateway_continues() {
    let _replay_serial = replay_needed_serial().lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let (limited, role) = limited_pool(pool, "INSERT").await;
    let mut peer = Peer::new().await;
    let (store, stop, task, _) = runner(&limited, &mut peer, None).await;

    peer.send(delete(2, None)).await;
    wait_sequence(&store, 2).await;
    assert!(
        !task.is_finished(),
        "42501 on a real GUILD_DELETE must skip, not stop the gateway"
    );
    assert_eq!(queued(&limited).await, 0, "denied insert queues nothing");

    stop_runner(stop, task).await;
    peer.close().await;
    limited.close().await;
    drop_limited_role(pool, &role).await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn missing_retention_tables_do_not_stop_the_gateway() {
    let _replay_serial = replay_needed_serial().lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query("DROP TABLE retention_guild_purge_queue")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DROP TABLE retention_deletion_requests")
        .execute(pool)
        .await
        .unwrap();
    let mut peer = Peer::new().await;
    let (store, stop, task, _) = runner(pool, &mut peer, None).await;
    peer.send(delete(2, None)).await;
    peer.send(create(3, false)).await;
    wait_sequence(&store, 3).await;
    assert!(
        !task.is_finished(),
        "schema-gapped retention writes must not stop the gateway"
    );
    stop_runner(stop, task).await;
    peer.close().await;
    db.close().await.unwrap();
}

/// Process-wide tracing capture for the schema-gap skip lines, shared with
/// every log-hygiene test in this binary (`crate::tracing_capture::global`).
/// A thread-local `set_default` capture drops events from the spawned gateway
/// worker on another thread once a sibling test caches callsite interest, so
/// this test reads only the text appended after its own start offset.
fn schema_gap_capture() -> &'static crate::tracing_capture::Capture {
    crate::tracing_capture::global()
}

#[tokio::test]
async fn schema_gapped_real_delete_survives_and_operator_replay_restores_purge() {
    let _replay_serial = replay_needed_serial().lock().await;
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query("DROP TABLE retention_guild_purge_queue")
        .execute(pool)
        .await
        .unwrap();
    let capture = schema_gap_capture();
    let start = capture.text().len();
    let mut peer = Peer::new().await;
    let (store, stop, task, _) = runner(pool, &mut peer, None).await;
    peer.send(delete(2, None)).await;
    wait_sequence(&store, 2).await;
    peer.send(create(3, false)).await;
    wait_sequence(&store, 3).await;
    assert!(
        !task.is_finished(),
        "schema-gapped real delete must not stop the gateway"
    );
    let logs = capture.text().split_off(start);
    assert!(
        logs.lines().any(|line| line.contains("ERROR")
            && line.contains("retention purge skipped; schema gap, operator replay required")
            && line.contains(RETENTION_GUILD)
            && line.contains("42P01")),
        "real removal skip must log at error with guild + SQLSTATE, got:\n{logs}"
    );
    assert!(
        logs.lines().any(|line| line.contains("WARN")
            && line.contains("retention lifecycle skipped; schema gap, nothing to cancel")),
        "rejoin-cancel skip must warn instead of erroring, got:\n{logs}"
    );
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS retention_guild_purge_queue (guild_id TEXT PRIMARY KEY, enqueued_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp())",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        queued(pool).await,
        0,
        "the skipped delete queues nothing by itself"
    );
    handle_guild_delete(pool, RETENTION_GUILD, None)
        .await
        .unwrap();
    assert_eq!(
        queued(pool).await,
        1,
        "operator replay must restore the skipped purge"
    );
    peer.send(create(4, false)).await;
    wait_sequence(&store, 4).await;
    assert_eq!(
        queued(pool).await,
        0,
        "a rejoin after the replay must cancel the queued purge"
    );
    stop_runner(stop, task).await;
    peer.close().await;
    db.close().await.unwrap();
}

async fn failed_write_replays(cancel: bool, fail_checkpoint: bool) {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    seed_long_term(pool).await;
    if cancel {
        handle_guild_delete(pool, RETENTION_GUILD, None)
            .await
            .unwrap();
    }
    let mut peer = Peer::new().await;
    let (store, stop, mut task, _) = runner(pool, &mut peer, None).await;
    let trigger = if fail_checkpoint {
        "CREATE TRIGGER retention_dispatch_refuse BEFORE INSERT OR UPDATE ON gateway_sessions FOR EACH ROW EXECUTE FUNCTION retention_dispatch_refuse()"
    } else if cancel {
        "CREATE TRIGGER retention_dispatch_refuse BEFORE UPDATE OR DELETE ON retention_guild_purge_queue FOR EACH ROW EXECUTE FUNCTION retention_dispatch_refuse()"
    } else {
        "CREATE TRIGGER retention_dispatch_refuse BEFORE INSERT ON retention_guild_purge_queue FOR EACH ROW EXECUTE FUNCTION retention_dispatch_refuse()"
    };
    sqlx::query("CREATE FUNCTION retention_dispatch_refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic retention dispatch refusal'; END $$").execute(pool).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(trigger))
        .execute(pool)
        .await
        .unwrap();
    let packet = if cancel {
        create(2, false)
    } else {
        delete(2, None)
    };
    peer.send(packet.clone()).await;
    peer.send(json!({"op":0,"s":3,"t":"RESUMED","d":{}})).await;
    let stopped = tokio::time::timeout(Duration::from_secs(15), &mut task).await;
    if stopped.is_err() {
        stop.send_replace(true);
        let _ = tokio::time::timeout(Duration::from_secs(15), &mut task).await;
    }
    let result = stopped
        .expect("failed queue/cancel/checkpoint write must stop gateway; never acknowledge it")
        .unwrap();
    assert!(result.is_err());
    assert_eq!(
        store.load().await.unwrap().unwrap().sequence,
        1,
        "failed write and following packet cannot advance durable sequence"
    );
    if !fail_checkpoint {
        assert_eq!(queued(pool).await, i64::from(cancel));
    }
    peer.close().await;
    let table = if fail_checkpoint {
        "gateway_sessions"
    } else {
        "retention_guild_purge_queue"
    };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER retention_dispatch_refuse ON {table}"
    )))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("DROP FUNCTION retention_dispatch_refuse()")
        .execute(pool)
        .await
        .unwrap();
    let independent = db.independent_pool().await.unwrap();
    let mut replay = Peer::new().await;
    let (store, stop, task, auth) = runner(&independent, &mut replay, None).await;
    assert_eq!(auth["op"], 6);
    assert_eq!(
        auth["d"]["seq"], 1,
        "restart resumes only the committed sequence"
    );
    replay.send(packet.clone()).await;
    replay
        .send(json!({"op":0,"s":3,"t":"RESUMED","d":{}}))
        .await;
    wait_sequence(&store, 3).await;
    assert_eq!(queued(pool).await, i64::from(!cancel));
    replay.send(create(4, false)).await;
    wait_sequence(&store, 4).await;
    assert_eq!(queued(pool).await, 0);
    replay.send(packet).await;
    replay
        .send(json!({"op":0,"s":5,"t":"RESUMED","d":{}}))
        .await;
    wait_sequence(&store, 5).await;
    assert_eq!(
        queued(pool).await,
        0,
        "already committed deletion cannot requeue a rejoined guild"
    );
    let before = long_term(pool).await;
    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(long_term(pool).await, before);
    stop_runner(stop, task).await;
    replay.close().await;
    independent.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn failed_queue_write_is_not_acknowledged_and_replays_after_restart() {
    failed_write_replays(false, false).await;
}

#[tokio::test]
async fn failed_cancel_write_is_not_acknowledged_and_replays_after_restart() {
    failed_write_replays(true, false).await;
}

#[tokio::test]
async fn failed_checkpoint_after_delete_or_create_replays_without_losing_retention_work() {
    for cancel in [false, true] {
        failed_write_replays(cancel, true).await;
    }
}

/// Process-wide serialiser for the global `retention_replay_needed`
/// counter: holders run their purge-skip / delta-measurement alone, so a
/// parallel sibling cannot pollute an exact-delta assertion.
fn replay_needed_serial() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Returns before a purge commits, on both roles a server can have: the one this
/// bot is configured for, and a second one that the same bot is also in.
///
/// Every scenario runs the real gateway loop and the real retention action.
/// Beside the returning server it queues [`GONE`], which never comes back, and
/// seeds work that no server purge may hold up.
mod returns {
    use super::*;
    use crate::discord_test_common::{MockRest, ScriptedResponse};
    use crate::gateway_commands::{GatewayCommandConfig, GatewayCommands};
    use crate::onboarding::OnboardingRuntime;
    use crate::retention_runtime_tests::database::RUNTIME_LOCK;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::runtime::Handle;
    use two_bot_core::send_admission::PgSendAdmission;
    use two_bot_discord::ActionExecutor;

    const SECOND_GUILD: &str = "555555555555555555";
    const GONE: &str = "666666666666666666";
    const BYSTANDER: &str = "777777777777777777";
    const FORMER: &str = "888888888888888888";
    const CANCEL: &str = "UPDATE retention_guild_purge_queue";
    const DEQUEUE: &str = "WITH dequeued AS";

    // The lock is for the runtime tests, which count the job's log lines in one
    // capture that every test writes to.
    macro_rules! both_roles {
        (@role $guild:ident; $($scenario:ident)* [current_thread] $($timed:ident)*) => {
            $(#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $scenario() {
                let _serial = super::RUNTIME_LOCK.lock().await;
                super::$scenario(super::$guild).await;
            })*
            $(#[tokio::test]
            async fn $timed() {
                let _serial = super::RUNTIME_LOCK.lock().await;
                super::$timed(super::$guild).await;
            })*
        };
        ($($tests:tt)*) => {
            mod configured_server { both_roles!(@role RETENTION_GUILD; $($tests)*); }
            mod second_server { both_roles!(@role SECOND_GUILD; $($tests)*); }
        };
    }
    both_roles! {
        a_removed_server_is_purged_and_an_outage_removes_nothing
        a_return_before_the_run_is_kept
        a_return_while_the_bot_was_down_is_kept
        a_return_that_the_bot_heard_of_too_late_counts_from_when_it_joined
        a_return_whose_cancellation_failed_is_kept_until_its_replay
        a_return_during_the_run_is_kept
        a_return_after_the_last_statement_is_kept
        a_return_during_the_last_check_is_kept
        a_return_counts_even_if_the_bot_is_out_again_before_it_is_written
        a_connection_lost_during_the_last_check_keeps_every_server
        a_server_the_bot_cannot_vouch_for_stays_queued
        a_return_that_never_arrived_is_kept_until_a_restart
        an_uncertain_removal_is_reported_even_if_a_restart_and_a_return_clear_it
        a_removal_that_never_arrived_is_purged_once_queued_with_its_time
        a_removal_delivered_again_after_the_return_is_held
        a_second_removal_is_purged_and_an_outage_before_it_removes_nothing
        a_removal_without_an_answer_is_purged_once_discord_confirms_it
        an_answer_right_after_the_return_is_not_trusted
        an_answer_about_one_removal_says_nothing_about_a_later_one
        a_full_list_ends_the_doubt_about_a_removal
        a_full_list_after_the_deadline_is_no_breach_if_the_bot_never_left
        a_run_before_the_full_list_is_no_breach_while_the_bot_is_in
        a_restart_after_the_deadline_hides_no_breach
        a_removal_that_never_arrived_is_counted_on_the_second_look
        a_second_removal_that_never_arrived_is_counted_beside_the_note_of_the_first
        a_replayed_removal_is_queued_and_not_counted
        a_missed_removal_that_only_raw_captures_show_is_counted_until_it_is_queued
        raw_captures_that_are_not_read_make_the_count_a_lower_bound
        an_unqueued_removal_that_discord_denies_is_not_counted
        an_unqueued_removal_is_not_counted_until_discord_confirms_it
        a_return_that_only_the_api_saw_starts_the_count_again
        a_return_that_only_the_api_saw_clears_no_other_suspicion

        [current_thread]
        an_old_answer_hides_no_breach
        a_full_list_after_an_overdue_alert_cancels_and_deletes_nothing
        a_slow_answer_does_not_stop_a_start
        slow_answers_hold_up_no_other_work
    }

    /// One bot process: a gateway, and the retention job that runs beside it.
    #[derive(Default)]
    struct Process(Arc<Membership>);

    impl Process {
        fn new() -> Self {
            Self::default()
        }

        /// It can ask Discord's API.
        fn asking(rest: &MockRest) -> Self {
            let process = Self::new();
            let token = "retention-membership-token".to_owned();
            let rest = ActionExecutor::with_proxy(token, Some(rest.origin()));
            process.0.ask(rest.unwrap());
            process
        }

        /// So much time passes that an answer of the API cannot be from before a return.
        fn settle(&self) {
            self.0.settle();
        }

        async fn connect(&self, pool: &PgPool, peer: &Peer) -> RunningGateway {
            let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
            state.membership = Some(Arc::clone(&self.0));
            start_runner_with(pool, peer, None, state).await
        }

        async fn retention(&self, pool: &PgPool) {
            let job = crate::retention_jobs::job_with_cutover(
                pool.clone(),
                RetentionMode::Execute,
                V12Cutover::default(),
                Arc::clone(&self.0),
            );
            (job.action)().await.unwrap();
        }

        /// The job's retention, with `change` on the gateway connection while the
        /// last check before the commit is under way: right before the look that
        /// covers [`GONE`], the last server in the queue.
        async fn retention_while(&self, pool: &PgPool, change: impl AsyncFn() + Send + Sync) {
            let looks = AtomicUsize::new(0);
            let look = |guilds: &[String]| {
                let last = guilds.iter().any(|guild| guild == GONE);
                if last && looks.fetch_add(1, Ordering::SeqCst) == 1 {
                    tokio::task::block_in_place(|| Handle::current().block_on(change()));
                }
                self.0.confirmed_absent(guilds)
            };
            run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), look)
                .await
                .unwrap();
            assert!(looks.into_inner() > 1, "the run reached its last check");
        }

        async fn count_missed(&self, pool: &PgPool) -> Option<u64> {
            let job = crate::retention_unqueued::job(pool.clone(), Arc::clone(&self.0));
            (job.action)().await.unwrap();
            unqueued_servers()
        }

        fn confirms(&self, guild: &str) -> bool {
            self.0.confirmed_absent(&[guild.to_owned()]).contains(guild)
        }
    }

    fn unqueued_servers() -> Option<u64> {
        let metrics = two_bot_core::metrics::global().render(None);
        let value = |line: &str| {
            let value = line.strip_prefix("two_bot_retention_unqueued_servers ")?;
            Some(value.parse().unwrap())
        };
        metrics.lines().find_map(value)
    }

    fn at(packet: Value, guild: &str) -> Value {
        serde_json::from_str(&packet.to_string().replace(RETENTION_GUILD, guild)).unwrap()
    }

    /// READY names every server the bot is in, each still loading.
    fn ready_in(peer: &Peer, session: &str, guilds: &[&str]) -> Value {
        let mut packet = ready(&peer.url, session);
        packet["d"]["guilds"] = guilds
            .iter()
            .map(|id| json!({"id":id,"unavailable":true}))
            .collect();
        packet
    }

    /// Discord's API. `answers` gets whether the question is for the full list of the bot's
    /// servers. The other question is for one server.
    async fn discord(answers: impl Fn(bool) -> (u16, Value) + Send + Sync + 'static) -> MockRest {
        MockRest::with_responder(move |request| {
            let full_list = request.path.contains("/users/@me/guilds");
            let (status, body) = answers(full_list);
            ScriptedResponse::json(status, body)
        })
        .await
    }

    /// The bot is out of every server.
    fn out(full_list: bool) -> (u16, Value) {
        if full_list {
            (200, json!([]))
        } else {
            (404, json!({"code": 10004, "message": "Unknown Guild"}))
        }
    }

    async fn seed(pool: &PgPool, guild: &str) {
        for sql in [
            "INSERT INTO members (guild_id, member_id) VALUES ($1, $2)",
            "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
             VALUES ($1, $2, 150, 150, now())",
            "INSERT INTO member_ranks (guild_id, member_id, updated_at) VALUES ($1, $2, now())",
        ] {
            sqlx::query(sql)
                .bind(guild)
                .bind(RETENTION_MEMBER)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    async fn rows(pool: &PgPool, guild: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM members WHERE guild_id = $1)
                  + (SELECT count(*) FROM member_levels WHERE guild_id = $1)
                  + (SELECT count(*) FROM member_ranks WHERE guild_id = $1)",
        )
        .bind(guild)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Each queued server with the time of its removal.
    async fn queue(pool: &PgPool) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT guild_id, enqueued_at::text FROM retention_guild_purge_queue
             WHERE NOT starts_with(guild_id, 'returned:') ORDER BY guild_id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn queued_ids(pool: &PgPool) -> Vec<String> {
        queue(pool).await.into_iter().map(|(id, _)| id).collect()
    }

    /// Queue `guild` and [`GONE`] in that order, and seed the unrelated work.
    async fn two_removals(guild: &str) -> Option<TestDatabase> {
        let db = database().await?;
        let pool = db.pool();
        for removed in [guild, GONE] {
            seed(pool, removed).await;
            handle_guild_delete(pool, removed, None).await.unwrap();
        }
        unrelated_work(pool).await;
        Some(db)
    }

    /// A member deletion and an old record, both in [`BYSTANDER`].
    async fn unrelated_work(pool: &PgPool) {
        seed(pool, BYSTANDER).await;
        request_user_deletion(pool, BYSTANDER, RETENTION_MEMBER)
            .await
            .unwrap();
        sqlx::query("INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count) VALUES ($1, to_char(now() - interval '40 days', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), 12)")
            .bind(BYSTANDER)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The member deletion finished and the old record expired in the same run.
    async fn assert_unrelated_work_ran(pool: &PgPool) {
        let pending: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM retention_deletion_requests WHERE status = 'pending')
                  + (SELECT count(*) FROM presence_probe)",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!((pending, rows(pool, BYSTANDER).await), (0, 0));
    }

    /// Statements that start like this and wait on a lock.
    async fn parked(pool: &PgPool, statement: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND starts_with(query, $1)",
        )
        .bind(statement)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// The gateway waits behind the parked run: with a cancellation, or with the
    /// checkpoint that follows once the return is dealt with.
    async fn gateway_waits(pool: &PgPool) -> bool {
        parked(pool, "").await == 2
    }

    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(8), async {
            while !done().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    async fn sequence(gateway: &RunningGateway) -> u64 {
        gateway.store.load().await.unwrap().unwrap().sequence
    }

    async fn stop(gateway: RunningGateway, peer: Peer, db: TestDatabase) {
        stop_runner(gateway.stop, gateway.task).await;
        peer.close().await;
        db.close().await.unwrap();
    }

    /// Control. Nothing here may stop a purge of a server the bot really left.
    async fn a_removed_server_is_purged_and_an_outage_removes_nothing(guild: &str) {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        seed(pool, guild).await;
        let rest = discord(out).await;
        let (process, mut peer) = (Process::asking(&rest), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        assert_eq!(peer.authentication().await["op"], 2);
        peer.send(ready_in(&peer, "session", &[guild])).await;
        peer.send(at(create(2, false), guild)).await;
        peer.send(at(delete(3, Some(true)), guild)).await;
        wait_sequence(&gateway.store, 3).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));

        peer.send(at(delete(4, None), guild)).await;
        wait_sequence(&gateway.store, 4).await;
        assert_eq!(queued_ids(pool).await, [guild]);
        process.settle();
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (0, 0));
        stop(gateway, peer, db).await;
    }

    /// The bot is removed and comes back, has an outage, and then gets one more removal:
    /// a second one, or the first one delivered again. The connection shows the same.
    async fn removed_again(guild: &str, rest: &MockRest) -> Option<RemovedAgain> {
        removed_again_on(guild, rest, Peer::new().await).await
    }

    async fn removed_again_on(
        guild: &str,
        rest: &MockRest,
        mut peer: Peer,
    ) -> Option<RemovedAgain> {
        let db = database().await?;
        let pool = db.pool();
        seed(pool, guild).await;
        let process = Process::asking(rest);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[guild])).await;
        for packet in [create(2, false), delete(3, None), create(4, false)] {
            peer.send(at(packet, guild)).await;
        }
        wait_sequence(&gateway.store, 4).await;
        assert_eq!(queue(pool).await.len(), 0, "the return ended the removal");
        peer.send(at(delete(5, Some(true)), guild)).await;
        wait_sequence(&gateway.store, 5).await;
        process.settle();
        process.retention(pool).await;
        let after_outage = (rows(pool, guild).await, queue(pool).await.len());
        assert_eq!(after_outage, (3, 0), "an outage is no removal");
        peer.send(at(create(6, false), guild)).await;
        peer.send(at(delete(7, None), guild)).await;
        wait_sequence(&gateway.store, 7).await;
        let removal = queue(pool).await;
        assert_eq!(removal.len(), 1, "it is queued");
        Some(RemovedAgain {
            db,
            process,
            peer,
            gateway,
            removal,
        })
    }

    struct RemovedAgain {
        db: TestDatabase,
        process: Process,
        peer: Peer,
        gateway: RunningGateway,
        /// The last removal as it was queued.
        removal: Vec<(String, String)>,
    }

    /// The counts of held and late purges in each alert.
    async fn alerts(pool: &PgPool) -> Vec<(i64, i64)> {
        sqlx::query_as(
            "SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts
             ORDER BY created_at",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn three_days_pass(pool: &PgPool) {
        hours_pass(pool, 73).await;
    }

    async fn hours_pass(pool: &PgPool, hours: i32) {
        sqlx::query(
            "UPDATE retention_guild_purge_queue
             SET enqueued_at = enqueued_at - make_interval(hours => $1)",
        )
        .bind(hours)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Discord delivers the removal again after the bot came back. The bot is in the server,
    /// or no answer says clearly that it is out. Only the second may be a missed deadline.
    async fn a_removal_delivered_again_after_the_return_is_held(guild: &str) {
        let here = json!({"id": guild});
        let shown = json!({"id": guild, "name": "Synthetic"});
        let hidden = json!({"code": 10004});
        let nowhere = json!([]);
        for (case, list, one, inside) in [
            ("inside", (200, json!([here])), (200, shown.clone()), true),
            ("down", (503, json!({})), (503, json!({})), false),
            (
                "refused",
                (403, json!({"code": 50001})),
                (404, hidden.clone()),
                false,
            ),
            (
                "in an outage",
                (200, json!([{"id": guild, "unavailable": true}])),
                (404, hidden),
                false,
            ),
            (
                "not listed, but shown",
                (200, nowhere.clone()),
                (200, shown),
                false,
            ),
            ("no reason", (200, nowhere.clone()), (403, json!({})), false),
            (
                "one failed",
                (200, nowhere),
                (500, json!({"code": 10004})),
                false,
            ),
        ] {
            let answers = move |full_list| if full_list { list.clone() } else { one.clone() };
            let rest = discord(answers).await;
            let Some(again) = removed_again(guild, &rest).await else {
                return;
            };
            let pool = again.db.pool();
            again.process.settle();
            again.process.retention(pool).await;
            assert_eq!(rows(pool, guild).await, 3, "{case}: the data stays");
            assert_eq!(queue(pool).await, again.removal, "{case}: with its time");
            assert_eq!(
                again.process.0.can_tell_now(),
                !inside,
                "{case}: asked again"
            );
            assert_eq!(alerts(pool).await, [(1, 0)], "{case}");

            three_days_pass(pool).await;
            again.process.retention(pool).await;
            assert_eq!(rows(pool, guild).await, 3, "{case}: still");
            assert_eq!(queued_ids(pool).await, [guild], "{case}: still");
            let late = if inside { vec![] } else { vec![(1, 1)] };
            assert_eq!(alerts(pool).await[1..], late, "{case}: late");
            let metrics = two_bot_core::metrics::global().render(None);
            let overdue = u8::from(!inside);
            let overdue = format!("\ntwo_bot_retention_guild_purges_overdue {overdue}\n");
            assert!(metrics.contains(&overdue), "{case}: late");
            stop(again.gateway, again.peer, again.db).await;
            rest.shutdown().await;
        }
    }

    /// Control: the same dispatches, but the bot really is out.
    async fn a_second_removal_is_purged_and_an_outage_before_it_removes_nothing(guild: &str) {
        let rest = discord(out).await;
        let Some(again) = removed_again(guild, &rest).await else {
            return;
        };
        let pool = again.db.pool();
        again.process.settle();
        again.process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (0, 0));
        assert_eq!(alerts(pool).await, []);
        stop(again.gateway, again.peer, again.db).await;
        rest.shutdown().await;
    }

    async fn a_removal_without_an_answer_is_purged_once_discord_confirms_it(guild: &str) {
        let up = Arc::new(AtomicBool::new(false));
        let answers = Arc::clone(&up);
        let rest = discord(move |full_list| match answers.load(Ordering::SeqCst) {
            true => out(full_list),
            false => (502, json!({})),
        })
        .await;
        let Some(again) = removed_again(guild, &rest).await else {
            return;
        };
        let pool = again.db.pool();
        again.process.settle();
        three_days_pass(pool).await;
        let removal = queue(pool).await;
        again.process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "nobody can tell");
        assert_eq!(queue(pool).await, removal, "it keeps its time");
        assert_eq!(alerts(pool).await, [(1, 1)], "it is late");

        up.store(true, Ordering::SeqCst);
        again.process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (0, 0));
        assert_eq!(alerts(pool).await, [(1, 1)], "that is no news");
        stop(again.gateway, again.peer, again.db).await;
        rest.shutdown().await;
    }

    /// Discord's API may be behind and not know of the return yet.
    async fn an_answer_right_after_the_return_is_not_trusted(guild: &str) {
        let behind = Arc::new(AtomicBool::new(true));
        let answers = Arc::clone(&behind);
        let here = json!([{"id": guild}]);
        let rest = discord(
            move |full_list| match (answers.load(Ordering::SeqCst), full_list) {
                (true, _) => out(full_list),
                (false, true) => (200, here.clone()),
                (false, false) => (200, json!({"id": "1", "name": "not asked"})),
            },
        )
        .await;
        let Some(again) = removed_again(guild, &rest).await else {
            return;
        };
        let pool = again.db.pool();
        again.process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "it was there a moment ago");
        assert_eq!(queue(pool).await, again.removal);
        behind.store(false, Ordering::SeqCst);
        again.process.settle();
        again.process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "it is there");
        assert_eq!(queue(pool).await, again.removal);
        stop(again.gateway, again.peer, again.db).await;
        rest.shutdown().await;
    }

    /// While the API answers that the bot is out, the bot comes back and is removed again.
    async fn an_answer_about_one_removal_says_nothing_about_a_later_one(guild: &str) {
        let peer = Peer::new().await;
        let packets = peer.packets.clone();
        let later = [at(create(8, false), guild), at(delete(9, None), guild)];
        let asked = AtomicBool::new(false);
        let rest = MockRest::with_responder(move |request| {
            let full_list = request.path.contains("/users/@me/guilds");
            let (status, body) = out(full_list);
            let answer = ScriptedResponse::json(status, body);
            if full_list || asked.swap(true, Ordering::SeqCst) {
                return answer;
            }
            for packet in &later {
                packets.try_send(packet.clone()).unwrap();
            }
            answer.delayed(Duration::from_secs(1))
        })
        .await;
        let Some(again) = removed_again_on(guild, &rest, peer).await else {
            return;
        };
        let pool = again.db.pool();
        again.process.settle();
        again.process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "the answer was about the other");
        wait_sequence(&again.gateway.store, 9).await;
        let waiting = queue(pool).await;
        assert_eq!(waiting.len(), 1, "the later removal waits");
        assert_ne!(waiting, again.removal, "with a time of its own");

        again.process.settle();
        again.process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (0, 0));
        stop(again.gateway, again.peer, again.db).await;
        rest.shutdown().await;
    }

    /// After a restart Discord lists every server the bot is in. That cancels the purge or
    /// lets it go, and nobody has to ask.
    async fn a_full_list_ends_the_doubt_about_a_removal(guild: &str) {
        for back in [true, false] {
            let rest = discord(|_| (503, json!({}))).await;
            let Some(again) = removed_again(guild, &rest).await else {
                return;
            };
            let pool = again.db.pool();
            again.process.settle();
            again.process.retention(pool).await;
            assert_eq!(rows(pool, guild).await, 3, "nobody can tell");
            assert_eq!(queue(pool).await, again.removal, "it keeps its time");
            stop_runner(again.gateway.stop, again.gateway.task).await;
            again.peer.close().await;

            let listed: &[&str] = if back { &[guild] } else { &[] };
            let (process, gateway, peer) = restart(pool, listed).await;
            if back {
                peer.send(at(create(2, false), guild)).await;
                wait_sequence(&gateway.store, 2).await;
                assert_eq!(queue(pool).await.len(), 0, "cancelled");
            }
            process.retention(pool).await;
            let left = if back { 3 } else { 0 };
            assert_eq!(rows(pool, guild).await, left);
            assert_eq!(queue(pool).await.len(), 0);
            assert_eq!(alerts(pool).await, [(1, 0)], "nothing was late");
            stop(gateway, peer, again.db).await;
            rest.shutdown().await;
        }
    }

    /// Discord delivers a removal again after the return, and the process ends without a full
    /// list. The 72 hours are over when the next one starts.
    async fn held_past_the_deadline(guild: &str, rest: &MockRest) -> Option<TestDatabase> {
        let again = removed_again(guild, rest).await?;
        let pool = again.db.pool();
        again.process.settle();
        again.process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3);
        assert_eq!(queue(pool).await, again.removal, "it keeps its time");
        assert_eq!(alerts(pool).await, [(1, 0)]);
        stop_runner(again.gateway.stop, again.gateway.task).await;
        again.peer.close().await;
        three_days_pass(pool).await;
        Some(again.db)
    }

    /// The bot is in the server.
    async fn discord_lists(guild: &str) -> MockRest {
        let list = json!([{"id": guild}]);
        discord(move |full_list| match full_list {
            true => (200, list.clone()),
            false => (500, json!({})),
        })
        .await
    }

    /// The server loads after READY. The bot joined it before the removal was queued.
    async fn joined_long_ago(pool: &PgPool, guild: &str) -> Value {
        let joined: String = sqlx::query_scalar(
            "SELECT to_char((now() - interval '80 hours') AT TIME ZONE 'UTC',
                            'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"')",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let mut loaded = at(create(2, false), guild);
        loaded["d"]["joined_at"] = json!(joined);
        loaded
    }

    /// The first run comes after the server has loaded. Discord says that the bot joined it
    /// before the removal was queued, so the bot was in it for all of the 72 hours.
    async fn a_full_list_after_the_deadline_is_no_breach_if_the_bot_never_left(guild: &str) {
        let rest = discord_lists(guild).await;
        let Some(db) = held_past_the_deadline(guild, &rest).await else {
            return;
        };
        let pool = db.pool();
        let process = Process::asking(&rest);
        let (gateway, peer) = reconnect(&process, pool, &[guild]).await;
        peer.send(joined_long_ago(pool, guild).await).await;
        wait_sequence(&gateway.store, 2).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));
        assert_eq!(alerts(pool).await, [(1, 0)], "nothing was late");
        stop(gateway, peer, db).await;
        rest.shutdown().await;
    }

    /// The first run starts within five seconds, often before the full list.
    async fn a_run_before_the_full_list_is_no_breach_while_the_bot_is_in(guild: &str) {
        let rest = discord_lists(guild).await;
        let Some(db) = held_past_the_deadline(guild, &rest).await else {
            return;
        };
        let pool = db.pool();
        let removal = queue(pool).await;
        let process = Process::asking(&rest);
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await), (3, removal));
        assert_eq!(alerts(pool).await, [(1, 0)], "nothing is late");
        assert!(!process.confirms(guild), "and nothing may be deleted");
        db.close().await.unwrap();
        rest.shutdown().await;
    }

    /// Control: the bot really is out, or nobody can tell. That is a missed deadline, also
    /// before the full list, which then lets the purge go.
    async fn a_restart_after_the_deadline_hides_no_breach(guild: &str) {
        for list in [(200, json!([])), (503, json!({}))] {
            let rest = discord(move |full_list| match full_list {
                true => list.clone(),
                false => (500, json!({})),
            })
            .await;
            let Some(db) = held_past_the_deadline(guild, &rest).await else {
                return;
            };
            let pool = db.pool();
            let process = Process::asking(&rest);
            process.retention(pool).await;
            assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 1));
            assert_eq!(alerts(pool).await, [(1, 0), (1, 1)], "it is late");
            let (gateway, peer) = reconnect(&process, pool, &[]).await;
            process.retention(pool).await;
            assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (0, 0));
            assert_eq!(alerts(pool).await, [(1, 0), (1, 1)], "once");
            stop(gateway, peer, db).await;
            rest.shutdown().await;
        }
    }

    async fn pass_client_deadline(asked: tokio::time::Instant) {
        let timeout = Duration::from_millis(two_bot_discord::MODERATION_TIMEOUT_MS + 1);
        // Resume before the pool waits for PostgreSQL, or Tokio can skip to its timeout.
        tokio::time::pause();
        tokio::time::advance(timeout.saturating_sub(asked.elapsed())).await;
        tokio::time::resume();
    }

    fn silent_answer(answer: ScriptedResponse) -> ScriptedResponse {
        // On this thread MockRest records the request before the spawned task can run.
        tokio::spawn(pass_client_deadline(tokio::time::Instant::now()));
        answer.delayed(Duration::from_secs(60))
    }

    /// Discord lists the server after a removal that came again. From then on the list lacks it
    /// and nothing comes back about it alone. After 72 hours that is a missed deadline, and
    /// never a reason to delete. A new list or a clear answer settles it.
    async fn an_old_answer_hides_no_breach(guild: &str) {
        const LISTED: usize = 0;
        const SILENT: usize = 1;
        const OUT: usize = 2;
        let now = Arc::new(AtomicUsize::new(LISTED));
        let (answers, list) = (Arc::clone(&now), json!([{"id": guild}]));
        let rest = MockRest::with_responder(move |request| {
            let full_list = request.path.contains("/users/@me/guilds");
            let (status, body) = out(full_list);
            let answer = ScriptedResponse::json(status, body);
            match answers.load(Ordering::SeqCst) {
                LISTED if full_list => ScriptedResponse::json(200, list.clone()),
                SILENT if !full_list => silent_answer(answer),
                _ => answer,
            }
        })
        .await;
        let Some(again) = removed_again(guild, &rest).await else {
            return;
        };
        let pool = again.db.pool();
        let run = async |says: usize, late: u8, seen: &[(i64, i64)], why: &str| {
            now.store(says, Ordering::SeqCst);
            again.process.settle();
            let removal = queue(pool).await;
            again.process.retention(pool).await;
            assert_eq!(rows(pool, guild).await, 3, "{why}: the data stays");
            assert_eq!(queue(pool).await, removal, "{why}: with its time");
            assert_eq!(alerts(pool).await, seen, "{why}");
            let metrics = two_bot_core::metrics::global().render(None);
            let overdue = format!("\ntwo_bot_retention_guild_purges_overdue {late}\n");
            assert!(metrics.contains(&overdue), "{why}: {late} late");
        };
        run(LISTED, 0, &[(1, 0)], "listed").await;
        hours_pass(pool, 36).await;
        run(SILENT, 0, &[(1, 0)], "36 hours").await;
        hours_pass(pool, 37).await;
        run(SILENT, 1, &[(1, 0), (1, 1)], "73 hours").await;
        run(SILENT, 1, &[(1, 0), (1, 1)], "still").await;
        run(LISTED, 0, &[(1, 0), (1, 1)], "listed again").await;

        now.store(OUT, Ordering::SeqCst);
        again.process.settle();
        again.process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (0, 0));
        assert_eq!(alerts(pool).await, [(1, 0), (1, 1)], "no second alert");
        stop(again.gateway, again.peer, again.db).await;
        rest.shutdown().await;
    }

    /// The bot never left, but Discord's API gives no answer until the 72 hours are over, also
    /// not after restarts. One alert says that a purge is late and that nobody has confirmed
    /// the removal. The next full list cancels the purge.
    async fn a_full_list_after_an_overdue_alert_cancels_and_deletes_nothing(guild: &str) {
        let rest =
            MockRest::with_responder(|_| silent_answer(ScriptedResponse::json(200, json!([]))))
                .await;
        let Some(db) = held_past_the_deadline(guild, &rest).await else {
            return;
        };
        let pool = db.pool();
        let removal = queue(pool).await;
        for restart in 1..=2 {
            let process = Process::asking(&rest);
            process.retention(pool).await;
            assert!(!process.confirms(guild), "{restart}: silence is no proof");
            let kept = (rows(pool, guild).await, queue(pool).await);
            assert_eq!(kept, (3, removal.clone()), "{restart}: with its time");
            assert_eq!(alerts(pool).await, [(1, 0), (1, 1)], "{restart}: once");
        }

        let process = Process::asking(&rest);
        let (gateway, peer) = reconnect(&process, pool, &[guild]).await;
        peer.send(joined_long_ago(pool, guild).await).await;
        wait_sequence(&gateway.store, 2).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));
        assert_eq!(alerts(pool).await, [(1, 0), (1, 1)], "no second alert");
        let metrics = two_bot_core::metrics::global().render(None);
        for gauge in ["unconfirmed", "overdue"] {
            let none = format!("\ntwo_bot_retention_guild_purges_{gauge} 0\n");
            assert!(metrics.contains(&none), "{gauge}: over");
        }
        stop(gateway, peer, db).await;
        rest.shutdown().await;
    }

    /// After a restart the first run asks for the list while the bot still starts, and both
    /// share the send lane. Discord takes seconds to answer or never does. The bot starts: it
    /// learns its application, its configured server and who it is, and asks for each once.
    async fn a_slow_answer_does_not_stop_a_start(guild: &str) {
        const TOKEN: &str = "retention-start-token";
        const READS: [&str; 3] = [
            "/api/v10/applications/@me",
            "/api/v10/guilds/111111111111111111",
            "/api/v10/users/@me",
        ];
        let mut stopped = Vec::new();
        for (delay, read, late) in [(4_500, 800, vec![]), (60_000, 200, vec![(1, 1)])] {
            let quick = discord_lists(guild).await;
            let Some(db) = held_past_the_deadline(guild, &quick).await else {
                return;
            };
            quick.shutdown().await;
            let pool = db.pool();
            let list = json!([{"id": guild}]);
            let rest = MockRest::with_responder(move |request| {
                let (body, delay) = match READS.iter().position(|path| *path == request.path) {
                    Some(0) => (json!({"id": "1"}), read),
                    Some(1) => (json!({"id": RETENTION_GUILD, "name": "Configured"}), read),
                    Some(_) => (json!({"id": "1", "bot": true}), read),
                    None => (list.clone(), delay),
                };
                ScriptedResponse::json(200, body).delayed(Duration::from_millis(delay))
            })
            .await;
            let client = || {
                let lane = PgSendAdmission::new(pool.clone(), TOKEN).unwrap();
                let rest = Some(rest.origin());
                ActionExecutor::with_admission(TOKEN.to_owned(), rest, Arc::new(lane)).unwrap()
            };
            let process = Process::new();
            process.0.ask(client());
            // A client takes a while to build, so this one is ready before the question.
            let start = client();
            let starts = async {
                until("the question", async || !rest.requests().is_empty()).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                let (vars, id) = (HashMap::new(), RETENTION_GUILD_ID);
                let commands = GatewayCommandConfig::from_map_for_activation(id, &vars, false);
                if delay == 60_000 {
                    let asked = rest.requests()[0].received_at;
                    tokio::spawn(async move {
                        let bootstrap_head_start = Duration::from_millis(100);
                        tokio::time::sleep(bootstrap_head_start).await;
                        pass_client_deadline(asked).await;
                    });
                }
                GatewayCommands::bootstrap(pool.clone(), start.clone(), commands.unwrap())
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                OnboardingRuntime::from_env(pool.clone(), start, id)
                    .await
                    .map_err(|error| format!("{error:?}"))
            };
            let ((), started) = tokio::join!(process.retention(pool), starts);
            if let Err(error) = started {
                stopped.push(format!("{delay} ms: {error}"));
            } else {
                let asked: Vec<_> = rest.requests().into_iter().map(|r| r.path).collect();
                assert_eq!(asked[1..], READS, "{delay} ms");
            }
            assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 1));
            assert_eq!(alerts(pool).await[1..], late, "{delay} ms");
            db.close().await.unwrap();
            rest.shutdown().await;
        }
        assert!(stopped.is_empty(), "the bot stops itself, {stopped:?}");
    }

    /// Discord takes its time over four removed servers and never answers about two of them.
    /// A member deletion with 40 seconds left and an old record finish in the same run, and
    /// the servers with an answer do not wait for the silent ones.
    async fn slow_answers_hold_up_no_other_work(guild: &str) {
        const SILENT: [&str; 2] = ["888888888888888881", "888888888888888882"];
        let rest = MockRest::with_responder(|request| {
            let (status, body) = out(request.path.contains("/users/@me/guilds"));
            let silent = SILENT.iter().any(|guild| request.path.contains(guild));
            let answer = ScriptedResponse::json(status, body);
            if silent {
                silent_answer(answer)
            } else {
                answer.delayed(Duration::from_millis(700))
            }
        })
        .await;
        let Some(db) = database().await else { return };
        let pool = db.pool();
        let (process, mut peer) = (Process::asking(&rest), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        let removed = [SILENT[0], guild, SILENT[1], GONE];
        peer.send(ready_in(&peer, "session", &removed)).await;
        for (seq, guild) in (2..).zip(removed) {
            seed(pool, guild).await;
            peer.send(at(delete(seq, None), guild)).await;
        }
        wait_sequence(&gateway.store, 5).await;
        unrelated_work(pool).await;
        sqlx::query(
            "UPDATE retention_deletion_requests
             SET requested_at = now() - interval '72 hours' + interval '40 seconds'",
        )
        .execute(pool)
        .await
        .unwrap();
        process.settle();
        let mut waiting = queue(pool).await;
        assert_eq!(waiting.len(), 4);

        let began = tokio::time::Instant::now();
        process.retention(pool).await;
        let took = began.elapsed();
        assert!(took > Duration::from_secs(5), "nobody was silent: {took:?}");
        assert!(took < Duration::from_secs(20), "it asked for {took:?}");
        assert_unrelated_work_ran(pool).await;
        let deletion: Vec<String> =
            sqlx::query_scalar("SELECT deadline_state FROM retention_deletion_requests")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(deletion, ["met"]);

        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (0, 0));
        waiting.retain(|(guild, _)| SILENT.contains(&guild.as_str()));
        assert_eq!(queue(pool).await, waiting, "they keep their time");
        for guild in SILENT {
            assert_eq!(rows(pool, guild).await, 3);
        }
        assert!(alerts(pool).await.iter().all(|(_, late)| *late == 0));
        stop(gateway, peer, db).await;
        rest.shutdown().await;
    }

    async fn a_return_before_the_run_is_kept(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        assert_eq!(queued_ids(pool).await, [GONE]);

        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_unrelated_work_ran(pool).await;
        stop(gateway, peer, db).await;
    }

    /// The job starts within seconds of a boot, before the gateway has said
    /// anything about who came back.
    async fn a_return_while_the_bot_was_down_is_kept(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let removals = queue(pool).await;
        process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3);
        assert_eq!(
            queue(pool).await,
            removals,
            "both keep their place and time"
        );
        assert_unrelated_work_ran(pool).await;

        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[guild])).await;
        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_eq!(queue(pool).await.len(), 0);
        stop(gateway, peer, db).await;
    }

    /// Both deadlines passed an hour ago, while the bot was down. [`GONE`] is purged late.
    async fn a_return_that_the_bot_heard_of_too_late_counts_from_when_it_joined(guild: &str) {
        for (joined, late) in [("2 hours", 1), ("30 minutes", 2)] {
            let Some(db) = two_removals(guild).await else {
                return;
            };
            let pool = db.pool();
            let joined: String = sqlx::query_scalar(
                "WITH removed AS (
                     UPDATE retention_guild_purge_queue
                     SET enqueued_at = enqueued_at - interval '73 hours')
                 SELECT to_char((now() - $1::interval) AT TIME ZONE 'UTC',
                                'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"')",
            )
            .bind(joined)
            .fetch_one(pool)
            .await
            .unwrap();
            let (process, mut peer) = (Process::new(), Peer::new().await);
            let gateway = process.connect(pool, &peer).await;
            peer.authentication().await;
            peer.send(ready_in(&peer, "session", &[guild])).await;
            let mut back = at(create(2, false), guild);
            back["d"]["joined_at"] = json!(joined);
            peer.send(back).await;
            wait_sequence(&gateway.store, 2).await;
            process.retention(pool).await;
            assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
            let alerts: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            assert_eq!(alerts, [(0, late)]);
            stop(gateway, peer, db).await;
        }
    }

    /// The queue row stays locked past the write deadline, so the gateway stops
    /// with the return unwritten. The job outlives it, and then a new process
    /// starts its own job before Discord replays the return.
    async fn a_return_whose_cancellation_failed_is_kept_until_its_replay(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let process = Process::new();
        let mut peer = Peer::with_heartbeat_interval(2_000).await;
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        wait_sequence(&gateway.store, 1).await;
        let removals = queue(pool).await;
        let mut held = pool.begin().await.unwrap();
        sqlx::query("SELECT FROM retention_guild_purge_queue WHERE guild_id = $1 FOR UPDATE")
            .bind(guild)
            .execute(&mut *held)
            .await
            .unwrap();
        peer.send(at(create(2, false), guild)).await;
        until("the return to fail or be passed over", async || {
            gateway.task.is_finished() || sequence(&gateway).await == 2
        })
        .await;
        // The statement outlives the gateway's deadline. Its connection does not.
        sqlx::query(
            "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND starts_with(query, $1)",
        )
        .bind(CANCEL)
        .execute(pool)
        .await
        .unwrap();
        held.rollback().await.unwrap();

        process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "the gateway stopped");
        until("the gateway to stop", async || gateway.task.is_finished()).await;
        assert!(gateway.task.await.unwrap().is_err());
        assert_eq!(gateway.store.load().await.unwrap().unwrap().sequence, 1);
        peer.close().await;

        let (process, mut peer) = (Process::new(), Peer::new().await);
        process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "restarted, not connected");
        let gateway = process.connect(pool, &peer).await;
        let auth = peer.authentication().await;
        assert_eq!((&auth["op"], &auth["d"]["seq"]), (&json!(6), &json!(1)));
        process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "connected, not replayed");
        assert_eq!(
            queue(pool).await,
            removals,
            "both keep their place and time"
        );
        assert_unrelated_work_ran(pool).await;

        peer.send(at(create(2, false), guild)).await;
        peer.send(json!({"op":0,"s":3,"t":"RESUMED","d":{}})).await;
        // A replay names only what changed, so the bot asks for the full list.
        assert_eq!(peer.authentication().await["op"], 2);
        assert_eq!(queued_ids(pool).await, [GONE], "the replay cancelled it");
        process.retention(pool).await;
        assert_eq!(queued_ids(pool).await, [GONE], "no full list yet");
        peer.send(ready_in(&peer, "next-session", &[guild])).await;
        wait_sequence(&gateway.store, 1).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_eq!(queue(pool).await.len(), 0);
        stop(gateway, peer, db).await;
    }

    /// The run already deleted the server's rows and is busy with the next one.
    async fn a_return_during_the_run_is_kept(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        wait_sequence(&gateway.store, 1).await;
        let mut held = pool.begin().await.unwrap();
        sqlx::query("SELECT FROM members WHERE guild_id = $1 FOR UPDATE")
            .bind(GONE)
            .execute(&mut *held)
            .await
            .unwrap();
        let returns = async {
            until("the run to reach the next server", async || {
                parked(pool, "DELETE FROM members").await == 1
            })
            .await;
            peer.send(at(create(2, false), guild)).await;
            until("the gateway to handle the return", async || {
                gateway_waits(pool).await
            })
            .await;
            held.rollback().await.unwrap();
        };
        tokio::join!(process.retention(pool), returns);
        wait_sequence(&gateway.store, 2).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_eq!(queue(pool).await.len(), 0);
        assert_unrelated_work_ran(pool).await;
        stop(gateway, peer, db).await;
    }

    /// The run's last statement already deleted the queue rows, so the return
    /// cannot be written until the run commits or gives the row back.
    async fn a_return_after_the_last_statement_is_kept(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        sqlx::raw_sql(
            "CREATE FUNCTION pause_after_delete() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_advisory_xact_lock_shared(3310); RETURN NULL; END $$;
             CREATE TRIGGER pause_after_delete AFTER DELETE ON retention_guild_purge_queue
             FOR EACH STATEMENT EXECUTE FUNCTION pause_after_delete()",
        )
        .execute(pool)
        .await
        .unwrap();
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        wait_sequence(&gateway.store, 1).await;
        let mut held = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(3310)")
            .execute(&mut *held)
            .await
            .unwrap();
        let returns = async {
            until("the run to finish its last statement", async || {
                parked(pool, DEQUEUE).await == 1
            })
            .await;
            peer.send(at(create(2, false), guild)).await;
            until("the gateway to handle the return", async || {
                gateway_waits(pool).await
            })
            .await;
            held.rollback().await.unwrap();
        };
        tokio::join!(process.retention(pool), returns);
        wait_sequence(&gateway.store, 2).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_eq!(queue(pool).await.len(), 0);
        assert_unrelated_work_ran(pool).await;
        stop(gateway, peer, db).await;
    }

    /// The run holds both queue rows and checks the servers. The first one is back
    /// before the check is over, and its cancellation waits behind the run.
    async fn a_return_during_the_last_check_is_kept(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        wait_sequence(&gateway.store, 1).await;
        let returns = async || {
            peer.send(at(create(2, false), guild)).await;
            until("the gateway to see the return", async || {
                !process.confirms(guild)
            })
            .await;
        };
        process.retention_while(pool, returns).await;
        wait_sequence(&gateway.store, 2).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_eq!(queue(pool).await.len(), 0);
        assert_unrelated_work_ran(pool).await;
        stop(gateway, peer, db).await;
    }

    /// The run holds both queue rows, so the return waits. By the time of the check the
    /// bot is out of that server again. The run was for the first removal, and the return
    /// ended that one. The second removal has 72 hours of its own.
    async fn a_return_counts_even_if_the_bot_is_out_again_before_it_is_written(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let removals = queue(pool).await;
        let rest = discord(out).await;
        let (process, mut peer) = (Process::asking(&rest), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        wait_sequence(&gateway.store, 1).await;
        let returns_and_leaves = async || {
            peer.send(at(create(2, false), guild)).await;
            until("the gateway to see the return", async || {
                process.0.absent_from(guild) == Some(false)
            })
            .await;
            peer.send(at(delete(3, None), guild)).await;
            until("the gateway to see the second removal", async || {
                process.0.absent_from(guild) == Some(true)
            })
            .await;
            process.settle();
            process.0.confirm_removals(false).await;
        };
        process.retention_while(pool, returns_and_leaves).await;
        wait_sequence(&gateway.store, 3).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        let waiting = queue(pool).await;
        assert_eq!(waiting.len(), 1, "the second removal waits");
        assert!(!removals.contains(&waiting[0]), "with a time of its own");
        assert_unrelated_work_ran(pool).await;

        process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 0, "nothing holds it any more");
        stop(gateway, peer, db).await;
    }

    async fn a_connection_lost_during_the_last_check_keeps_every_server(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let removals = queue(pool).await;
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        wait_sequence(&gateway.store, 1).await;
        let reconnects = async || {
            peer.send(json!({"op":7,"d":null})).await;
            until("the gateway to lose its connection", async || {
                !process.confirms(guild) && !process.confirms(GONE)
            })
            .await;
        };
        process.retention_while(pool, reconnects).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 3));
        assert_eq!(
            queue(pool).await,
            removals,
            "both keep their place and time"
        );
        assert_unrelated_work_ran(pool).await;
        stop(gateway, peer, db).await;
    }

    /// Discord lists the server but has not said that it is available, and later
    /// the connection is gone. Neither says that the bot is out of a server.
    async fn a_server_the_bot_cannot_vouch_for_stays_queued(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let removal = queue(pool).await.into_iter().find(|(id, _)| id == guild);
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[guild])).await;
        peer.send(at(create(2, true), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_eq!(queue(pool).await, Vec::from_iter(removal));
        assert_unrelated_work_ran(pool).await;

        peer.send(at(delete(3, None), guild)).await;
        wait_sequence(&gateway.store, 3).await;
        let removals = queue(pool).await;
        stop_runner(gateway.stop, gateway.task).await;
        process.retention(pool).await;
        assert_eq!(rows(pool, guild).await, 3, "the gateway stopped");
        assert_eq!(queue(pool).await, removals);
        peer.close().await;
        db.close().await.unwrap();
    }

    /// A new bot process: Discord resumes the session, then names every server the
    /// bot is in.
    async fn restart(pool: &PgPool, guilds: &[&str]) -> (Process, RunningGateway, Peer) {
        let process = Process::new();
        let (gateway, peer) = reconnect(&process, pool, guilds).await;
        (process, gateway, peer)
    }

    async fn reconnect(
        process: &Process,
        pool: &PgPool,
        guilds: &[&str],
    ) -> (RunningGateway, Peer) {
        let mut peer = Peer::new().await;
        let gateway = process.connect(pool, &peer).await;
        let resume = peer.authentication().await;
        assert_eq!(resume["op"], 6);
        let next = resume["d"]["seq"].as_u64().unwrap() + 1;
        peer.send(json!({"op":0,"s":next,"t":"RESUMED","d":{}}))
            .await;
        assert_eq!(peer.authentication().await["op"], 2);
        peer.send(ready_in(&peer, "restarted", guilds)).await;
        wait_sequence(&gateway.store, 1).await;
        (gateway, peer)
    }

    /// Discord never sends the return, only the event after it. The bot sees the
    /// gap and trusts nothing until a restart gets the full list.
    async fn a_return_that_never_arrived_is_kept_until_a_restart(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let removals = queue(pool).await;
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[])).await;
        peer.send(at(create(3, false), BYSTANDER)).await;
        wait_sequence(&gateway.store, 3).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 3));
        assert_eq!(queue(pool).await, removals);
        stop_runner(gateway.stop, gateway.task).await;
        peer.close().await;

        let (process, gateway, peer) = restart(pool, &[guild]).await;
        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        assert_eq!(queue(pool).await.len(), 0);
        stop(gateway, peer, db).await;
    }

    /// The run cannot tell that the bot is out of either server, and cannot store its
    /// alert. The process ends before anyone reads its counts. In the next one the first
    /// server is back and the other is confirmed gone, so no run finds anything wrong.
    async fn an_uncertain_removal_is_reported_even_if_a_restart_and_a_return_clear_it(guild: &str) {
        let Some(db) = two_removals(guild).await else {
            return;
        };
        let pool = db.pool();
        let rename = async |sql| sqlx::raw_sql(sql).execute(pool).await.unwrap();
        rename("ALTER TABLE retention_alerts RENAME TO missing").await;
        Process::new().retention(pool).await;
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 3));
        assert_unrelated_work_ran(pool).await;
        rename("ALTER TABLE missing RENAME TO retention_alerts").await;

        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[guild])).await;
        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        for _ in 0..2 {
            process.retention(pool).await;
        }
        assert_eq!((rows(pool, guild).await, rows(pool, GONE).await), (3, 0));
        let alerts: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(alerts, [(2, 0)]);
        stop(gateway, peer, db).await;
    }

    /// The bot is removed while it is down and Discord never says so. Nothing
    /// queues the purge until someone does it by hand, as the runbook describes.
    async fn a_removal_that_never_arrived_is_purged_once_queued_with_its_time(guild: &str) {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        seed(pool, guild).await;
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[guild])).await;
        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        stop_runner(gateway.stop, gateway.task).await;
        peer.close().await;

        let (process, gateway, peer) = restart(pool, &[]).await;
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));

        sqlx::query(
            "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
             VALUES ($1, now() - interval '80 hours')
             ON CONFLICT (guild_id) DO NOTHING",
        )
        .bind(guild)
        .execute(pool)
        .await
        .unwrap();
        process.retention(pool).await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (0, 0));
        let metrics = two_bot_core::metrics::global().render(None);
        assert!(metrics.contains("\ntwo_bot_retention_guild_purges_overdue 1\n"));
        stop(gateway, peer, db).await;
    }

    async fn in_two_servers(pool: &PgPool, guild: &str) -> (Process, RunningGateway, Peer) {
        let process = Process::new();
        let (gateway, peer) = join_two_servers(&process, pool, guild).await;
        (process, gateway, peer)
    }

    async fn join_two_servers(
        process: &Process,
        pool: &PgPool,
        guild: &str,
    ) -> (RunningGateway, Peer) {
        for joined in [guild, BYSTANDER] {
            seed(pool, joined).await;
        }
        let mut peer = Peer::new().await;
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        peer.send(ready_in(&peer, "session", &[guild, BYSTANDER]))
            .await;
        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        (gateway, peer)
    }

    async fn stop_bot(gateway: RunningGateway, peer: Peer) {
        stop_runner(gateway.stop, gateway.task).await;
        peer.close().await;
    }

    async fn a_removal_that_never_arrived_is_counted_on_the_second_look(guild: &str) {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        index_raw_captures_by_server(pool).await;
        let (process, gateway, peer) = in_two_servers(pool, guild).await;
        assert_eq!(process.count_missed(pool).await, Some(0));
        stop_bot(gateway, peer).await;

        let (process, gateway, peer) = restart(pool, &[BYSTANDER]).await;
        assert_eq!(
            process.count_missed(pool).await,
            None,
            "one look proves nothing"
        );
        for _ in 0..2 {
            assert_eq!(process.count_missed(pool).await, Some(1));
        }
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));
        assert_eq!(rows(pool, BYSTANDER).await, 3);

        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        assert_eq!(process.count_missed(pool).await, Some(0), "it is back");
        stop(gateway, peer, db).await;
    }

    async fn a_second_removal_that_never_arrived_is_counted_beside_the_note_of_the_first(
        guild: &str,
    ) {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        index_raw_captures_by_server(pool).await;
        let (process, gateway, peer) = in_two_servers(pool, guild).await;
        peer.send(at(delete(3, None), guild)).await;
        wait_sequence(&gateway.store, 3).await;
        assert_eq!(queued_ids(pool).await, [guild]);
        assert_eq!(process.0.absent_from(guild), Some(true));
        peer.send(at(create(4, false), guild)).await;
        wait_sequence(&gateway.store, 4).await;
        stop_bot(gateway, peer).await;

        let (process, gateway, peer) = restart(pool, &[BYSTANDER]).await;
        let notes: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM retention_guild_purge_queue
             WHERE starts_with(guild_id, 'returned:')",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!((notes, queue(pool).await.len()), (1, 0));
        assert_eq!(process.count_missed(pool).await, None);
        assert_eq!(process.count_missed(pool).await, Some(1));
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));
        stop(gateway, peer, db).await;
    }

    async fn index_raw_captures_by_server(pool: &PgPool) {
        sqlx::raw_sql(include_str!(
            "../../../cutover/migration-candidates/event_store_guild_index.sql"
        ))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn capture(pool: &PgPool, guild: &str) {
        let store = GatewaySessionStore::new(pool.clone(), guild.to_owned(), 0);
        let session = GatewaySession {
            session_id: format!("captured-{guild}"),
            sequence: 1,
            resume_url: String::new(),
            updated_at_ms: time::OffsetDateTime::now_utc().unix_timestamp() * 1000,
        };
        let capture = GatewayCapture {
            event_type: "VOICE_STATE_UPDATE",
            user_id: Some(RETENTION_MEMBER.to_owned()),
            ..GatewayCapture::default()
        };
        store
            .commit_dispatch_with_capture(&session, FunnelBatch::default(), None, Some(capture))
            .await
            .unwrap();
        assert_eq!(captures(pool, guild).await, 1);
    }

    async fn captures(pool: &PgPool, guild: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM event_store WHERE guild_id = $1")
            .bind(guild)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn a_missed_removal_that_only_raw_captures_show_is_counted_until_it_is_queued(
        guild: &str,
    ) {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        index_raw_captures_by_server(pool).await;
        for captured in [FORMER, guild] {
            capture(pool, captured).await;
        }
        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        peer.authentication().await;
        let guilds = [guild, FORMER, BYSTANDER];
        peer.send(ready_in(&peer, "session", &guilds)).await;
        peer.send(at(create(2, false), guild)).await;
        wait_sequence(&gateway.store, 2).await;
        assert_eq!(process.count_missed(pool).await, Some(0));
        stop_bot(gateway, peer).await;

        let (process, gateway, peer) = restart(pool, &[BYSTANDER]).await;
        assert_eq!(process.count_missed(pool).await, None);
        let log = crate::tracing_capture::global();
        let before = log.text().len();
        assert_eq!(process.count_missed(pool).await, Some(2));
        let log = log.text()[before..].to_owned();
        let line = log.lines().find(|line| line.contains("retention_unqueued"));
        let line = line.expect("the runbook reads the count from the log");
        assert!(line.contains("count=2"), "{line}");
        assert!(!guilds.iter().any(|guild| line.contains(guild)), "{line}");
        for (queued, left) in [(FORMER, 1), (guild, 0)] {
            assert_eq!(captures(pool, queued).await, 1);
            handle_guild_delete(pool, queued, None).await.unwrap();
            assert_eq!(process.count_missed(pool).await, Some(left));
        }
        process.retention(pool).await;
        assert_eq!(
            captures(pool, guild).await + captures(pool, FORMER).await,
            0
        );
        assert_eq!(process.count_missed(pool).await, Some(0));
        stop(gateway, peer, db).await;
    }

    async fn raw_captures_that_are_not_read_make_the_count_a_lower_bound(guild: &str) {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        capture(pool, FORMER).await;
        let (process, gateway, peer) = in_two_servers(pool, guild).await;
        for _ in 0..2 {
            assert_eq!(process.count_missed(pool).await, None);
        }
        stop_bot(gateway, peer).await;
        sqlx::raw_sql("CREATE INDEX idx_event_store_guild_id ON event_store (event_type)")
            .execute(pool)
            .await
            .unwrap();

        let (process, gateway, peer) = restart(pool, &[BYSTANDER]).await;
        assert_eq!(process.count_missed(pool).await, None);
        assert_eq!(process.count_missed(pool).await, Some(1));
        handle_guild_delete(pool, guild, None).await.unwrap();
        assert_eq!(process.count_missed(pool).await, None);
        stop(gateway, peer, db).await;
    }

    async fn a_replayed_removal_is_queued_and_not_counted(guild: &str) {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        index_raw_captures_by_server(pool).await;
        let (_, gateway, peer) = in_two_servers(pool, guild).await;
        stop_bot(gateway, peer).await;

        let (process, mut peer) = (Process::new(), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        assert_eq!(peer.authentication().await["op"], 6);
        peer.send(at(delete(3, None), guild)).await;
        peer.send(json!({"op":0,"s":4,"t":"RESUMED","d":{}})).await;
        assert_eq!(peer.authentication().await["op"], 2);
        assert_eq!(queued_ids(pool).await, [guild]);
        assert_eq!(process.count_missed(pool).await, None, "no READY yet");
        peer.send(ready_in(&peer, "restarted", &[BYSTANDER])).await;
        wait_sequence(&gateway.store, 1).await;
        for _ in 0..2 {
            assert_eq!(process.count_missed(pool).await, Some(0));
        }
        stop(gateway, peer, db).await;
    }

    /// The bot is removed and comes back, and then gets one more removal while the queue
    /// takes no row. So the data has no purge, and the removal can be the first one again.
    async fn unqueued_removal(
        guild: &str,
        rest: &MockRest,
    ) -> Option<(TestDatabase, Process, RunningGateway, Peer)> {
        let db = database().await?;
        let pool = db.pool();
        index_raw_captures_by_server(pool).await;
        let process = Process::asking(rest);
        let (gateway, peer) = join_two_servers(&process, pool, guild).await;
        peer.send(at(delete(3, None), guild)).await;
        peer.send(at(create(4, false), guild)).await;
        wait_sequence(&gateway.store, 4).await;

        let _skips = replay_needed_serial().lock().await;
        let rename = async |sql| sqlx::raw_sql(sql).execute(pool).await.unwrap();
        rename("ALTER TABLE retention_guild_purge_queue RENAME TO missing").await;
        peer.send(at(delete(5, None), guild)).await;
        wait_sequence(&gateway.store, 5).await;
        rename("ALTER TABLE missing RENAME TO retention_guild_purge_queue").await;
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));
        Some((db, process, gateway, peer))
    }

    async fn an_unqueued_removal_that_discord_denies_is_not_counted(guild: &str) {
        let list = json!([{"id": guild}, {"id": BYSTANDER}]);
        let rest = discord(move |_| (200, list.clone())).await;
        let Some((db, process, gateway, peer)) = unqueued_removal(guild, &rest).await else {
            return;
        };
        let pool = db.pool();
        process.settle();
        process.retention(pool).await;
        for _ in 0..3 {
            assert_eq!(process.count_missed(pool).await, Some(0));
        }
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));
        stop(gateway, peer, db).await;
        rest.shutdown().await;
    }

    async fn an_unqueued_removal_is_not_counted_until_discord_confirms_it(guild: &str) {
        let up = Arc::new(AtomicBool::new(false));
        let answers = Arc::clone(&up);
        let rest = discord(
            move |full_list| match (answers.load(Ordering::SeqCst), full_list) {
                (false, _) => (503, json!({})),
                (true, true) => (200, json!([{"id": BYSTANDER}])),
                (true, false) => out(false),
            },
        )
        .await;
        let Some((db, process, gateway, peer)) = unqueued_removal(guild, &rest).await else {
            return;
        };
        let pool = db.pool();
        process.settle();
        for _ in 0..2 {
            for _ in 0..2 {
                assert_eq!(process.count_missed(pool).await, None, "nobody can tell");
            }
            process.retention(pool).await;
        }
        seed(pool, FORMER).await;
        assert_eq!(process.count_missed(pool).await, None);
        assert_eq!(process.count_missed(pool).await, Some(1), "the other one");

        up.store(true, Ordering::SeqCst);
        process.retention(pool).await;
        assert_eq!(process.count_missed(pool).await, Some(1), "one look");
        assert_eq!(process.count_missed(pool).await, Some(2));
        assert_eq!((rows(pool, guild).await, queue(pool).await.len()), (3, 0));

        peer.send(at(create(6, false), guild)).await;
        wait_sequence(&gateway.store, 6).await;
        assert_eq!(process.count_missed(pool).await, Some(1), "it is back");
        handle_guild_delete(pool, FORMER, None).await.unwrap();
        assert_eq!(process.count_missed(pool).await, Some(0), "it is queued");
        assert_eq!((rows(pool, guild).await, rows(pool, FORMER).await), (3, 3));
        stop(gateway, peer, db).await;
        rest.shutdown().await;
    }

    /// Every one of the `missed` servers is absent on one look. Then the connection drops, and
    /// a retention run gets the servers in `listed` from Discord's API. The next READY lacks
    /// them all again. Returns the two looks after it.
    async fn looks_after_a_list(
        missed: &[&str],
        listed: &[&str],
        look_while_down: bool,
    ) -> Option<[Option<u64>; 2]> {
        let db = database().await?;
        let pool = db.pool();
        index_raw_captures_by_server(pool).await;
        for left in missed.iter().chain(&[GONE]) {
            seed(pool, left).await;
        }
        handle_guild_delete(pool, GONE, None).await.unwrap();
        let removal = queue(pool).await;
        let list: Value = listed.iter().map(|id| json!({"id": id})).collect();
        let rest = discord(move |_| (200, list.clone())).await;
        let (process, mut peer) = (Process::asking(&rest), Peer::new().await);
        let gateway = process.connect(pool, &peer).await;
        assert_eq!(peer.authentication().await["op"], 2);
        peer.send(ready_in(&peer, "session", &[BYSTANDER])).await;
        wait_sequence(&gateway.store, 1).await;
        assert_eq!(process.count_missed(pool).await, None, "the first look");

        peer.send(json!({"op":7,"d":null})).await;
        assert_eq!(peer.authentication().await["op"], 6);
        assert!(!process.0.can_tell(), "the connection is down");
        process.retention(pool).await;
        let ids = missed.iter().map(|&id| id.to_owned()).collect::<Vec<_>>();
        let inside = process.0.whereabouts(&ids).inside;
        assert_eq!(inside, listed.iter().map(|&id| id.to_owned()).collect());
        if look_while_down {
            assert_eq!(process.count_missed(pool).await, None, "nobody can tell");
        }
        assert_eq!(queue(pool).await, removal, "the purge waits");

        peer.send(json!({"op":9,"d":false})).await;
        assert_eq!(peer.authentication().await["op"], 2);
        peer.send(ready_in(&peer, "later", &[BYSTANDER])).await;
        until("READY", async || process.0.can_tell()).await;
        let looks = [
            process.count_missed(pool).await,
            process.count_missed(pool).await,
        ];
        process.retention(pool).await;
        assert_eq!((rows(pool, GONE).await, queue(pool).await.len()), (0, 0));
        for left in missed {
            assert_eq!(rows(pool, left).await, 3, "nothing deletes it");
        }
        stop(gateway, peer, db).await;
        rest.shutdown().await;
        Some(looks)
    }

    async fn a_return_that_only_the_api_saw_starts_the_count_again(guild: &str) {
        for look_while_down in [true, false] {
            let Some(looks) = looks_after_a_list(&[guild], &[guild], look_while_down).await else {
                return;
            };
            assert_eq!(looks, [None, Some(1)], "look while down {look_while_down}");
        }
    }

    async fn a_return_that_only_the_api_saw_clears_no_other_suspicion(guild: &str) {
        let Some(looks) = looks_after_a_list(&[guild], &[], false).await else {
            return;
        };
        assert_eq!(looks, [Some(1); 2], "the list lacks it too");
        let looks = looks_after_a_list(&[guild, FORMER], &[guild], false).await;
        assert_eq!(looks, Some([Some(1), Some(2)]), "only one was back");
    }
}
