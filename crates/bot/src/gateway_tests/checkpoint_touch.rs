//! Heartbeat refresh of a quiet guild's checkpoint (`docs/gateway-recovery.md`
//! item 2). Production deploys on 2026-12-01 both IDENTIFYed fresh: no dispatch
//! had committed for 15 minutes (presence updates skip the commit), so the boot
//! policy discarded a session that heartbeats had kept alive. A heartbeat ACK on
//! a connection Discord accepted now refreshes the durable checkpoint age.
use super::*;
use two_bot_core::gateway_session::{boot_action, BootAction, CHECKPOINT_TOUCH_AFTER_MS};

const QUIET_SESSION: &str = "quiet-session";
const ACK: &str = "{\"op\":11,\"d\":null}";

/// Accept one connection and take its RESUME. Answer it with an ACK before
/// any dispatch (unconfirmed connection), then, once `go` fires, replay the
/// last committed dispatch (a duplicate, so nothing commits), send `then`,
/// wait for `gate` (when given), then ACK again. Send any later frames after
/// their own gate opens.
async fn quiet_gateway(
    go: tokio::sync::oneshot::Receiver<()>,
    then: Vec<Value>,
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
    after: Option<(tokio::sync::oneshot::Receiver<()>, Vec<Value>)>,
) -> (String, mpsc::Receiver<Value>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock listen");
    let url = format!("ws://{}", listener.local_addr().expect("address"));
    let (sender, auth) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        let mut go = Some(go);
        let mut gate = gate;
        let mut after = after;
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
            let packet: Value = match message.as_text() {
                Some(text) => serde_json::from_str(text).expect("packet"),
                None => continue,
            };
            if packet["op"] == 6 {
                ws.send(Message::text(ACK.to_owned()))
                    .await
                    .expect("pre-auth ack");
                sender.send(packet).await.expect("auth capture");
                go.take().expect("one resume").await.expect("go");
                ws.send(Message::text(
                    json!({"op":0,"s":42,"t":"GUILD_UPDATE","d":{}}).to_string(),
                ))
                .await
                .expect("replayed dispatch");
                for frame in &then {
                    ws.send(Message::text(frame.to_string()))
                        .await
                        .expect("live dispatch");
                }
                if let Some(gate) = gate.take() {
                    gate.await.expect("gate");
                }
                ws.send(Message::text(ACK.to_owned()))
                    .await
                    .expect("confirmed ack");
                if let Some((gate, frames)) = after.take() {
                    gate.await.expect("later frame gate");
                    for frame in frames {
                        ws.send(Message::text(frame.to_string()))
                            .await
                            .expect("later frame");
                    }
                }
            }
        }
    });
    (url, auth, task)
}

fn later() -> std::time::Instant {
    std::time::Instant::now() + Duration::from_secs(10)
}

