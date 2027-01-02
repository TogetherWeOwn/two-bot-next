//! Opt-in database + gateway tests. Never inherit the runtime DATABASE_URL.
//! Only agent-testdb or CI's loopback service, as agent_test, is accepted.

#[path = "../tests/common/database_guard.rs"]
mod database_guard;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions};
use sqlx::{Connection as _, PgPool};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, RwLock};
use tokio::task::JoinHandle;
use tokio_websockets::{Message, ServerBuilder};
use tracing::{instrument::WithSubscriber as _, Instrument as _};
use twilight_gateway::{ConfigBuilder, Intents, Shard, ShardId};
use two_bot_core::gateway_funnel::{FunnelBatch, GatewayFunnelBuffer};
use two_bot_core::gateway_session::{DispatchAction, GatewaySession, SESSION_MAX_AGE_MS};
use two_bot_core::{EventType, FunnelEvent, FunnelStore};
use two_bot_cutover::gateway_session::GatewaySessionStore;

use crate::gateway::{
    build_pipeline, ensure_crypto_provider, load_boot_session, run_shard, GatewayState,
};

mod activity_capture;
mod automod_recovery;
mod backpressure_acceptance;
mod checkpoint_refresh_safety;
mod checkpoint_touch;
mod cold_resume_buffer;
mod commands;
mod custom_composition;
mod dispatch_backlog;
mod dispatch_cause;
mod duplicate_refusal;
mod erasure_restore_replay;
mod force_identify;
mod guild_dispatch_capture;
mod interruptions;
mod lost_session;
mod member_journey;
mod member_list;
mod message_groups;
mod onboarding;
mod persistent;
mod recovery;
mod redelivery;
mod roster_watch;
mod rsvp;
pub(crate) mod schedule;
mod supervised_reconnect;
mod transport;
mod voice;
mod voice_capture;
mod voice_restore;
mod voice_visits;

const GUILD: &str = "2222";
const RESUME_URL: &str = "wss://gateway.discord.gg";
const TOKEN: &str = "mock-token";

struct TestDb {
    pool: PgPool,
    admin: PgPool,
    options: PgConnectOptions,
    schema: String,
    store: GatewaySessionStore,
}

impl TestDb {
    async fn new() -> Self {
        Self::with_pool_max(3).await
    }

    async fn with_pool_max(pool_max: u32) -> Self {
        Self::create(pool_max, false).await
    }

    /// For a test that holds up saves. Every save takes the advisory lock
    /// `gateway:{guild}:{shard}`, and such a lock belongs to the database, not to
    /// a schema. A database of its own keeps the test from holding up the others,
    /// so they all run at the same time.
    async fn exclusive() -> Self {
        Self::exclusive_with_pool_max(3).await
    }

    async fn exclusive_with_pool_max(pool_max: u32) -> Self {
        Self::create(pool_max, true).await
    }

    async fn create(pool_max: u32, own_database: bool) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut options = database_guard::test_options();
        let connect = |options: &PgConnectOptions| {
            PgPoolOptions::new()
                .max_connections(1)
                .connect_with(options.clone())
        };
        let mut admin = connect(&options).await.expect("agent test database");
        let schema = format!(
            "gateway_test_{}_{}_{}",
            std::process::id(),
            two_bot_core::funnel::now_millis_for_test(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        assert!(schema
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        if own_database {
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {schema}")))
                .execute(&admin)
                .await
                .expect("create own database");
            admin.close().await;
            options = options.database(&schema);
            admin = connect(&options).await.expect("own database");
        }
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .expect("create isolated schema");
        let pool = PgPoolOptions::new()
            .max_connections(pool_max)
            .connect_with(options.clone().options([("search_path", schema.clone())]))
            .await
            .expect("scoped test pool");
        sqlx::migrate!("../cutover/migrations")
            .run(&pool)
            .await
            .expect("migrations");
        let store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0).with_resume_policy(
            two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
        );
        Self {
            pool,
            admin,
            options,
            schema,
            store,
        }
    }

    async fn independent_pool(&self, pool_max: u32) -> PgPool {
        PgPoolOptions::new()
            .max_connections(pool_max)
            .connect_with(
                self.options
                    .clone()
                    .options([("search_path", self.schema.clone())]),
            )
            .await
            .expect("independent scoped test pool")
    }

    async fn close(self) {
        self.pool.close().await;
        assert!(self
            .schema
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {}_web_v1 CASCADE; DROP SCHEMA {} CASCADE",
            self.schema, self.schema
        )))
        .execute(&self.admin)
        .await
        .expect("drop own test schema");
        self.admin.close().await;
        if self.options.get_database() == Some(self.schema.as_str()) {
            let mut server = PgConnection::connect_with(&database_guard::test_options())
                .await
                .expect("agent test database");
            // FORCE also ends the connections of a store the test left open.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE {} WITH (FORCE)",
                self.schema
            )))
            .execute(&mut server)
            .await
            .expect("drop own database");
        }
    }

    async fn count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM events")
            .fetch_one(&self.pool)
            .await
            .expect("row count")
    }
}

fn checkpoint(id: &str, seq: u64, url: &str) -> GatewaySession {
    GatewaySession {
        session_id: id.into(),
        sequence: seq,
        resume_url: url.into(),
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
    }
}

fn event(kind: EventType, at: &str) -> FunnelEvent {
    FunnelEvent {
        guild_id: 2222,
        member_id: Some(77),
        event_type: kind,
        occurred_at: at.into(),
        source: "gateway".into(),
        metadata: None,
        dedupe_token: None,
    }
}

