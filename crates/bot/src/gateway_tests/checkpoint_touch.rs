//! Heartbeat refresh of a quiet guild's checkpoint (`docs/gateway-recovery.md`
//! item 2). Production deploys on 2026-12-01 both IDENTIFYed fresh: the guild
//! sent no dispatch for 15 minutes, so the boot policy discarded a session that
//! heartbeats had kept alive. A heartbeat ACK now refreshes the checkpoint age.
use super::*;
use two_bot_core::gateway_session::{boot_action, BootAction, CHECKPOINT_TOUCH_AFTER_MS};

const QUIET_SESSION: &str = "quiet-session";

/// Accept one connection, take its RESUME, then answer with heartbeat ACKs
/// only: no RESUMED and no dispatch, like a guild that stays silent.
async fn silent_gateway() -> (String, mpsc::Receiver<Value>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("mock listen");
    let url = format!("ws://{}", listener.local_addr().expect("address"));
    let (sender, auth) = mpsc::channel(1);
    let task = tokio::spawn(async move {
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
            let Some(text) = message.as_text() else {
                continue;
            };
            let packet: Value = serde_json::from_str(text).expect("packet");
            match packet["op"].as_u64() {
                Some(6) => {
                    sender.send(packet).await.expect("auth capture");
                    ws.send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                        .await
                        .expect("ack");
                }
                Some(1) => ws
                    .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                    .await
                    .expect("ack"),
                _ => {}
            }
        }
    });
    (url, auth, task)
}

fn aged(session_id: &str, seq: u64, url: &str, age_ms: i64) -> GatewaySession {
    GatewaySession {
        updated_at_ms: two_bot_core::funnel::now_millis_for_test() - age_ms,
        ..checkpoint(session_id, seq, url)
    }
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn touch_moves_only_the_exact_saved_session_forward() {
    let db = TestDb::new().await;
    let saved = aged(QUIET_SESSION, 42, RESUME_URL, 10 * 60 * 1000);
    db.store
        .commit_dispatch(&saved, FunnelBatch::default())
        .await
        .expect("seed");
    let stamped = db.store.load().await.unwrap().unwrap().updated_at_ms;
    let now = two_bot_core::funnel::now_millis_for_test();

    for (label, stale) in [
        (
            "other session",
            GatewaySession {
                session_id: "other".into(),
                updated_at_ms: now,
                ..saved.clone()
            },
        ),
        (
            "older sequence",
            GatewaySession {
                sequence: 41,
                updated_at_ms: now,
                ..saved.clone()
            },
        ),
        (
            "newer sequence",
            GatewaySession {
                sequence: 43,
                updated_at_ms: now,
                ..saved.clone()
            },
        ),
        (
            "backwards stamp",
            GatewaySession {
                updated_at_ms: stamped - 1,
                ..saved.clone()
            },
        ),
    ] {
        assert!(!db.store.touch(&stale).await.expect(label), "{label}");
        let row = db.store.load().await.unwrap().unwrap();
        assert_eq!((row.sequence, row.updated_at_ms), (42, stamped), "{label}");
    }

    let live = GatewaySession {
        updated_at_ms: now,
        ..saved.clone()
    };
    assert!(db.store.touch(&live).await.expect("touch"));
    let row = db.store.load().await.unwrap().unwrap();
    assert_eq!(row.session_id, QUIET_SESSION);
    assert_eq!(row.sequence, 42, "a refresh never moves the sequence");
    assert_eq!(row.resume_url, RESUME_URL);
    assert_eq!(row.updated_at_ms, now);

    // A cleared checkpoint stays cleared: the refresh never recreates it.
    db.store.clear().await.expect("clear");
    assert!(!db.store.touch(&live).await.expect("touch after clear"));
    assert!(db.store.load().await.unwrap().is_none());
    db.close().await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn heartbeat_ack_keeps_a_quiet_resumed_session_resumable() {
    let db = TestDb::new().await;
    let (url, mut auth, mock) = silent_gateway().await;
    // Old enough to need a refresh, young enough that this boot RESUMEs it.
    let age = CHECKPOINT_TOUCH_AFTER_MS + 60_000;
    db.store
        .commit_dispatch(&aged(QUIET_SESSION, 42, &url, age), FunnelBatch::default())
        .await
        .expect("seed");
    let before = two_bot_core::funnel::now_millis_for_test();
    let (runner, _) = spawn_runner(&db, &url).await;
    let resume = tokio::time::timeout(Duration::from_secs(20), auth.recv())
        .await
        .expect("auth deadline")
        .expect("auth");
    assert_eq!(resume["op"], 6, "a fresh-enough checkpoint must RESUME");
    assert_eq!(resume["d"]["session_id"], QUIET_SESSION);

    let refreshed = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let row = db.store.load().await.unwrap().expect("checkpoint kept");
            if row.updated_at_ms >= before {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a heartbeat ACK must refresh the quiet checkpoint");
    assert_eq!(refreshed.session_id, QUIET_SESSION);
    assert_eq!(
        refreshed.sequence, 42,
        "no dispatch arrived, so no sequence moved"
    );

    // The restart that used to discard this session now RESUMEs it. The
    // default policy only admits Discord endpoints, so judge the ages there.
    let restart = refreshed.updated_at_ms + SESSION_MAX_AGE_MS - 1;
    let production = |updated_at_ms| GatewaySession {
        resume_url: RESUME_URL.into(),
        updated_at_ms,
        ..refreshed.clone()
    };
    assert_eq!(
        boot_action(Some(&production(refreshed.updated_at_ms)), restart),
        BootAction::Resume
    );
    assert_eq!(
        boot_action(Some(&production(before - age)), restart),
        BootAction::DiscardAndIdentify
    );

    runner.abort();
    let _ = runner.await;
    mock.abort();
    db.close().await;
}