fn aged(session_id: &str, seq: u64, url: &str, age_ms: i64) -> GatewaySession {
    GatewaySession {
        updated_at_ms: two_bot_core::funnel::now_millis_for_test() - age_ms,
        ..checkpoint(session_id, seq, url)
    }
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn touch_moves_only_the_same_session_forward() {
    let db = TestDb::new().await;
    let saved = aged(QUIET_SESSION, 42, RESUME_URL, 10 * 60 * 1000);
    db.store
        .commit_dispatch(&saved, FunnelBatch::default())
        .await
        .expect("seed");
    let stamped = db.store.load().await.unwrap().unwrap().updated_at_ms;
    let now = two_bot_core::funnel::now_millis_for_test();

    let variant = |session_id: &str, sequence, updated_at_ms| GatewaySession {
        session_id: session_id.into(),
        sequence,
        updated_at_ms,
        ..saved.clone()
    };
    for (label, refused) in [
        ("other session", variant("other", 42, now)),
        ("durable sequence ahead", variant(QUIET_SESSION, 41, now)),
        ("backwards stamp", variant(QUIET_SESSION, 42, stamped - 1)),
    ] {
        let moved = db.store.touch(&refused, later()).await.expect(label);
        assert!(!moved, "{label}");
        let row = db.store.load().await.unwrap().unwrap();
        assert_eq!((row.sequence, row.updated_at_ms), (42, stamped), "{label}");
    }

    // Reception may lead the durable row (presence updates skip the commit):
    // the row still refreshes and keeps its own committed sequence.
    let leading = variant(QUIET_SESSION, 43, now);
    assert!(db.store.touch(&leading, later()).await.expect("touch"));
    let row = db.store.load().await.unwrap().unwrap();
    assert_eq!(row.session_id, QUIET_SESSION);
    assert_eq!(row.sequence, 42, "a refresh never moves the sequence");
    assert_eq!(row.resume_url, RESUME_URL);
    assert_eq!(row.updated_at_ms, now);

    // A cleared checkpoint stays cleared: the refresh never recreates it.
    db.store.clear().await.expect("clear");
    let moved = db.store.touch(&leading, later()).await;
    assert!(!moved.expect("after clear"));
    assert!(db.store.load().await.unwrap().is_none());
    db.close().await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_blocked_or_late_refresh_never_commits() {
    let db = TestDb::new().await;
    let saved = aged(QUIET_SESSION, 42, RESUME_URL, 10 * 60 * 1000);
    db.store
        .commit_dispatch(&saved, FunnelBatch::default())
        .await
        .expect("seed");
    let stamped = db.store.load().await.unwrap().unwrap().updated_at_ms;
    let live = GatewaySession {
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
        ..saved
    };
    // The deadline has passed by the time the UPDATE answers: no COMMIT.
    let late = db.store.touch(&live, std::time::Instant::now()).await;
    assert!(late.is_err(), "a refresh past its deadline must not commit");
    // A writer holds the row: the server-side lock timeout ends the refresh
    // (it can never wait out the writer's checkpoint deadline) and nothing lands.
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM gateway_sessions FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let held = tokio::time::timeout(Duration::from_secs(5), db.store.touch(&live, later()));
    assert!(held.await.expect("server-side bound").is_err());
    blocker.rollback().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let row = db.store.load().await.unwrap().unwrap();
    assert_eq!(row.updated_at_ms, stamped, "no refresh may commit late");
    db.close().await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn only_a_confirmed_connection_refreshes_a_quiet_checkpoint() {
    let db = TestDb::new().await;
    let (go, wait) = tokio::sync::oneshot::channel();
    let (url, mut auth, mock) = quiet_gateway(wait, Vec::new(), None, None).await;
    // Old enough to need a refresh, young enough that this boot RESUMEs it.
    let age = CHECKPOINT_TOUCH_AFTER_MS + 60_000;
    db.store
        .commit_dispatch(&aged(QUIET_SESSION, 42, &url, age), FunnelBatch::default())
        .await
        .expect("seed");
    let stamped = db.store.load().await.unwrap().unwrap().updated_at_ms;
    let (runner, _) = spawn_runner(&db, &url).await;
    let resume = tokio::time::timeout(Duration::from_secs(20), auth.recv())
        .await
        .expect("auth deadline")
        .expect("auth");
    assert_eq!(resume["op"], 6, "a fresh-enough checkpoint must RESUME");
    assert_eq!(resume["d"]["session_id"], QUIET_SESSION);

    // An ACK before Discord accepted the RESUME proves nothing about the
    // session, so it must not extend the checkpoint.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let row = db.store.load().await.unwrap().expect("checkpoint kept");
    assert_eq!(row.updated_at_ms, stamped, "pre-auth ACK must not refresh");

    // Only a stamp taken after the confirming dispatch counts, so a late
    // write from the pre-auth ACK cannot pass for the confirmed refresh.
    let confirmed_from = two_bot_core::funnel::now_millis_for_test();
    go.send(()).expect("mock waiting");
    let refreshed = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let row = db.store.load().await.unwrap().expect("checkpoint kept");
            assert!(
                row.updated_at_ms == stamped || row.updated_at_ms >= confirmed_from,
                "pre-auth ACK refreshed the checkpoint"
            );
            if row.updated_at_ms >= confirmed_from {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an ACK on the confirmed connection must refresh the checkpoint");
    assert_eq!(refreshed.session_id, QUIET_SESSION);
    assert_eq!(
        refreshed.sequence, 42,
        "the replay was a duplicate, so no sequence moved"
    );

    // The restart that used to discard this session now RESUMEs it.
    let production = GatewaySession {
        resume_url: RESUME_URL.into(),
        ..refreshed.clone()
    };
    let restart = refreshed.updated_at_ms + SESSION_MAX_AGE_MS - 1;
    assert_eq!(boot_action(Some(&production), restart), BootAction::Resume);

    runner.abort();
    let _ = runner.await;
    mock.abort();
    db.close().await;
}

/// The durable sequence holds `sequence` for every poll across a window that
/// comfortably covers the writer draining frames already sent.
async fn stays_at(store: &GatewaySessionStore, sequence: u64, why: &str) {
    let until = tokio::time::Instant::now() + Duration::from_millis(1500);
    while tokio::time::Instant::now() < until {
        let row = store.load().await.unwrap().expect("checkpoint kept");
        assert_eq!(row.sequence, sequence, "{why}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn presence(sequence: u64) -> Value {
    json!({"op":0,"s":sequence,"t":"PRESENCE_UPDATE","d":{
        "user": {"id": "42"},
        "guild_id": "22",
        "status": "online",
        "activities": [],
        "client_status": {"desktop": "online"}
    }})
}

/// Presence updates skip the per-dispatch commit, so in a quiet guild the
/// committed sequence trailed the live session for minutes and Discord
/// refused every production cold RESUME with op 9. The heartbeat ACK after
/// them commits the cursor through the ordered writer.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_heartbeat_ack_commits_the_cursor_past_skipped_presence_updates() {
    if let Some(report) = std::env::var_os("TWO_GATEWAY_HEARTBEAT_REPORT") {
        measure_heartbeat_replay(std::path::Path::new(&report)).await;
        return;
    }
    let db = TestDb::new().await;
    replay_heartbeat_advances(&db.store, &db.store, false).await;
    db.close().await;
}

async fn measure_heartbeat_replay(output: &std::path::Path) {
    use two_bot_testsupport::{
        pipeline_integrity::{add_observer, completed_statement_profile},
        TestDatabase,
    };

    let test_url =
        std::env::var("TWO_TEST_DATABASE_URL").expect("disposable benchmark database URL");
    let db = TestDatabase::create_with_max_connections(
        &test_url,
        &sqlx::migrate!("../cutover/migrations"),
        1,
    )
    .await
    .expect("disposable gateway replay database");
    let (db, observer) = add_observer(&test_url, db)
        .await
        .expect("benchmark observer");
    let connect_pool = |log_duration| {
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(
                db.pool()
                    .connect_options()
                    .as_ref()
                    .clone()
                    .options([("log_min_duration_statement", log_duration)]),
            )
    };
    // Log the measured writer and refresh connections even when the disposable
    // server defaults to unlogged sessions. Keep reader polls out of the count.
    let writer = connect_pool("0").await.expect("logged checkpoint writer");
    let refresh = connect_pool("0").await.expect("logged checkpoint refresh");
    let reader = connect_pool("-1")
        .await
        .expect("unlogged checkpoint reader");
    let reader_logging: String = sqlx::query_scalar("SHOW log_min_duration_statement")
        .fetch_one(&reader)
        .await
        .expect("read checkpoint observer logging mode");
    assert_eq!(reader_logging, "-1", "checkpoint polls must be unlogged");
    let writer_store = GatewaySessionStore::new(writer.clone(), GUILD.to_owned(), 0)
        .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
            Some("ws://127.0.0.1:1"),
        ))
        .with_refresh_pool(refresh.clone());
    let reader_store = GatewaySessionStore::new(reader.clone(), GUILD.to_owned(), 0);

    replay_heartbeat_advances(&writer_store, &reader_store, true).await;
    reader.close().await;
    refresh.close().await;
    writer.close().await;
    let profile = completed_statement_profile(observer.pool(), db.name()).await;
    db.close().await.expect("drop gateway replay database");
    observer.close().await.expect("drop benchmark observer");

    let profile = profile.expect("completed gateway SQL evidence");
    let exchanges = profile.values().sum::<i64>();
    let report = json!({
        "schema_version": 1,
        "workload": "presence-and-heartbeat",
        "observed_dispatches": {"GUILD_UPDATE": 1, "PRESENCE_UPDATE": 3},
        "observed_dispatch_count": 4,
        "observed_heartbeat_acks": 2,
        "cursor_advances": 1,
        "completed_sql_exchanges": exchanges,
        "sql_exchanges_per_dispatch": exchanges as f64 / 4.0,
        "server_statement_profile": profile
    });
    let file = std::fs::File::create_new(output).expect("create heartbeat replay report");
    serde_json::to_writer_pretty(file, &report).expect("write heartbeat replay report");
}

async fn replay_heartbeat_advances(
    writer: &GatewaySessionStore,
    reader: &GatewaySessionStore,
    record_exchanges: bool,
) {
    let (go, wait) = tokio::sync::oneshot::channel();
    let (ack_go, ack_wait) = tokio::sync::oneshot::channel();
    let (next_ack, next_ack_wait) = tokio::sync::oneshot::channel();
    let (url, mut auth, mock) = quiet_gateway(
        wait,
        vec![presence(43), presence(44)],
        Some(ack_wait),
        Some((
            next_ack_wait,
            vec![presence(45), serde_json::from_str(ACK).expect("ack")],
        )),
    )
    .await;
    writer
        .commit_dispatch(
            &aged(QUIET_SESSION, 42, &url, CHECKPOINT_TOUCH_AFTER_MS + 60_000),
            FunnelBatch::default(),
        )
        .await
        .expect("seed");
    let (runner, _) =
        spawn_runner_with_store(writer, &url, None, None, std::future::pending()).await;
    let resume = tokio::time::timeout(Duration::from_secs(20), auth.recv())
        .await
        .expect("auth deadline")
        .expect("auth");
    assert_eq!(resume["op"], 6, "a fresh checkpoint must RESUME");

    // The pre-auth ACK precedes any presence update: nothing trails yet.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(reader.load().await.unwrap().unwrap().sequence, 42);

    let frames_before = if record_exchanges {
        sqlx::raw_sql("SELECT 'pipeline-accounting-start'")
            .execute(writer.pool())
            .await
            .expect("start heartbeat accounting");
        Some(heartbeat_replay_frames())
    } else {
        None
    };

    // Both presence updates reach reception, but they alone move nothing.
    go.send(()).expect("mock waiting");
    stays_at(reader, 42, "presence updates skip the commit").await;

    let acked_from = two_bot_core::funnel::now_millis_for_test();
    ack_go.send(()).expect("mock gated");
    let advanced = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let row = reader.load().await.unwrap().expect("checkpoint kept");
            if row.sequence == 44 {
                break row;
            }
            assert_eq!(row.sequence, 42, "only the ACK may move the cursor");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the ACK after presence updates must commit their cursor");
    assert_eq!(advanced.session_id, QUIET_SESSION);
    assert_eq!(advanced.resume_url, url);
    assert!(
        advanced.updated_at_ms >= acked_from,
        "the advance stamps the ACK"
    );
    // Send the next ACK after the first advance has committed. The initial
    // stamp was old enough to need a touch, but the advance refreshed it.
    // Let the wall clock move so a redundant touch would change the stamp.
    tokio::time::sleep(Duration::from_millis(20)).await;
    next_ack.send(()).expect("mock waiting for the next ACK");
    stays_at(reader, 44, "a second ACK within the interval must wait").await;
    let after_ack = reader.load().await.unwrap().expect("checkpoint kept");
    assert_eq!(after_ack.updated_at_ms, advanced.updated_at_ms);

    runner.abort();
    let _ = runner.await;
    mock.abort();
    if let Some(before) = frames_before {
        let after = heartbeat_replay_frames();
        assert_eq!(
            std::array::from_fn::<_, 3, _>(|index| after[index] - before[index]),
            [1, 3, 2],
            "expected one replayed guild update, three presence updates and two ACKs",
        );
        sqlx::raw_sql("SELECT 'pipeline-accounting-stop'")
            .execute(writer.pool())
            .await
            .expect("stop heartbeat accounting");
    }
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn advance_moves_only_the_same_session_forward_and_keeps_its_endpoint() {
    let db = TestDb::new().await;
    let saved = aged(QUIET_SESSION, 42, RESUME_URL, 60_000);
    db.store
        .commit_dispatch(&saved, FunnelBatch::default())
        .await
        .expect("seed");
    let stamped = db.store.load().await.unwrap().unwrap().updated_at_ms;
    let now = two_bot_core::funnel::now_millis_for_test();
    let variant = |session_id: &str, sequence| GatewaySession {
        session_id: session_id.into(),
        sequence,
        resume_url: String::new(),
        updated_at_ms: now,
    };
    for (label, refused) in [
        ("other session", variant("other", 50)),
        ("same sequence", variant(QUIET_SESSION, 42)),
        ("older sequence", variant(QUIET_SESSION, 41)),
    ] {
        assert!(!db.store.advance(&refused).await.expect(label), "{label}");
        let row = db.store.load().await.unwrap().unwrap();
        assert_eq!((row.sequence, row.updated_at_ms), (42, stamped), "{label}");
    }

    // An empty or different URL on the cursor never replaces the saved one.
    assert!(db
        .store
        .advance(&variant(QUIET_SESSION, 44))
        .await
        .expect("advance"));
    let row = db.store.load().await.unwrap().unwrap();
    assert_eq!(row.session_id, QUIET_SESSION);
    assert_eq!(row.sequence, 44);
    assert_eq!(row.resume_url, RESUME_URL);
    assert_eq!(row.updated_at_ms, now);

    // A cleared checkpoint stays cleared.
    db.store.clear().await.expect("clear");
    assert!(!db
        .store
        .advance(&variant(QUIET_SESSION, 45))
        .await
        .expect("after clear"));
    assert!(db.store.load().await.unwrap().is_none());
    db.close().await;
}

/// A sequence gap means a dispatch never reached the writer: an ACK-only
/// advance must not move the cursor past it (a restart would skip it).
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_heartbeat_ack_never_advances_across_a_sequence_gap() {
    let db = TestDb::new().await;
    let (go, wait) = tokio::sync::oneshot::channel();
    let (ack_go, ack_wait) = tokio::sync::oneshot::channel();
    // 43 never arrives.
    let (url, mut auth, mock) = quiet_gateway(wait, vec![presence(44)], Some(ack_wait), None).await;
    db.store
        .commit_dispatch(
            &aged(QUIET_SESSION, 42, &url, 60_000),
            FunnelBatch::default(),
        )
        .await
        .expect("seed");
    let (runner, _) = spawn_runner(&db, &url).await;
    let resume = tokio::time::timeout(Duration::from_secs(20), auth.recv())
        .await
        .expect("auth deadline")
        .expect("auth");
    assert_eq!(resume["op"], 6, "a fresh checkpoint must RESUME");
    go.send(()).expect("mock waiting");
    stays_at(&db.store, 42, "presence updates skip the commit").await;
    ack_go.send(()).expect("mock gated");
    stays_at(
        &db.store,
        42,
        "an ACK must not advance across the gap at 43",
    )
    .await;
    assert!(
        !runner.is_finished(),
        "the runner must keep serving after the gap, not stop on it"
    );

    runner.abort();
    let _ = runner.await;
    mock.abort();
    db.close().await;
}

/// Process-wide count of received PRESENCE_UPDATE dispatches. Concurrent
/// tests can raise it early; the 1.5 s poll after the wait covers that case.
fn presence_updates_received() -> u64 {
    gateway_frames_received(
        &two_bot_core::metrics::global().render(None),
        "PRESENCE_UPDATE",
    )
}

fn heartbeat_replay_frames() -> [u64; 3] {
    let metrics = two_bot_core::metrics::global().render(None);
    ["GUILD_UPDATE", "PRESENCE_UPDATE", "HEARTBEAT_ACK"]
        .map(|event| gateway_frames_received(&metrics, event))
}

fn gateway_frames_received(metrics: &str, event: &str) -> u64 {
    let series = format!("two_bot_gateway_events_total{{event=\"{event}\"}} ");
    metrics
        .lines()
        .find_map(|line| line.strip_prefix(&series))
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or(0)
}

/// RESUME a checkpoint at 42, let `frames` arrive with the heartbeat ACK held
/// back (so no ACK advance runs), then stop the runner cooperatively and
/// return the checkpoint the next process would offer.
async fn checkpoint_after_shutdown(frames: Vec<Value>) -> GatewaySession {
    let db = TestDb::new().await;
    let (go, wait) = tokio::sync::oneshot::channel();
    let (_held_ack, ack_wait) = tokio::sync::oneshot::channel::<()>();
    let expected = frames.len() as u64;
    let (url, mut auth, mock) = quiet_gateway(wait, frames, Some(ack_wait), None).await;
    db.store
        .commit_dispatch(
            &aged(QUIET_SESSION, 42, &url, 60_000),
            FunnelBatch::default(),
        )
        .await
        .expect("seed");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (runner, _) = spawn_runner_until_shutdown(&db, &url, None, async move {
        let _ = stopped.await;
    })
    .await;
    let resume = tokio::time::timeout(Duration::from_secs(20), auth.recv())
        .await
        .expect("auth deadline")
        .expect("auth");
    assert_eq!(resume["op"], 6, "a fresh checkpoint must RESUME");
    let before = presence_updates_received();
    go.send(()).expect("mock waiting");
    // Stop only after reception saw every frame; the poll below then gives
    // the writer time to apply them before shutdown.
    tokio::time::timeout(Duration::from_secs(20), async {
        while presence_updates_received() < before + expected {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reception must see every presence frame before shutdown");
    stays_at(&db.store, 42, "presence updates alone skip the commit").await;
    stop.send(()).expect("runner waiting for shutdown");
    tokio::time::timeout(Duration::from_secs(20), runner)
        .await
        .expect("cooperative shutdown deadline")
        .expect("runner join")
        .expect("a cooperative shutdown ends cleanly");
    let row = db.store.load().await.unwrap().expect("checkpoint kept");
    mock.abort();
    db.close().await;
    row
}

/// Production restarts still refused the cold RESUME after #2976: almost
/// every dispatch there is a presence update, so the saved sequence trailed
/// by up to a heartbeat when SIGTERM arrived. The drained runner now commits
/// the newest skipped presence cursor before it exits.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_cooperative_shutdown_commits_the_skipped_presence_cursor() {
    let row = checkpoint_after_shutdown(vec![presence(43), presence(44)]).await;
    assert_eq!(row.session_id, QUIET_SESSION);
    assert_eq!(
        row.sequence, 44,
        "the next RESUME offers the newest received sequence"
    );
}

/// A sequence gap means a dispatch never reached the writer: the shutdown
/// commit must not move the cursor past it either.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_cooperative_shutdown_never_commits_across_a_sequence_gap() {
    // 43 never arrives.
    let row = checkpoint_after_shutdown(vec![presence(44)]).await;
    assert_eq!(
        row.sequence, 42,
        "the gap at 43 must replay after the restart"
    );
}