#[tokio::test]
async fn gateway_transaction_rolls_back_effects_and_sequence_and_rejects_replay() {
    let db = TestDb::new().await;
    let first = event(EventType::FirstMessage, "2026-09-29T12:00:00.000Z");
    let saved = checkpoint("mock-session", 42, RESUME_URL);
    db.store
        .commit_dispatch(
            &saved,
            FunnelBatch {
                events: vec![first.clone()],
                ..Default::default()
            },
        )
        .await
        .expect("commit");
    assert_eq!(db.count().await, 1);
    let mut changed_timestamp = event(EventType::MemberLeave, "2026-09-29T12:00:01.000Z");
    assert_eq!(
        db.store
            .commit_dispatch(
                &saved,
                FunnelBatch {
                    events: vec![changed_timestamp.clone()],
                    ..Default::default()
                }
            )
            .await
            .expect("duplicate"),
        DispatchAction::Duplicate
    );
    assert_eq!(db.count().await, 1);
    let hydrated =
        GatewayFunnelBuffer::from_milestones(db.store.milestones().await.expect("milestones"));
    assert_eq!(
        hydrated.next_message_rung(2222, 77, "2026-09-29T12:00:01.000Z"),
        Some(EventType::SecondMessage)
    );
    changed_timestamp.occurred_at = "not-a-timestamp".into();
    let bad = checkpoint("mock-session", 43, RESUME_URL);
    let batch = FunnelBatch {
        events: vec![
            event(EventType::SecondMessage, "2026-09-29T12:00:02.000Z"),
            changed_timestamp,
        ],
        ..Default::default()
    };
    assert!(db.store.commit_dispatch(&bad, batch).await.is_err());
    assert_eq!(
        db.store
            .load()
            .await
            .expect("load")
            .expect("session")
            .sequence,
        42
    );
    assert_eq!(db.count().await, 1);
    assert_eq!(
        db.store
            .commit_dispatch(
                &checkpoint("mock-session", 41, RESUME_URL),
                FunnelBatch::default()
            )
            .await
            .expect("regression"),
        DispatchAction::Duplicate
    );
    db.store
        .commit_dispatch(
            &checkpoint("new-session", 1, RESUME_URL),
            FunnelBatch::default(),
        )
        .await
        .expect("reset");
    assert_eq!(
        db.store
            .load()
            .await
            .expect("load")
            .expect("session")
            .sequence,
        1
    );
    db.close().await;
}

#[tokio::test]
async fn gateway_stale_session_is_cleared_before_boot() {
    let db = TestDb::new().await;
    let mut saved = checkpoint("expired", 42, RESUME_URL);
    saved.updated_at_ms -= SESSION_MAX_AGE_MS + 1;
    db.store
        .commit_dispatch(&saved, FunnelBatch::default())
        .await
        .expect("save stale");
    assert!(load_boot_session(&db.store).await.expect("boot").is_none());
    assert!(db.store.load().await.expect("load").is_none());
    db.close().await;
}

fn ready(url: &str, session: &str) -> Value {
    json!({"op":0,"s":1,"t":"READY","d":{
        "v":10,"user":{"id":"999","username":"mock-bot","discriminator":"0","mfa_enabled":false},
        "session_id":session,"resume_gateway_url":url,"guilds":[],"application":{"id":"1111","flags":0}
    }})
}

fn leave(seq: u64) -> Value {
    json!({"op":0,"s":seq,"t":"GUILD_MEMBER_REMOVE","d":{
        "guild_id":GUILD,"user":{"id":"77","username":"mock-member","discriminator":"0"}
    }})
}

struct MockGateway {
    url: String,
    auth: mpsc::Receiver<Value>,
    task: JoinHandle<()>,
}

impl MockGateway {
    /// Two connections in invalid-session mode: reject RESUME with opcode 9,
    /// then accept IDENTIFY. Otherwise run the supplied dispatch script.
    async fn new(invalid: bool, resume: bool) -> Self {
        Self::with_close(invalid, resume, None).await
    }

    async fn with_close(invalid: bool, resume: bool, close: Option<u16>) -> Self {
        Self::scripted(invalid, resume, close, false).await
    }

    async fn scripted(invalid: bool, resume: bool, close: Option<u16>, invalid_url: bool) -> Self {
        Self::scripted_with_dispatches(invalid, resume, close, invalid_url, vec![]).await
    }

