//! The roster watch against the real shard loop: fake gateway frames decide
//! when the counter may keep its last member scan.

use super::*;
use crate::{gateway::ShardState, roster_watch::RosterWatch};
use tokio::sync::{Notify, Semaphore};
use two_bot_testsupport::TestDatabase;

/// The retention store behind guild frames refuses the short shared `GUILD`.
const HOME: &str = "222222222222222222";

/// A loopback gateway that accepts reconnects. Each connection waits for one
/// `hello` permit, so a test can hold the shard offline. A null frame drops the
/// connection with no close frame.
struct Peer {
    url: String,
    frames: mpsc::Sender<Value>,
    auth: mpsc::Receiver<Value>,
    hello: Arc<Semaphore>,
    close: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Peer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (frames, mut input) = mpsc::channel::<Value>(16);
        let (auth_tx, auth) = mpsc::channel(4);
        let hello = Arc::new(Semaphore::new(1));
        let gate = Arc::clone(&hello);
        let close = Arc::new(Notify::new());
        let closing = Arc::clone(&close);
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
                gate.acquire().await.unwrap().forget();
                let hello = json!({"op":10,"d":{"heartbeat_interval":45_000}});
                ws.send(Message::text(hello.to_string())).await.unwrap();
                loop {
                    tokio::select! {
                        Some(frame) = input.recv() => {
                            if frame.is_null() {
                                break;
                            }
                            ws.send(Message::text(frame.to_string())).await.unwrap();
                        }
                        _ = closing.notified() => {
                            drop(listener);
                            let code = tokio_websockets::CloseCode::try_from(4000).unwrap();
                            let _ = ws.send(Message::close(Some(code), "")).await;
                            let _ = tokio::time::timeout(Duration::from_secs(1), ws.next()).await;
                            return;
                        }
                        message = ws.next() => {
                            let Some(Ok(message)) = message else { break };
                            let Some(text) = message.as_text() else { break };
                            let packet: Value = serde_json::from_str(text).unwrap();
                            match packet["op"].as_u64() {
                                Some(1) => ws
                                    .send(Message::text(r#"{"op":11,"d":null}"#.to_owned()))
                                    .await
                                    .unwrap(),
                                Some(2 | 6) => auth_tx.send(packet).await.unwrap(),
                                _ => {}
                            }
                        }
                    }
                }
            }
        });
        Self {
            url,
            frames,
            auth,
            hello,
            close,
            task,
        }
    }

    fn close_and_refuse(&self) {
        self.close.notify_one();
    }

    async fn authenticated(&mut self) -> u64 {
        tokio::time::timeout(Duration::from_secs(20), self.auth.recv())
            .await
            .expect("authentication deadline")
            .expect("authentication")["op"]
            .as_u64()
            .unwrap()
    }
}

fn guild_create(seq: u64) -> Value {
    let guild = include_str!("../../tests/fixtures/voice_guild.json")
        .replace("\"100\"", &format!("\"{HOME}\""));
    json!({"op":0,"s":seq,"t":"GUILD_CREATE","d":serde_json::from_str::<Value>(&guild).unwrap()})
}

fn guild_outage(seq: u64, kind: &str, guild: &str) -> Value {
    json!({"op":0,"s":seq,"t":kind,"d":{"id":guild,"unavailable":true}})
}

fn member_left(seq: u64) -> Value {
    let mut frame = leave(seq);
    frame["d"]["guild_id"] = json!(HOME);
    frame
}

