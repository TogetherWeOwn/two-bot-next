#![cfg(test)]
//! Regression coverage for queued defers, accepted-work drain and RESUMED sync.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use two_bot_core::{ClassifierConfig, InteractionRouter, RouterGates};
use two_bot_discord::{interactions::InteractionRuntime, ActionExecutor};

use crate::discord_test_common::{MockRest, ScriptedResponse};

const EVENT: &str = "1546451670500642999";

fn assert_saved_reply(body: &[u8], expected: &str) {
    let reply: Value = serde_json::from_slice(body).expect("deferred reply JSON");
    assert_eq!(reply["allowed_mentions"]["parse"], json!([]));
    assert_eq!(reply["allowed_mentions"]["users"], json!([]));
    assert_eq!(reply["allowed_mentions"]["roles"], json!([]));
    let content = reply["content"].as_str().expect("reply content");
    if content.is_empty() {
        let embed = two_bot_discord::brand::ephemeral_reply_embed(
            two_bot_discord::brand::EmbedKind::Ok,
            "Events",
            expected.to_owned(),
        );
        assert_eq!(reply["embeds"], json!([embed]));
    } else {
        assert_eq!(content, expected);
        assert!(reply["embeds"].is_null(), "text reply has no embeds");
    }
}

pub(super) fn interaction(sequence: u64, status: &str) -> Value {
    json!({"op":0,"s":sequence,"t":"INTERACTION_CREATE","d":{
        "application_id":"1111", "attachment_size_limit":10485760, "authorizing_integration_owners":{"0":GUILD},
        "id":sequence.to_string(), "token":format!("mock-rsvp-{sequence}"),
        "type":2, "version":1, "guild_id":GUILD,
        "member":{"permissions":"0", "roles":[], "deaf":false, "mute":false,
            "flags":0, "user":{"id":"77", "username":"human", "discriminator":"0"}},
        "data":{"id":"4444", "name":"rsvp", "type":1, "options":[
            {"name":"event-id", "type":3, "value":EVENT},
            {"name":"status", "type":3, "value":status}
        ]}
    }})
}

fn gates() -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD.parse().unwrap()),
        announcements: true,
        scorecard: true,
        automations: true,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

fn runtime(db: &TestDb, rest: &MockRest) -> Arc<InteractionRuntime> {
    Arc::new(InteractionRuntime::with_router(
        InteractionRouter::new(gates()),
        db.pool.clone(),
        ActionExecutor::with_proxy(TOKEN.into(), Some(rest.origin())).unwrap(),
        0,
        ClassifierConfig::default(),
    ))
}

async fn spawn(db: &TestDb, url: &str, rest: &MockRest) -> JoinHandle<Result<(), sqlx::Error>> {
    spawn_with_shutdown(db, url, rest, None, false).await
}

async fn spawn_with_shutdown(
    db: &TestDb,
    url: &str,
    rest: &MockRest,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    event_tools: bool,
) -> JoinHandle<Result<(), sqlx::Error>> {
    ensure_crypto_provider();
    let saved = load_boot_session(&db.store).await.unwrap();
    let shard =
        crate::gateway::build_shard(TOKEN.into(), Intents::empty(), saved.as_ref(), Some(url));
    let router = crate::command_runtime::router_with_commands(gates());
    if event_tools {
        router.enable_event_tools();
    }
    tokio::spawn(run_shard(
        shard,
        Arc::new(build_pipeline(db.store.milestones().await.unwrap(), None)),
        Arc::new(RwLock::new(GatewayState::Armed)),
        db.store.clone(),
        Some(runtime(db, rest)),
        None,
        Some(crate::command_runtime::CommandRuntime::new(
            db.pool.clone(),
            ActionExecutor::with_proxy(TOKEN.into(), Some(rest.origin())).unwrap(),
            router,
            GUILD.parse().unwrap(),
            true,
        )),
        None,
        None,
        async move {
            match shutdown {
                Some(receiver) => crate::server::shutdown_requested(receiver).await,
                None => std::future::pending().await,
            }
        },
    ))
}

pub(super) async fn connect(
    db: &TestDb,
    rest: &MockRest,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    tokio_websockets::WebSocketStream<tokio::net::TcpStream>,
) {
    connect_with_shutdown(db, rest, None).await
}