    async fn scripted_with_dispatches(
        invalid: bool,
        resume: bool,
        close: Option<u16>,
        invalid_url: bool,
        dispatches: Vec<Value>,
    ) -> Self {
        let invalid = invalid || close.is_some();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock listen");
        let url = format!("ws://{}", listener.local_addr().expect("address"));
        let (sender, auth) = mpsc::channel(4);
        let gateway_url = format!("{url}{}", if invalid_url { "/invalid" } else { "" });
        let task = tokio::spawn(async move {
            for connection in 0..if invalid { 2 } else { 1 } {
                let (stream, _) = listener.accept().await.expect("mock accept");
                let (_, mut ws) = ServerBuilder::new()
                    .accept(stream)
                    .await
                    .expect("websocket");
                ws.send(Message::text(
                    json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string(),
                ))
                .await
                .expect("hello");
                while let Some(Ok(message)) = ws.next().await {
                    if !message.is_text() {
                        continue;
                    }
                    let packet: Value =
                        serde_json::from_str(message.as_text().expect("text")).expect("packet");
                    match packet["op"].as_u64() {
                        Some(1) => ws
                            .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                            .await
                            .expect("ack"),
                        Some(2 | 6) => {
                            sender.send(packet).await.expect("auth capture");
                            if invalid && connection == 0 {
                                let rejection = match close {
                                    Some(code) => Message::close(
                                        Some(tokio_websockets::CloseCode::try_from(code).unwrap()),
                                        "invalid session",
                                    ),
                                    None => Message::text("{\"op\":9,\"d\":false}".to_owned()),
                                };
                                ws.send(rejection).await.expect("invalid session");
                                while let Some(Ok(message)) = ws.next().await {
                                    if message.is_close() {
                                        break;
                                    }
                                }
                                break;
                            }
                            if resume {
                                ws.send(Message::text(leave(2).to_string()))
                                    .await
                                    .expect("replayed leave");
                                ws.send(Message::text(
                                    json!({"op":0,"s":3,"t":"RESUMED","d":{}}).to_string(),
                                ))
                                .await
                                .expect("resumed");
                            } else {
                                ws.send(Message::text(
                                    ready(&gateway_url, "fresh-session").to_string(),
                                ))
                                .await
                                .expect("ready");
                                ws.send(Message::text(leave(2).to_string()))
                                    .await
                                    .expect("leave");
                                for dispatch in &dispatches {
                                    ws.send(Message::text(dispatch.to_string()))
                                        .await
                                        .expect("scripted dispatch");
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        });
        Self { url, auth, task }
    }

    async fn authentication(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(20), self.auth.recv())
            .await
            .expect("auth deadline")
            .expect("auth")
    }
}

async fn wait_sequence(store: &GatewaySessionStore, sequence: u64) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if store
                .load()
                .await
                .expect("load")
                .is_some_and(|saved| saved.sequence == sequence)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("checkpoint deadline");
}

async fn wait_connected(state: &RwLock<GatewayState>) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while *state.read().await != GatewayState::Connected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("gateway connected deadline");
}

#[tokio::test(start_paused = true)]
async fn readiness_wait_requires_connected_state() {
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let waiting_state = state.clone();
    let waiting = tokio::spawn(async move { wait_connected(&waiting_state).await });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished(), "Armed is not ready");
    *state.write().await = GatewayState::Connected;
    tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("connected state observed")
        .expect("readiness waiter");
}

/// Non-DB regression: READY must never steer a reconnect to a remote host.
/// One loopback listener serves IDENTIFY -> READY -> opcode 7, then the RESUME.
#[tokio::test]
async fn ready_loopback_endpoint_keeps_reconnect_resume_local() {
    ensure_crypto_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock listen");
    let url = format!("ws://{}", listener.local_addr().expect("address"));
    let (auth_tx, mut auth) = mpsc::channel::<Value>(4);
    let (reconnect_tx, reconnect_rx) = tokio::sync::oneshot::channel::<()>();
    let ready_url = url.clone();
    let server = tokio::spawn(async move {
        let mut reconnect_rx = Some(reconnect_rx);
        for connection in 0..2 {
            let (stream, _) = listener.accept().await.expect("mock accept");
            let (_, mut ws) = ServerBuilder::new()
                .accept(stream)
                .await
                .expect("websocket");
            ws.send(Message::text(
                json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string(),
            ))
            .await
            .expect("hello");
            while let Some(Ok(message)) = ws.next().await {
                if message.is_close() {
                    break;
                }
                if !message.is_text() {
                    continue;
                }
                let packet: Value =
                    serde_json::from_str(message.as_text().expect("text")).expect("packet");
                match packet["op"].as_u64() {
                    Some(1) => ws
                        .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                        .await
                        .expect("ack"),
                    Some(2 | 6) => {
                        auth_tx.send(packet).await.expect("auth capture");
                        if connection == 0 {
                            ws.send(Message::text(
                                ready(&ready_url, "loopback-session").to_string(),
                            ))
                            .await
                            .expect("ready");
                            reconnect_rx
                                .take()
                                .expect("single reconnect gate")
                                .await
                                .expect("reconnect gate");
                            ws.send(Message::text("{\"op\":7,\"d\":null}".to_owned()))
                                .await
                                .expect("reconnect");
                        } else {
                            ws.send(Message::text(
                                json!({"op":0,"s":2,"t":"RESUMED","d":{}}).to_string(),
                            ))
                            .await
                            .expect("resumed");
                        }
                    }
                    _ => {}
                }
            }
        }
    });

    let config = crate::gateway::build_shard_config(TOKEN.into(), Intents::empty(), None);
    let config = ConfigBuilder::from(config).proxy_url(url.clone()).build();
    let mut shard = Shard::with_config(ShardId::ONE, config);
    let outcome = tokio::time::timeout(Duration::from_secs(20), async {
        let mut reconnect_tx = Some(reconnect_tx);
        let mut identified = false;
        let mut resume = None;
        let mut resumed = false;
        loop {
            tokio::select! {
                Some(packet) = auth.recv() => {
                    if !identified {
                        if packet["op"] != 2 {
                            return Err("first local authentication was not IDENTIFY");
                        }
                        identified = true;
                    } else {
                        resume = Some(packet);
                    }
                }
                item = shard.next() => {
                    let Some(Ok(twilight_gateway::Message::Text(text))) = item else { continue };
                    if text.contains("\"READY\"") {
                        if shard.resume_url() != Some(url.as_str()) {
                            return Err("READY redirected the resume endpoint outside loopback");
                        }
                        if let Some(gate) = reconnect_tx.take() {
                            gate.send(()).expect("release reconnect");
                        }
                    }
                    if text.contains("\"RESUMED\"") {
                        resumed = true;
                    }
                }
            }
            if let (true, Some(packet)) = (resumed, resume.as_ref()) {
                return Ok(packet.clone());
            }
        }
    })
    .await;
    server.abort();
    let _ = server.await;
    let resume = outcome
        .expect("local RESUME deadline")
        .expect("loopback-only reconnect");
    assert_eq!(resume["op"], 6);
    assert_eq!(resume["d"]["session_id"], "loopback-session");
    assert_eq!(resume["d"]["seq"], 1);
}

async fn spawn_runner(
    db: &TestDb,
    url: &str,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    Arc<RwLock<GatewayState>>,
) {
    spawn_runner_until_shutdown(db, url, None, std::future::pending()).await
}

async fn spawn_runner_with_commands(
    db: &TestDb,
    url: &str,
    commands: Option<Arc<crate::command_runtime::CommandRuntime>>,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    Arc<RwLock<GatewayState>>,
) {
    spawn_runner_until_shutdown(db, url, commands, std::future::pending()).await
}

async fn spawn_runner_until_shutdown(
    db: &TestDb,
    url: &str,
    commands: Option<Arc<crate::command_runtime::CommandRuntime>>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    Arc<RwLock<GatewayState>>,
) {
    spawn_runner_with_automod_until_shutdown(db, url, commands, None, shutdown).await
}

async fn spawn_runner_with_automod_until_shutdown(
    db: &TestDb,
    url: &str,
    commands: Option<Arc<crate::command_runtime::CommandRuntime>>,
    automod: Option<Arc<crate::automod_gateway::ProductionAutomod>>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    Arc<RwLock<GatewayState>>,
) {
    spawn_runner_with_store(&db.store, url, commands, automod, shutdown).await
}

async fn spawn_runner_with_store(
    store: &GatewaySessionStore,
    url: &str,
    commands: Option<Arc<crate::command_runtime::CommandRuntime>>,
    automod: Option<Arc<crate::automod_gateway::ProductionAutomod>>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    Arc<RwLock<GatewayState>>,
) {
    ensure_crypto_provider();
    let saved = load_boot_session(store).await.expect("load boot session");
    let shard = transport::test_shard(saved.as_ref(), url, None).expect("loopback transport");
    let pipeline = Arc::new(build_pipeline(
        store.milestones().await.expect("milestones"),
        None,
    ));
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let runner = run_shard(
        shard,
        pipeline,
        state.clone(),
        store.clone(),
        None,
        None,
        commands,
        automod,
        None,
        shutdown,
    );
    let task = tokio::spawn(runner.in_current_span().with_current_subscriber());
    (task, state)
}

#[tokio::test]
async fn http_shutdown_stops_the_real_gateway_runner_and_preserves_checkpoint() {
    let db = TestDb::new().await;
    let mut mock = MockGateway::new(false, false).await;
    let (shutdown, mut stopping) = tokio::sync::watch::channel(false);
    let (runner, state) = spawn_runner_until_shutdown(&db, &mock.url, None, async move {
        stopping.wait_for(|stopping| *stopping).await.unwrap();
    })
    .await;
    assert_eq!(mock.authentication().await["op"], 2);
    wait_sequence(&db.store, 2).await;
    wait_connected(&state).await;
    tokio::time::timeout(
        Duration::from_secs(2),
        crate::supervise_gateway(runner, async { Ok(()) }, state.clone(), shutdown),
    )
    .await
    .expect("production runner must receive shutdown and join its writer")
    .unwrap();
    assert_eq!(*state.read().await, GatewayState::Draining);
    assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 2);
    assert_eq!(db.count().await, 1);
    mock.task.abort();
    let _ = mock.task.await;
    db.close().await;
}

/// The process before could not move a milestone and left a note. The next one
/// moves it without another message.
#[tokio::test]
async fn a_new_process_settles_the_late_messages_of_the_one_before() {
    let db = TestDb::new().await;
    // Production runs both migration chains; the journal is in the other one.
    sqlx::raw_sql(include_str!(
        "../../store/migrations/0406_rollback_journal.sql"
    ))
    .execute(&db.pool)
    .await
    .unwrap();
    let row: i64 = sqlx::query_scalar(
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, idempotency_key)
         VALUES ('first_message', '44', $1, '2026-10-13T00:00:02Z', 'channel:2', $2) RETURNING id",
    )
    .bind(GUILD)
    .bind(format!("{GUILD}:44:first_message"))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO backfill_cursors (family, cursor) VALUES ($1, 'channel:1')")
        .bind(format!("late-message:{GUILD}:{row}:1791849601000"))
        .execute(&db.pool)
        .await
        .unwrap();

