//! Opt-in database + gateway tests. Never inherit the runtime DATABASE_URL.
//! Only agent-testdb or CI's loopback service, as agent_test, is accepted.

#[path = "../tests/common/database_guard.rs"]
mod database_guard;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, LazyLock,
};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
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

mod backpressure_acceptance;
mod checkpoint_refresh_safety;
mod checkpoint_touch;
mod commands;
mod custom_composition;
mod deadline;
mod dispatch_cause;
mod duplicate_refusal;
mod force_identify;
mod member_journey;
mod onboarding;
mod persistent;
mod recovery;
mod rsvp;
mod supervised_reconnect;
mod transport;
mod voice;

const GUILD: &str = "2222";
const RESUME_URL: &str = "wss://gateway.discord.gg";
const TOKEN: &str = "mock-token";

/// `GatewaySessionStore` serializes every checkpoint on
/// `pg_advisory_xact_lock(hashtextextended('gateway:{guild}:{shard}', 0))`.
/// An advisory lock belongs to the database, not to a schema, so all the
/// schema-isolated `TestDb`s of one process (same guild, same shard) contend
/// on a single key. A test that holds that key on purpose to block a
/// checkpoint therefore also stalls every sibling test's checkpoint past
/// `CHECKPOINT_IO_MAX`; the sibling's worker then panics "gateway checkpoint
/// failed" and the test hangs until its own deadline.
///
/// Ordinary tests hold this fence shared for the life of their `TestDb`; a test
/// that holds the checkpoint key (`TestDb::exclusive*`) holds it exclusively,
/// so it runs alone while the rest queue in `TestDb::new`. The serial CI step
/// (`--test-threads=1`) is unaffected.
static CHECKPOINT_KEY_FENCE: LazyLock<Arc<RwLock<()>>> = LazyLock::new(Arc::default);

/// Held only for its `Drop`.
#[allow(dead_code)]
enum CheckpointKeyFence {
    Shared(OwnedRwLockReadGuard<()>),
    Exclusive(OwnedRwLockWriteGuard<()>),
}

struct TestDb {
    pool: PgPool,
    admin: PgPool,
    schema: String,
    store: GatewaySessionStore,
    // Declared last: released only after `close` has dropped the schema.
    _fence: CheckpointKeyFence,
}

impl TestDb {
    async fn new() -> Self {
        Self::with_pool_max(3).await
    }

    async fn with_pool_max(pool_max: u32) -> Self {
        let fence = CheckpointKeyFence::Shared(CHECKPOINT_KEY_FENCE.clone().read_owned().await);
        Self::create(pool_max, fence).await
    }

    /// For a test that takes `gateway:{GUILD}:0` itself; see [`CHECKPOINT_KEY_FENCE`].
    async fn exclusive() -> Self {
        Self::exclusive_with_pool_max(3).await
    }

    async fn exclusive_with_pool_max(pool_max: u32) -> Self {
        let fence = CheckpointKeyFence::Exclusive(CHECKPOINT_KEY_FENCE.clone().write_owned().await);
        Self::create(pool_max, fence).await
    }