pub(super) async fn connect_with_shutdown(
    db: &TestDb,
    rest: &MockRest,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    tokio_websockets::WebSocketStream<tokio::net::TcpStream>,
) {
    connect_with_shutdown_and_heartbeat(db, rest, shutdown, 45_000).await
}

/// A long drain test must not mistake an unserviced mock heartbeat for a
/// product failure. Ordinary fixtures retain their original HELLO interval.
pub(super) async fn connect_with_shutdown_and_heartbeat(
    db: &TestDb,
    rest: &MockRest,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    heartbeat_interval: u64,
) -> (
    JoinHandle<Result<(), sqlx::Error>>,
    tokio_websockets::WebSocketStream<tokio::net::TcpStream>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let runner = spawn_with_shutdown(db, &url, rest, shutdown, false).await;
    let (socket, _) = listener.accept().await.unwrap();
    let (_, mut ws) = ServerBuilder::new().accept(socket).await.unwrap();
    ws.send(Message::text(
        json!({"op":10,"d":{"heartbeat_interval":heartbeat_interval}}).to_string(),
    ))
    .await
    .unwrap();
    // Accept IDENTIFY, answering any jittered initial heartbeat.
    loop {
        let message = ws.next().await.unwrap().unwrap();
        if !message.is_text() {
            continue;
        }
        let packet: Value = serde_json::from_str(message.as_text().unwrap()).unwrap();
        if packet["op"] == 2 {
            break;
        }
        if packet["op"] == 1 {
            ws.send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                .await
                .unwrap();
        }
    }
    ws.send(Message::text(ready(&url, "rsvp-session").to_string()))
        .await
        .unwrap();
    wait_sequence(&db.store, 1).await;
    (runner, ws)
}

/// Route-aware mock that holds the send lane on the first live-event read: the
/// delayed response keeps the request in flight, so the shared single-flight
/// lane stays occupied until the hold elapses. Sets `seen` the moment the held
/// read arrives, so the test can send the next command into certain occupancy.
/// Later reads pass through immediately.
pub(super) async fn lane_holding_rest(seen: Arc<AtomicBool>, hold: Duration) -> MockRest {
    let held = Arc::new(AtomicBool::new(false));
    MockRest::with_responder(move |request| {
        // RA-01 live-membership gate precedes the live-event read: echo the
        // requested user so the gate sees a current member and reaches the
        // scheduled-events hold below.
        if request.method == "GET" && request.path.contains("/members/") {
            let user = request.path.rsplit('/').next().unwrap_or("77");
            let user = user.split('?').next().unwrap_or("77");
            return ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}));
        }
        if request.method == "GET" && request.path.contains("scheduled-events") {
            seen.store(true, Ordering::Release);
            if !held.swap(true, Ordering::AcqRel) {
                return ScriptedResponse::json(
                    200,
                    json!({"id":EVENT,"guild_id":GUILD,"status":1}),
                )
                .delayed(hold);
            }
            return ScriptedResponse::json(200, json!({"id":EVENT,"guild_id":GUILD,"status":1}));
        }
        if request.method == "GET" {
            // RA-01 live-membership gate echoes the looked-up user id back
            // inside `user.id`: answer member reads with that shape so fenced
            // commands pass. Every other GET (boot application id, guild
            // reads) keeps the legacy bare-id body its consumer parses.
            if request.path.contains("/members/") {
                let user = request.path.rsplit('/').next().unwrap_or_default();
                return ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}));
            }
            return ScriptedResponse::json(200, json!({"id":"1111"}));
        }
        if request.method == "PUT" {
            return ScriptedResponse::status(200);
        }
        if request.path.ends_with("/callback") {
            return ScriptedResponse::status(204);
        }
        // Deferred original edits require ID-bearing 200 receipts.
        ScriptedResponse::json(200, json!({"id":"99"}))
    })
    .await
}

async fn wait_requests(rest: &MockRest, count: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while rest.requests().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("REST request deadline");
}

#[derive(Clone, Copy)]
enum CheckpointFailure {
    Rejected,
    #[allow(dead_code)]
    Timeout,
}