    let mut mock = MockGateway::new(false, false).await;
    let (runner, _) = spawn_runner(&db, &mock.url).await;
    assert_eq!(mock.authentication().await["op"], 2);
    let milestones = || async {
        sqlx::query_as::<_, (String, String)>(
            "SELECT event_type, source FROM events WHERE member_id = '44' ORDER BY occurred_at",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    };
    let settled = [
        ("first_message", "channel:1"),
        ("second_message", "channel:2"),
    ]
    .map(|(kind, source)| (kind.to_owned(), source.to_owned()));
    tokio::time::timeout(Duration::from_secs(5), async {
        while milestones().await != settled {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the late message takes its place");
    runner.abort();
    let _ = runner.await;
    mock.task.abort();
    let _ = mock.task.await;
    db.close().await;
}

#[tokio::test]
async fn pending_readyz_request_observes_drain_after_database_acquisition() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt as _;

    let db = TestDb::new().await;
    let gateway = Arc::new(RwLock::new(GatewayState::Connected));
    let app = crate::server::router(crate::server::SharedState::new(
        gateway.clone(),
        Some(db.pool.clone()),
    ));
    let mut held = Vec::new();
    for _ in 0..db.pool.options().get_max_connections() {
        held.push(db.pool.acquire().await.unwrap());
    }
    let response = app.oneshot(
        Request::builder()
            .uri("/readyz")
            .body(Body::empty())
            .unwrap(),
    );
    futures_util::pin_mut!(response);
    assert!(futures_util::poll!(&mut response).is_pending());
    *gateway.write().await = GatewayState::Draining;
    drop(held);
    let response = tokio::time::timeout(Duration::from_secs(2), response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    db.close().await;
}

#[tokio::test]
async fn gateway_checkpoints_foreign_member_dispatches_without_writing_members() {
    let db = TestDb::new().await;
    let add = |sequence, guild, id| {
        json!({"op":0,"s":sequence,"t":"GUILD_MEMBER_ADD","d":{
            "guild_id":guild,"user":{"id":id,"username":"fixture-bot","discriminator":"0","bot":true},
            "roles":[],"joined_at":"2026-09-30T12:00:00+00:00","pending":false,
            "deaf":false,"mute":false,"flags":0
        }})
    };
    let remove = |sequence, guild, id| {
        json!({"op":0,"s":sequence,"t":"GUILD_MEMBER_REMOVE","d":{
            "guild_id":guild,"user":{"id":id,"username":"fixture-bot","discriminator":"0","bot":true}
        }})
    };
    let update = |sequence, guild, id| {
        json!({"op":0,"s":sequence,"t":"GUILD_MEMBER_UPDATE","d":{
            "guild_id":guild,"user":{"id":id,"username":"fixture-member","discriminator":"0"},
            "roles":[],"pending":false
        }})
    };
    let voice = |sequence, channel: Option<&str>| {
        json!({"op":0,"s":sequence,"t":"VOICE_STATE_UPDATE","d":{
            "guild_id":"3333","user_id":"87","channel_id":channel,"session_id":"fixture",
            "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,
            "self_video":false,"suppress":false
        }})
    };
    let mut mock = MockGateway::scripted_with_dispatches(
        false,
        false,
        None,
        false,
        vec![
            add(3, "3333", "81"),
            remove(4, "3333", "82"),
            update(5, "3333", "85"),
            add(6, GUILD, "83"),
            remove(7, GUILD, "84"),
            update(8, GUILD, "86"),
            voice(9, Some("900")),
            voice(10, None),
        ],
    )
    .await;
    let capture = crate::logging::Capture::default();
    let subscriber = tracing::Dispatch::new(crate::logging::capture_subscriber(capture.clone()));
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let (runner, state) = spawn_runner_until_shutdown(&db, &mock.url, None, async move {
        let _ = shutdown.await;
    })
    .with_subscriber(subscriber)
    .await;
    assert_eq!(mock.authentication().await["op"], 2);
    wait_sequence(&db.store, 10).await;
    wait_connected(&state).await;
    let bots: Vec<(String, String)> =
        sqlx::query_as("SELECT guild_id, member_id FROM members WHERE is_bot ORDER BY member_id")
            .fetch_all(&db.pool)
            .await
            .expect("persisted bot members");
    assert_eq!(
        bots,
        [
            (GUILD.to_owned(), "83".to_owned()),
            (GUILD.to_owned(), "84".to_owned()),
        ]
    );
    let gate_clears: Vec<(String, String)> =
        sqlx::query_as("SELECT guild_id, member_id FROM events WHERE event_type = 'gate_cleared'")
            .fetch_all(&db.pool)
            .await
            .expect("persisted gate clears");
    assert_eq!(gate_clears, [(GUILD.to_owned(), "86".to_owned())]);
    let lines = capture.lines();
    let skipped: Vec<_> = lines
        .iter()
        .filter(|line| line["msg"] == "gateway_member_dispatch_skipped")
        .collect();
    assert_eq!(skipped.len(), 3);
    for (line, sequence, kind) in [
        (skipped[0], 3, "GUILD_MEMBER_ADD"),
        (skipped[1], 4, "GUILD_MEMBER_REMOVE"),
        (skipped[2], 5, "GUILD_MEMBER_UPDATE"),
    ] {
        assert_eq!(line["sequence"], sequence);
        assert_eq!(line["dispatch_kind"], kind);
        assert_eq!(line["source_guild_id"], "3333");
        assert_eq!(line["shard"], "ShardId { number: 0, total: 1 }");
        assert!(line.get("member_id").is_none());
    }
    stop.send(()).expect("stop gateway");
    tokio::time::timeout(Duration::from_secs(2), runner)
        .await
        .expect("gateway shuts down")
        .expect("gateway task joins")
        .expect("gateway exits cleanly");
    mock.task.abort();
    db.close().await;
}

/// Every event and presence the gateway handed to the voice sink, its room
/// consumer. `apply_dispatch` passes the same dispatches to the audit
/// translator, and the production sink passes presences to game activity.
#[derive(Default)]
struct ReachedRooms(std::sync::Mutex<Vec<twilight_model::gateway::event::Event>>);

impl two_bot::voice_rooms::VoiceEventSink for ReachedRooms {
    fn handle(&self, event: &twilight_model::gateway::event::Event, _: &DefaultInMemoryCache) {
        self.0.lock().unwrap().push(event.clone());
    }
    fn presence(&self, update: &twilight_model::gateway::payload::incoming::PresenceUpdate) {
        let event = twilight_model::gateway::event::Event::PresenceUpdate(Box::new(update.clone()));
        self.0.lock().unwrap().push(event);
    }
    fn disconnect(&self) {}
    fn needs_bootstrap(&self, _: &DefaultInMemoryCache) -> bool {
        false
    }
}

type DefaultInMemoryCache = twilight_cache_inmemory::DefaultInMemoryCache;

/// Typed dispatches `gateway_capture` stores for the configured guild.
const CAPTURED_KINDS: [&str; 12] = [
    "GUILD_MEMBER_UPDATE",
    "INVITE_CREATE",
    "INVITE_DELETE",
    "STAGE_INSTANCE_CREATE",
    "STAGE_INSTANCE_UPDATE",
    "STAGE_INSTANCE_DELETE",
    "GUILD_SCHEDULED_EVENT_CREATE",
    "GUILD_SCHEDULED_EVENT_UPDATE",
    "GUILD_SCHEDULED_EVENT_USER_ADD",
    "GUILD_SCHEDULED_EVENT_USER_REMOVE",
    "GUILD_SCHEDULED_EVENT_DELETE",
    "GUILD_AUDIT_LOG_ENTRY_CREATE",
];

/// Every typed dispatch kind the funnel, audit, capture, lifecycle or room
/// consumers act on, in one guild, ending on outage frames. Every id carries
/// the guild's digits, so a stored foreign id is findable in any column.
fn guild_dispatches(guild: &str, first: u64) -> Vec<Value> {
    let message = |id: &str, edited: Option<&str>| {
        json!({
            "id": id, "guild_id": guild, "channel_id": format!("{guild}4"), "type": 0,
            "author": {"id": "43", "username": "fixture", "discriminator": "0", "bot": false},
            "content": "fixture", "timestamp": "2026-10-01T12:00:00+00:00",
            "edited_timestamp": edited, "tts": false, "mention_everyone": false,
            "mentions": [], "mention_roles": [], "attachments": [], "embeds": [], "pinned": false
        })
    };
    let member = json!({"id": format!("{guild}1"), "username": "fixture-bot", "discriminator": "0", "bot": true});
    let scheduled = |status: u8| {
        json!({
            "id": format!("{guild}9"), "guild_id": guild, "channel_id": format!("{guild}3"),
            "entity_type": 2, "privacy_level": 2, "status": status, "name": "Fixture event",
            "description": null, "entity_metadata": null, "recurrence_rule": null,
            "scheduled_start_time": "2026-11-21T15:00:00+02:00", "scheduled_end_time": null,
            "creator_id": "31", "user_count": 3
        })
    };
    let stage = json!({
        "id": format!("{guild}0"), "guild_id": guild, "channel_id": format!("{guild}3"),
        "topic": "fixture", "privacy_level": 2, "guild_scheduled_event_id": null
    });
    let rsvp = json!({"guild_scheduled_event_id": format!("{guild}9"), "user_id": "47", "guild_id": guild});
    let frames = [
        (
            "GUILD_MEMBER_ADD",
            json!({
                "guild_id": guild, "user": member,
                "roles": [], "joined_at": "2026-09-30T12:00:00+00:00", "pending": false,
                "deaf": false, "mute": false, "flags": 0
            }),
        ),
        (
            "GUILD_MEMBER_UPDATE",
            json!({"guild_id": guild, "user": member, "roles": [format!("{guild}2")], "pending": false}),
        ),
        ("MESSAGE_CREATE", message(&format!("{guild}5"), None)),
        (
            "MESSAGE_UPDATE",
            message(&format!("{guild}5"), Some("2026-10-01T12:00:01+00:00")),
        ),
        (
            "MESSAGE_DELETE",
            json!({"id": format!("{guild}5"), "channel_id": format!("{guild}4"), "guild_id": guild}),
        ),
        (
            "PRESENCE_UPDATE",
            json!({
                "user": {"id": "42"}, "guild_id": guild, "status": "online",
                "activities": [{"name": "Fixture Game", "type": 0, "created_at": 1790000000000_u64}],
                "client_status": {"desktop": "online"}
            }),
        ),
        (
            "VOICE_STATE_UPDATE",
            json!({
                "guild_id": guild, "user_id": "44", "channel_id": format!("{guild}7"), "session_id": "fixture",
                "deaf": false, "mute": false, "self_deaf": false, "self_mute": false,
                "self_video": false, "suppress": false
            }),
        ),
        (
            "GUILD_AUDIT_LOG_ENTRY_CREATE",
            json!({
                "id": format!("{guild}6"), "guild_id": guild, "action_type": 72,
                "user_id": "45", "target_id": "43", "changes": []
            }),
        ),
        (
            "CHANNEL_DELETE",
            json!({
                "id": format!("{guild}7"), "guild_id": guild, "type": 2, "name": "fixture room",
                "position": 0, "permission_overwrites": [], "bitrate": 64000, "user_limit": 0
            }),
        ),
        (
            "INTERACTION_CREATE",
            json!({
                "application_id": "1111", "attachment_size_limit": 10485760,
                "authorizing_integration_owners": {"0": guild},
                "id": format!("{guild}8"), "token": "fixture", "type": 2, "version": 1, "guild_id": guild,
                "member": {"permissions": "0", "roles": [], "deaf": false, "mute": false, "flags": 0,
                    "user": {"id": "43", "username": "fixture", "discriminator": "0"}},
                "data": {"id": "4444", "name": "fixture", "type": 1}
            }),
        ),
        (
            "INVITE_CREATE",
            json!({
                "guild_id": guild, "code": format!("fixture{guild}"), "uses": 0,
                "channel_id": format!("{guild}3"), "created_at": "2026-10-01T12:00:00+00:00",
                "inviter": {"id": "46", "username": "inviter", "discriminator": "0"},
                "max_age": 0, "max_uses": 0, "temporary": false
            }),
        ),
        (
            "INVITE_DELETE",
            json!({"guild_id": guild, "channel_id": format!("{guild}3"), "code": format!("fixture{guild}")}),
        ),
        ("STAGE_INSTANCE_CREATE", stage.clone()),
        ("STAGE_INSTANCE_UPDATE", stage.clone()),
        ("STAGE_INSTANCE_DELETE", stage),
        ("GUILD_SCHEDULED_EVENT_CREATE", scheduled(1)),
        ("GUILD_SCHEDULED_EVENT_UPDATE", scheduled(2)),
        ("GUILD_SCHEDULED_EVENT_USER_ADD", rsvp.clone()),
        ("GUILD_SCHEDULED_EVENT_USER_REMOVE", rsvp),
        ("GUILD_SCHEDULED_EVENT_DELETE", scheduled(3)),
        (
            "GUILD_MEMBER_REMOVE",
            json!({"guild_id": guild, "user": member}),
        ),
        ("GUILD_CREATE", json!({"id": guild, "unavailable": true})),
        ("GUILD_DELETE", json!({"id": guild, "unavailable": true})),
    ];
    (first..)
        .zip(frames)
        .map(|(s, (t, d))| json!({"op": 0, "s": s, "t": t, "d": d}))
        .collect()
}

fn kinds(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .map(|frame| frame["t"].as_str().unwrap().to_owned())
        .collect()
}

/// Owen serves one server and Discord delivers every server on the shard.
/// Another server's dispatches stay in the ordered checkpoint stream but
/// reach no room, audit row, game activity, capture row or member row,
/// except that server's own outage frames. Its return only cancels its own
/// purge. The home server's dispatches, its return and guildless dispatches
/// pass.
async fn assert_server_isolation(db: &TestDb, home: &str, foreign: &str) {
    let store = GatewaySessionStore::new(db.pool.clone(), home.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some("ws://127.0.0.1:1")),
    );
    let available = |guild: &str, sequence: u64| {
        let fixture = include_str!("../tests/fixtures/voice_guild.json")
            .replace("\"100\"", &format!("\"{guild}\""));
        json!({"op": 0, "s": sequence, "t": "GUILD_CREATE",
            "d": serde_json::from_str::<Value>(&fixture).unwrap()})
    };
    // The opt-out trigger names `public.privacy_opt_outs`; point this
    // schema's copy at its own table so attributed captures can be stored.
    let opt_out: String =
        sqlx::query_scalar("SELECT pg_get_functiondef('event_store_check_opt_out'::regproc)")
            .fetch_one(&db.pool)
            .await
            .expect("opt-out trigger");
    let local = opt_out.replace(
        "public.privacy_opt_outs",
        &format!("{}.privacy_opt_outs", db.schema),
    );
    assert_ne!(local, opt_out, "the trigger names the public opt-out table");
    sqlx::raw_sql(sqlx::AssertSqlSafe(local))
        .execute(&db.pool)
        .await
        .expect("schema-local opt-out trigger");
    let foreign_frames = guild_dispatches(foreign, 3);
    let mut next = 3 + foreign_frames.len() as u64;
    let mut frames = foreign_frames;
    frames.push(available(foreign, next));
    next += 1;
    let home_frames = guild_dispatches(home, next);
    next += home_frames.len() as u64;
    frames.extend(home_frames.iter().cloned());
    frames.push(available(home, next));
    next += 1;
    let mut direct = home_frames
        .iter()
        .find(|frame| frame["t"] == "MESSAGE_CREATE")
        .unwrap()
        .clone();
    direct["s"] = json!(next);
    direct["d"].as_object_mut().unwrap().remove("guild_id");
    frames.push(direct);
    let last = next;
    let mut mock = MockGateway::scripted_with_dispatches(false, false, None, false, frames).await;
    ensure_crypto_provider();
    let saved = load_boot_session(&store).await.expect("load boot session");
    let shard = transport::test_shard(saved.as_ref(), &mock.url, None).expect("loopback transport");
    let rooms = Arc::new(ReachedRooms::default());
    let home_id = home.parse::<u64>().unwrap();
    let mut state = crate::gateway::ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
    state.capture_guild = twilight_model::id::Id::new_checked(home_id);
    state.lifecycle_guild = state.capture_guild;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let mut runner = tokio::spawn(run_shard(
        shard,
        Arc::new(build_pipeline(
            store.milestones().await.expect("milestones"),
            None,
        )),
        state,
        store.clone(),
        None,
        None,
        None,
        None,
        Some(rooms.clone() as Arc<dyn two_bot::voice_rooms::VoiceEventSink>),
        async move {
            let _ = stopped.await;
        },
    ));
    assert_eq!(mock.authentication().await["op"], 2);
    let committed = || async {
        store
            .load()
            .await
            .ok()
            .flatten()
            .map(|saved| saved.sequence)
    };
    tokio::select! {
        () = async { while committed().await != Some(last) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        } } => {}
        stopped = &mut runner => {
            panic!("gateway stopped at checkpoint {:?}: {stopped:?}", committed().await);
        }
        () = tokio::time::sleep(Duration::from_secs(20)) => {
            panic!("checkpoint stalled at {:?}", committed().await);
        }
    }
    let reached = rooms.0.lock().unwrap().clone();
    let reached_from = |guild: Option<u64>| -> Vec<String> {
        reached
            .iter()
            .filter(|event| event.guild_id().map(|id| id.get()) == guild)
            .map(|event| event.kind().name().unwrap_or_default().to_owned())
            .collect()
    };

    // The production sinks behind the spy are process globals or the full
    // voice runtime, so replay what reached them through their real code:
    // the audit translator and store, and the game-activity collector.
    let audit = two_bot_core::audit_store::AuditStore::new(&db.pool);
    let empty = DefaultInMemoryCache::new();
    let mut audited = Vec::new();
    for (sequence, event) in (0..).zip(&reached) {
        for row in crate::audit_gateway::translate_with(
            event,
            &empty,
            "2026-10-01T12:00:02.000Z",
            sequence,
            None,
            None,
        ) {
            audit.record(&row, None).await.expect("audit row");
            audited.push(row.guild_id);
        }
    }
    let games = two_bot::voice_rooms::game_activity::GameActivityCollector::new();
    let now_ms = two_bot_core::funnel::now_millis_for_test();
    for event in &reached {
        if let twilight_model::gateway::event::Event::PresenceUpdate(update) = event {
            games.observe_presence(
                update.guild_id.get(),
                two_bot::voice_rooms::game_activity::presence_delta(update, now_ms - 60_000),
            );
        }
    }
    let playing = games.flush_guilds(true);
    for guild in &playing {
        two_bot::voice_rooms::game_activity::persist_guild(
            &db.pool,
            &games,
            *guild,
            15 * 60_000,
            now_ms,
        )
        .await
        .expect("game activity persists");
    }

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables
         WHERE table_schema = $1 AND table_type = 'BASE TABLE' ORDER BY 1",
    )
    .bind(&db.schema)
    .fetch_all(&db.pool)
    .await
    .expect("schema tables");
    let mut stored = Vec::new();
    for table in &tables {
        assert!(table
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
        let rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM \"{table}\" t WHERE to_jsonb(t)::text LIKE '%' || $1 || '%'"
        )))
        .bind(foreign)
        .fetch_one(&db.pool)
        .await
        .expect("foreign rows");
        if rows > 0 {
            stored.push(format!("{table}={rows}"));
        }
    }
    let foreign_reached = reached_from(foreign.parse().ok());
    assert!(
        foreign_reached == ["GUILD_CREATE", "GUILD_DELETE"]
            && playing == [home_id]
            && stored.is_empty(),
        "foreign server leaked. rooms: {foreign_reached:?}; game presence buffered for: \
         {playing:?}; stored foreign ids: {stored:?}"
    );

    let mut home_kinds = kinds(&home_frames);
    home_kinds.push("GUILD_CREATE".to_owned());
    assert_eq!(
        reached_from(Some(home_id)),
        home_kinds,
        "every home dispatch and the home return reach rooms"
    );
    assert!(
        reached_from(None).contains(&"MESSAGE_CREATE".to_owned()),
        "a guildless dispatch still passes"
    );
    assert!(
        !audited.is_empty() && audited.iter().all(|guild| guild == home),
        "home dispatches classify into home audit rows only: {audited:?}"
    );
    // Capture rows carry the checkpoint guild whatever the event's guild, so
    // the content scan above, not this column, proves no foreign capture.
    let captured: Vec<String> = sqlx::query_scalar("SELECT DISTINCT event_type FROM event_store")
        .fetch_all(&db.pool)
        .await
        .expect("home capture rows");
    let missing: Vec<_> = CAPTURED_KINDS
        .iter()
        .filter(|kind| !captured.iter().any(|stored| stored == *kind))
        .collect();
    assert!(
        missing.is_empty(),
        "home capture rows missing {missing:?}; stored {captured:?}"
    );
    let home_members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM members WHERE guild_id = $1 AND member_id = $2")
            .bind(home)
            .bind(format!("{home}1"))
            .fetch_one(&db.pool)
            .await
            .expect("home member");
    assert_eq!(home_members, 1, "the home join writes its member");
    stop.send(()).expect("stop gateway");
    tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .expect("gateway shuts down")
        .expect("gateway task joins")
        .expect("gateway exits cleanly");
    mock.task.abort();
}

