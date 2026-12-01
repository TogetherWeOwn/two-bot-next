//! Heartbeat refresh of a quiet guild's checkpoint (`docs/gateway-recovery.md`
//! item 2). Production deploys on 2026-12-01 both IDENTIFYed fresh: no dispatch
//! had committed for 15 minutes (presence updates skip the commit), so the boot
//! policy discarded a session that heartbeats had kept alive. A heartbeat ACK on
//! a connection Discord accepted now refreshes the durable checkpoint age.
use super::*;
use two_bot_core::gateway_session::{boot_action, BootAction, CHECKPOINT_TOUCH_AFTER_MS};
use two_bot_cutover::gateway_session::TouchOutcome;

const QUIET_SESSION: &str = "quiet-session";
const ACK: &str = "{\"op\":11,\"d\":null}";

/// Accept one connection and take its RESUME. Answer it with an ACK before
/// any dispatch (unconfirmed connection), then, once `go` fires, replay the
/// last committed dispatch (a duplicate, so nothing commits) and ACK again.
async fn quiet_gateway(
    go: tokio::sync::oneshot::Receiver<()>,
) -> (String, mpsc::Receiver<Value>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock listen");
    let url = format!("ws://{}", listener.local_addr().expect("address"));
    let (sender, auth) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        let mut go = Some(go);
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
                ws.send(Message::text(ACK.to_owned()))
                    .await
                    .expect("confirmed ack");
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
        let outcome = db.store.touch(&refused, later()).await.expect(label);
        assert_eq!(outcome, TouchOutcome::Unchanged, "{label}");
        let row = db.store.load().await.unwrap().unwrap();
        assert_eq!((row.sequence, row.updated_at_ms), (42, stamped), "{label}");
    }

    // Reception may lead the durable row (presence updates skip the commit):
    // the row still refreshes and keeps its own committed sequence.
    let leading = variant(QUIET_SESSION, 43, now);
    let outcome = db.store.touch(&leading, later()).await.expect("touch");
    assert_eq!(outcome, TouchOutcome::Refreshed);
    let row = db.store.load().await.unwrap().unwrap();
    assert_eq!(row.session_id, QUIET_SESSION);
    assert_eq!(row.sequence, 42, "a refresh never moves the sequence");
    assert_eq!(row.resume_url, RESUME_URL);
    assert_eq!(row.updated_at_ms, now);

    // A cleared checkpoint stays cleared: the refresh never recreates it.
    db.store.clear().await.expect("clear");
    let outcome = db
        .store
        .touch(&leading, later())
        .await
        .expect("after clear");
    assert_eq!(outcome, TouchOutcome::Unchanged);
    assert!(db.store.load().await.unwrap().is_none());
    db.close().await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_cancelled_or_late_refresh_never_commits() {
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
    assert_eq!(late.expect("touch"), TouchOutcome::Expired);
    // A writer holds the row past the caller's deadline; the dropped
    // transaction must roll back, never land once the lock is released.
    let mut blocker = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM gateway_sessions FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let held = tokio::time::timeout(Duration::from_millis(300), db.store.touch(&live, later()));
    assert!(
        held.await.is_err(),
        "the held row must outlast the deadline"
    );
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
    let (url, mut auth, mock) = quiet_gateway(wait).await;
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