    async fn create(pool_max: u32, fence: CheckpointKeyFence) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let options = database_guard::test_options();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .expect("agent test database");
        let schema = format!(
            "gateway_test_{}_{}_{}",
            std::process::id(),
            two_bot_core::funnel::now_millis_for_test(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        // Identifiers contain only this fixed prefix and generated numeric IDs.
        // Source: https://docs.rs/sqlx/0.9.0/sqlx/struct.AssertSqlSafe.html
        assert!(schema
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .expect("create isolated schema");
        let pool = PgPoolOptions::new()
            .max_connections(pool_max)
            .connect_with(options.options([("search_path", schema.clone())]))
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
            schema,
            store,
            _fence: fence,
        }
    }

    async fn independent_pool(&self, pool_max: u32) -> PgPool {
        PgPoolOptions::new()
            .max_connections(pool_max)
            .connect_with(
                database_guard::test_options().options([("search_path", self.schema.clone())]),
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
#[ignore = "requires the explicit agent-testdb/CI test URL"]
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
    // Same-session sequence regression is ignored; a fresh session may reset.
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
#[ignore = "requires the explicit agent-testdb/CI test URL"]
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
                                // Wait for Twilight's normal-close response before
                                // accepting its IDENTIFY reconnect.
                                while let Some(Ok(message)) = ws.next().await {
                                    if message.is_close() {
                                        break;
                                    }
                                }
                                break;
                            }
                            if resume {
                                // Same dispatch replayed after restart: its original
                                // generated timestamp is unavailable to the new process.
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

/// Fence wait for tests whose later dispatches commit back-to-back with the
/// awaited one: a 10 ms poller can miss an exact sequence when the worker
/// commits the next dispatch microseconds later, so waiting for at least the
/// sequence asserts the cursor fenced past it without the skip race.
async fn wait_sequence_at_least(store: &GatewaySessionStore, sequence: u64) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if store
                .load()
                .await
                .expect("load")
                .is_some_and(|saved| saved.sequence >= sequence)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("checkpoint deadline");
}

// A visible checkpoint precedes the runner's in-memory readiness update.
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

#[tokio::test(start_paused = true)]
#[should_panic(expected = "gateway connected deadline")]
async fn readiness_wait_has_a_bounded_deadline() {
    wait_connected(&RwLock::new(GatewayState::Armed)).await;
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
                            // Hold opcode 7 until the test has checked the endpoint.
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
                        // Checked before opcode 7 is released, so a regression
                        // fails here and never dials a remote host.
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
#[ignore = "requires the explicit agent-testdb/CI test URL"]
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
    assert_eq!(*state.read().await, GatewayState::Connected);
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

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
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
    // Hold every connection so the real ping waits in pool acquisition.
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
#[ignore = "requires the explicit agent-testdb/CI test URL"]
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
    let foreign_voice: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE guild_id = '3333'")
            .fetch_one(&db.pool)
            .await
            .expect("foreign guild rows");
    assert_eq!(foreign_voice, 0);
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

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn gateway_resume_after_restart_has_no_duplicate_funnel_rows_and_is_ready() {
    let db = TestDb::new().await;
    let mut first = MockGateway::new(false, false).await;
    let (runner, _) = spawn_runner(&db, &first.url).await;
    let auth = first.authentication().await;
    assert_eq!(auth["op"], 2);
    wait_sequence(&db.store, 2).await;
    assert_eq!(db.count().await, 1);
    runner.abort();
    let _ = runner.await;
    first.task.abort();
    // New pipeline and shard represent a new Container process. Repoint the
    // mock-only URL because each local listener receives a new ephemeral port.
    let mut second = MockGateway::new(false, true).await;
    let mut saved = db.store.load().await.expect("load").expect("session");
    // Preserve seq but update only the mock endpoint, not through commit_dispatch.
    saved.resume_url = second.url.clone();
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
        .bind(&saved.resume_url)
        .execute(&db.pool)
        .await
        .expect("mock URL");
    let capture = crate::logging::Capture::default();
    let subscriber = tracing::Dispatch::new(crate::logging::capture_subscriber(capture.clone()));
    let run = tracing::dispatcher::with_default(&subscriber, crate::logging::run_span);
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let (runner, state) = spawn_runner_until_shutdown(&db, "ws://127.0.0.1:1", None, async move {
        shutdown.await.unwrap();
    })
    .instrument(run)
    .with_subscriber(subscriber)
    .await;
    let auth = second.authentication().await;
    assert_eq!(auth["op"], 6);
    assert_eq!(auth["d"]["seq"], 2);
    assert_eq!(auth["d"]["session_id"], "fresh-session");
    wait_sequence(&db.store, 3).await;
    assert_eq!(db.count().await, 1);
    wait_connected(&state).await;
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), runner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let lines = capture.lines();
    let event = |name| lines.iter().find(|line| line["msg"] == name).unwrap();
    let open = event("gateway_deploy_open");
    let replay = event("gateway_deploy_replay");
    let departed = event("gateway_socket_dropped");
    assert!(open["run_id"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(replay["run_id"], open["run_id"]);
    assert_eq!(departed["run_id"], open["run_id"]);
    assert_eq!(replay["session_digest"], departed["session_digest"]);
    assert_eq!(replay["offered_sequence"], 2);
    assert_eq!(replay["resumed_sequence"], 3);
    assert_eq!(replay["replayed_events"], 0);
    assert_eq!(replay["sequence_gaps"], 0);
    assert_eq!(departed["last_received_sequence"], 3);
    second.task.abort();
    db.close().await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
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