/// Retention refuses ids that are not real-length snowflakes.
const STAGING: &str = "222222222222222222";
const PRODUCTION: &str = "333333333333333333";

#[tokio::test]
async fn gateway_isolates_the_staging_role_from_production_dispatches() {
    let db = TestDb::new().await;
    assert_server_isolation(&db, STAGING, PRODUCTION).await;
    db.close().await;
}

#[tokio::test]
async fn gateway_isolates_the_production_role_from_staging_dispatches() {
    let db = TestDb::new().await;
    assert_server_isolation(&db, PRODUCTION, STAGING).await;
    db.close().await;
}

#[tokio::test]
async fn gateway_invalid_session_falls_back_to_identify_and_replaces_checkpoint() {
    let db = TestDb::new().await;
    let mut mock = MockGateway::new(true, false).await;
    db.store
        .commit_dispatch(
            &checkpoint("invalid-session", 42, &mock.url),
            FunnelBatch::default(),
        )
        .await
        .expect("seed");
    let (runner, state) = spawn_runner(&db, &mock.url).await;
    let resume = mock.authentication().await;
    assert_eq!(resume["op"], 6);
    assert_eq!(resume["d"]["seq"], 42);
    let identify = mock.authentication().await;
    assert_eq!(identify["op"], 2);
    wait_sequence(&db.store, 2).await;
    assert_eq!(
        db.store
            .load()
            .await
            .expect("load")
            .expect("checkpoint")
            .session_id,
        "fresh-session"
    );
    wait_connected(&state).await;
    runner.abort();
    let _ = runner.await;
    mock.task.abort();
    db.close().await;
}