#[tokio::test]
async fn disconnects_and_guild_outages_end_roster_reuse_until_events_flow_again() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the test database"
        );
        return;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    ensure_crypto_provider();
    let mut peer = Peer::start().await;
    let store = GatewaySessionStore::new(db.pool().clone(), HOME.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some(&peer.url)),
    );
    let watch: &'static RosterWatch = Box::leak(Box::new(RosterWatch::new()));
    let state = ShardState {
        roster_watch: watch,
        ..Arc::new(RwLock::new(GatewayState::Armed)).into()
    };
    let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
    let runner = tokio::spawn(run_shard(
        transport::test_shard(None, &peer.url, None).unwrap(),
        Arc::new(build_pipeline(store.milestones().await.unwrap(), None)),
        state,
        store.clone(),
        None,
        None,
        None,
        None,
        None,
        async move {
            let _ = stopping.await;
        },
    ));
    let mut generation = watch.generation();
    let mut changed = || std::mem::replace(&mut generation, watch.generation()) != generation;

    assert_eq!(peer.authenticated().await, 2);
    assert!(!watch.is_live(), "boot has no session yet");
    for (sequence, frame, live, stale, step) in [
        (1, ready(&peer.url, "roster-session"), false, true, "READY"),
        (2, guild_create(2), true, true, "guild available"),
        (
            3,
            guild_outage(3, "GUILD_DELETE", "333333333333333333"),
            true,
            false,
            "foreign outage",
        ),
        (
            4,
            guild_outage(4, "GUILD_DELETE", HOME),
            false,
            true,
            "guild outage",
        ),
        (
            5,
            guild_outage(5, "GUILD_CREATE", HOME),
            false,
            true,
            "guild still out",
        ),
        (6, guild_create(6), true, true, "guild back"),
        (7, member_left(7), true, true, "member left"),
    ] {
        peer.frames.send(frame).await.unwrap();
        wait_sequence(&store, sequence).await;
        assert_eq!(watch.is_live(), live, "{step}");
        assert_eq!(changed(), stale, "{step}");
    }

    peer.frames.send(json!({"op":7,"d":null})).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while watch.is_live() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a dropped connection is not live");
    assert!(changed(), "disconnect");
    peer.hello.add_permits(1);
    assert_eq!(peer.authenticated().await, 6);
    assert!(!watch.is_live(), "RESUME sent, replay still owed");
    peer.frames.send(member_left(8)).await.unwrap();
    wait_sequence(&store, 8).await;
    assert!(!watch.is_live(), "replay in progress");
    assert!(changed(), "replayed leave");
    let resumed = json!({"op":0,"s":9,"t":"RESUMED","d":{}});
    peer.frames.send(resumed).await.unwrap();
    wait_sequence(&store, 9).await;
    assert!(watch.is_live(), "RESUMED");
    assert!(!changed(), "a lossless resume keeps the outage scan");

    peer.hello.add_permits(1);
    peer.frames.send(Value::Null).await.unwrap();
    assert_eq!(peer.authenticated().await, 6);
    assert!(!watch.is_live(), "a silent drop shows at the next Hello");
    assert!(changed(), "silent drop");

    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), runner)
        .await
        .expect("gateway stops")
        .unwrap()
        .unwrap();
    peer.task.abort();
    db.close().await.unwrap();
}

/// Covers the Close and failed-reconnect `roster_watch.disconnected()` calls in
/// `run_shard`: no op 7, 9, or follow-up Hello arrives, so the watch goes offline
/// only if at least one of those two calls runs.
#[tokio::test]
async fn closed_connection_with_refused_reconnects_ends_roster_reuse() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the test database"
        );
        return;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    ensure_crypto_provider();
    let mut peer = Peer::start().await;
    let store = GatewaySessionStore::new(db.pool().clone(), HOME.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some(&peer.url)),
    );
    let watch: &'static RosterWatch = Box::leak(Box::new(RosterWatch::new()));
    let state = ShardState {
        roster_watch: watch,
        ..Arc::new(RwLock::new(GatewayState::Armed)).into()
    };
    let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
    let runner = tokio::spawn(run_shard(
        transport::test_shard(None, &peer.url, None).unwrap(),
        Arc::new(build_pipeline(store.milestones().await.unwrap(), None)),
        state,
        store.clone(),
        None,
        None,
        None,
        None,
        None,
        async move {
            let _ = stopping.await;
        },
    ));

    assert_eq!(peer.authenticated().await, 2);
    peer.frames
        .send(ready(&peer.url, "roster-close-session"))
        .await
        .unwrap();
    wait_sequence(&store, 1).await;
    peer.frames.send(guild_create(2)).await.unwrap();
    wait_sequence(&store, 2).await;
    assert!(watch.is_live(), "guild available");
    let before = watch.generation();

    peer.close_and_refuse();
    tokio::time::timeout(Duration::from_secs(20), async {
        while watch.is_live() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a closed connection with refused reconnects is not live");
    assert_ne!(
        watch.generation(),
        before,
        "close and refused reconnect mark roster stale"
    );

    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), runner)
        .await
        .expect("gateway stops")
        .unwrap()
        .unwrap();
    peer.task.abort();
    db.close().await.unwrap();
}