/// Read one counter series from the process-global metrics exposition.
/// Global counters are monotonic and shared with parallel tests, so callers
/// assert `after >= before + expected`, never an exact value.
pub(super) fn global_series(prefix: &str) -> u64 {
    two_bot_core::metrics::global()
        .render(None)
        .lines()
        .filter(|line| line.starts_with(prefix))
        .map(|line| {
            line.rsplit_once(' ')
                .unwrap_or_else(|| panic!("bad sample: {line}"))
                .1
                .parse::<u64>()
                .unwrap_or_else(|_| panic!("bad sample: {line}"))
        })
        .sum()
}

async fn queued_commands(
    slow_database: bool,
    checkpoint_failure: Option<CheckpointFailure>,
    graceful_shutdown: bool,
    overflow: bool,
) {
    let db = TestDb::new().await;
    let mut lock = if slow_database {
        let mut tx = db.pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE event_rsvps IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .unwrap();
        Some(tx)
    } else {
        None
    };
    // Route-aware responder: the first live-event read is held (or instant
    // for the slow-database case) while later reads pass through, and
    // membership reads echo the RA-01 `user.id` evidence. A strict FIFO
    // script cannot survive the concurrent defer/execute interleave, so the
    // exact per-RSVP call sequence is pinned in the discord runtime tests
    // instead; here only arrival order and timing are asserted.
    let rest = lane_holding_rest(
        Arc::new(AtomicBool::new(false)),
        if slow_database {
            Duration::ZERO
        } else {
            Duration::from_millis(3200)
        },
    )
    .await;
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let (runner, mut ws) = connect_with_shutdown(&db, &rest, Some(receiver)).await;
    ws.send(Message::text(interaction(2, "going").to_string()))
        .await
        .unwrap();
    wait_requests(&rest, 5).await; // First defer, membership, and live-event read are underway.
    let delivered = tokio::time::Instant::now();
    ws.send(Message::text(interaction(3, "interested").to_string()))
        .await
        .unwrap();
    // Overflow is fatal under the shared dispatcher. Error/shutdown cases stay
    // below capacity so their original cause, not overflow, controls the drain.
    // The graceful case sends only the two commands: both dispatches are already
    // funneled before shutdown, so the drain must commit both deterministically.
    let last = if overflow {
        68
    } else if graceful_shutdown {
        3
    } else {
        6
    };
    for sequence in 4..=last {
        ws.send(Message::text(leave(sequence).to_string()))
            .await
            .unwrap();
    }
    wait_requests(&rest, 6).await;
    let requests = rest.requests();
    // Six arrivals regardless of interleave: boot application id, registry
    // PUT, first defer, pre-write membership/event reads, and the second
    // command's defer. The defer travels the unpaced interaction lane while
    // the second paced read waits out the 110 ms lane gap, so the defer is
    // usually recorded before the held event read: filter by token suffix
    // instead of pinning the arrival index.
    let defer: Vec<_> = requests
        .iter()
        .filter(|request| {
            request
                .path
                .ends_with("/interactions/3/mock-rsvp-3/callback")
        })
        .collect();
    assert_eq!(defer.len(), 1, "one prompt defer for the queued command");
    assert!(defer[0].received_at.duration_since(delivered) < Duration::from_secs(3));
    assert_eq!(
        serde_json::from_slice::<Value>(&defer[0].body).unwrap()["type"],
        5
    );
    assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM announcements_audit_log")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    if graceful_shutdown {
        shutdown.send_replace(true);
    }
    // Pin the counter wiring, not just the error text: a forced checkpoint
    // failure must bump the `commit` series. Both fixtures fail the durable
    // store write through the `apply_dispatch` Err arm, and the worker stops
    // at the first failure, so this run contributes exactly one increment.
    // The series is global and monotonic, hence the lower-bound assertion.
    let commit_series = "two_bot_gateway_checkpoint_failures_total{stage=\"commit\"} ";
    let commit_before = global_series(commit_series);
    match checkpoint_failure {
        Some(CheckpointFailure::Rejected) => {
            sqlx::raw_sql(
                "CREATE FUNCTION reject_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'fixture checkpoint failure'; END; $$;
                 CREATE TRIGGER reject_checkpoint BEFORE INSERT OR UPDATE ON gateway_sessions
                 FOR EACH ROW EXECUTE FUNCTION reject_checkpoint();",
            )
            .execute(&db.pool)
            .await
            .unwrap();
        }
        Some(CheckpointFailure::Timeout) => {
            let mut tx = db.pool.begin().await.unwrap();
            sqlx::query("LOCK TABLE gateway_sessions IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *tx)
                .await
                .unwrap();
            lock = Some(tx);
        }
        None => {}
    }
    if slow_database {
        // Exceed the shared dispatch I/O deadline while an accepted SQL write
        // is pending. The runner may fail, but must drain both accepted replies.
        tokio::time::sleep(Duration::from_millis(30100)).await;
        lock.take().unwrap().rollback().await.unwrap();
    }
    let runner = if let Some(failure) = checkpoint_failure {
        // The runner must finish both accepted commands, then return the original
        // checkpoint error. It may not checkpoint later funnel packets.
        let error = tokio::time::timeout(Duration::from_secs(15), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        let message = match failure {
            CheckpointFailure::Rejected => "fixture checkpoint failure",
            CheckpointFailure::Timeout => "checkpoint deadline exceeded",
        };
        assert!(error.to_string().contains(message));
        if let Some(tx) = lock.take() {
            tx.rollback().await.unwrap();
        }
        assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 1);
        assert_eq!(db.count().await, 0);
        assert!(
            global_series(commit_series) > commit_before,
            "a forced checkpoint failure must bump the `commit` counter"
        );
        None
    } else if graceful_shutdown {
        tokio::time::timeout(Duration::from_secs(15), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // The in-flight command commits and already-funneled accepted commands
        // drain through cooperative shutdown; only a fatal worker error stops
        // the writer from admitting buffered funnel work.
        assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 3);
        assert_eq!(db.count().await, 0);
        None
    } else if overflow {
        let error = tokio::time::timeout(Duration::from_secs(15), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        let expected = if slow_database {
            "dispatch I/O deadline exceeded"
        } else {
            "dispatch backlog full"
        };
        assert!(error.to_string().contains(expected), "{error}");
        if slow_database {
            assert_eq!(db.count().await, 0);
        } else {
            // Fatal backlog drain commits queued funnel work before returning:
            // leaves received before overflow are processed, so the events
            // table holds their collapsed same-member rows instead of zero.
            // The I/O-deadline sibling above still expects zero (no drain).
            assert!(db.count().await > 0);
        }
        None
    } else {
        wait_sequence(&db.store, 6).await;
        Some(runner)
    };
    let status: String = sqlx::query_scalar("SELECT status FROM event_rsvps")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(status, "interested"); // Effects remained in gateway dispatch order.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM announcements_audit_log")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        2
    );
    let requests = rest.requests();
    // Fourteen: boot application id + registry PUT, then per RSVP one defer,
    // pre-write membership/event reads, fence membership/event re-reads and
    // the completion edit. Completes serialize in dispatch order, so filter
    // the edits by token instead of pinning positions.
    assert_eq!(requests.len(), 14);
    for (token, content) in [
        ("mock-rsvp-2", "RSVP saved: going."),
        (
            "mock-rsvp-3",
            "RSVP saved: interested (changed from going).",
        ),
    ] {
        let edits: Vec<_> = requests
            .iter()
            .filter(|request| request.method == "PATCH" && request.path.contains(token))
            .collect();
        assert_eq!(edits.len(), 1, "one completion edit for {token}");
        assert_saved_reply(&edits[0].body, content);
    }
    if let Some(runner) = runner {
        // Replayed committed dispatches must not send duplicate callbacks or effects.
        ws.send(Message::text(interaction(3, "going").to_string()))
            .await
            .unwrap();
        ws.send(Message::text(leave(7).to_string())).await.unwrap();
        wait_sequence(&db.store, 7).await;
        assert_eq!(rest.requests().len(), 14);
        shutdown.send_replace(true);
        runner.await.unwrap().unwrap();
    }
    drop(ws);
    rest.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn queued_rsvp_is_deferred_within_three_seconds_and_drains_on_overflow() {
    queued_commands(false, None, false, true).await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn acknowledged_queue_drains_before_checkpoint_error_returns() {
    queued_commands(false, Some(CheckpointFailure::Rejected), false, false).await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn acknowledged_queue_drains_before_graceful_shutdown_returns() {
    queued_commands(false, None, true, false).await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn sticky_and_feed_are_deferred_at_receipt_while_rsvp_is_pending() {
    let db = TestDb::new().await;
    // Route-aware responder: the first live-event read is held 3.2 s while
    // later reads pass through, membership reads echo the RA-01 `user.id`
    // evidence, and callbacks/edits get wire-correct receipts regardless of
    // the sticky/feed defer interleave.
    let rest = lane_holding_rest(
        Arc::new(AtomicBool::new(false)),
        Duration::from_millis(3200),
    )
    .await;
    let (runner, mut ws) = connect(&db, &rest).await;
    ws.send(Message::text(interaction(2, "going").to_string()))
        .await
        .unwrap();
    wait_requests(&rest, 5).await;
    let delivered = tokio::time::Instant::now();
    let commands: Vec<_> = [(3, "sticky"), (4, "feed-remove")]
        .into_iter()
        .map(|(sequence, name)| {
            let mut packet = interaction(sequence, "going");
            packet["d"]["member"]["permissions"] = json!("32");
            packet["d"]["data"]["name"] = json!(name);
            packet["d"]["data"]["options"] = json!([]);
            packet
        })
        .collect();
    // These validation replies need no store mutation, but still use the same
    // defer/edit envelope as real sticky/feed effects. No channel is supplied.
    for command in &commands {
        ws.send(Message::text(command.to_string())).await.unwrap();
    }
    // Nine: boot application id + registry PUT, defer + pre-write
    // membership/event reads, then both validation defers with edits.
    wait_requests(&rest, 9).await;
    let requests = rest.requests();
    for sequence in [3, 4] {
        let suffix = format!("/interactions/{sequence}/mock-rsvp-{sequence}/callback");
        let callbacks: Vec<_> = requests
            .iter()
            .filter(|request| request.path.ends_with(&suffix))
            .collect();
        assert_eq!(callbacks.len(), 1);
        assert!(callbacks[0].received_at.duration_since(delivered) < Duration::from_secs(3));
        let body: Value = serde_json::from_slice(&callbacks[0].body).unwrap();
        assert_eq!(body["type"], 5);
        assert_eq!(body["data"]["flags"], 64);
        let suffix = format!("/webhooks/1111/mock-rsvp-{sequence}/messages/@original");
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == "PATCH" && request.path.ends_with(&suffix))
                .count(),
            1
        );
    }
    assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 1);
    ws.send(Message::text(leave(5).to_string())).await.unwrap();
    wait_sequence(&db.store, 5).await;
    // Twelve: boot application id + registry PUT, defer, pre-write
    // membership/event reads, both validation defers with edits, then the
    // fence re-reads and completion edit. No second dispatch at consumption.
    assert_eq!(rest.requests().len(), 12); // No second dispatch at queue consumption.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM announcements_audit_log")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        1
    );
    for command in &commands {
        ws.send(Message::text(command.to_string())).await.unwrap();
    }
    ws.send(Message::text(leave(6).to_string())).await.unwrap();
    wait_sequence(&db.store, 6).await;
    assert_eq!(rest.requests().len(), 12);
    runner.abort();
    let _ = runner.await;
    drop(ws);
    rest.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn invalid_application_identity_prevents_registry_and_gateway_startup() {
    let db = TestDb::new().await;
    for response in [
        ScriptedResponse::status(403),
        ScriptedResponse::status(200),
        ScriptedResponse::json(200, json!({"id":"0"})),
        ScriptedResponse::json(200, json!({"id":"not-an-id"})),
    ] {
        let rest = MockRest::start(vec![response], ScriptedResponse::status(500)).await;
        let runner = spawn(&db, "ws://127.0.0.1:1", &rest).await;
        assert!(tokio::time::timeout(Duration::from_secs(10), runner)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        let requests = rest.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert!(db.store.load().await.unwrap().is_none());
        rest.shutdown().await;
    }
    db.close().await;
}
