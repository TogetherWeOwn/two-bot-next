//! Regression test for #3908: after a restore, a resumed replay must pass over
//! messages sent before a returned member's erasure while keeping their new ones.

use std::path::PathBuf;
use std::time::Instant;

use twilight_model::id::Id;
use two_bot_core::backup::dump::{dump, restore};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::gateway::{DispatchCapture, ShardState};

const GUILD: &str = "200000000000003908";
const ERASED: &str = "300000000000000007";
const OTHER: &str = "300000000000000008";
const DEADLINE: Duration = Duration::from_secs(20);

struct TempBackup(PathBuf);

impl TempBackup {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "two-bot-erasure-restore-replay-{}-{}.ndjson.gz",
            std::process::id(),
            two_bot_core::funnel::now_millis_for_test()
        )))
    }
}

impl Drop for TempBackup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("migrated test database")
}

fn message_frame(seq: u64, id: u64, channel_id: u64, member: &str, at_ms: i64) -> Message {
    let data = json!({
        "guild_id": GUILD,
        "id": id.to_string(),
        "channel_id": channel_id.to_string(),
        "type": 0,
        "content": "sentinel-body",
        "author": {"id": member, "username": "sentinel-name", "discriminator": "0"},
        "timestamp": two_bot_core::format_iso_millis(at_ms).replace('Z', "+00:00"),
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
    });
    Message::text(json!({"op": 0, "s": seq, "t": "MESSAGE_CREATE", "d": data}).to_string())
}

struct Peer {
    url: String,
    auth: mpsc::Receiver<Value>,
    task: JoinHandle<()>,
}

/// Each step waits for `expected_op` (2 = IDENTIFY, 6 = RESUME) and sends `frames`.
impl Peer {
    async fn start(steps: impl FnOnce(&str) -> Vec<(u64, Vec<Message>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let url = format!("ws://{}", listener.local_addr().expect("address"));
        let steps = steps(&url);
        let (tx, auth) = mpsc::channel(4);
        let task = tokio::spawn(async move {
            let last = steps.len().saturating_sub(1);
            for (idx, (expected_op, frames)) in steps.into_iter().enumerate() {
                let (stream, _) = listener.accept().await.expect("accept");
                let (_, mut ws) = ServerBuilder::new()
                    .accept(stream)
                    .await
                    .expect("websocket");
                let hello = json!({"op": 10, "d": {"heartbeat_interval": 45000}}).to_string();
                ws.send(Message::text(hello)).await.expect("hello");
                while let Some(Ok(message)) = ws.next().await {
                    let Some(text) = message.as_text() else {
                        continue;
                    };
                    let packet: Value = serde_json::from_str(text).expect("packet");
                    if packet["op"].as_u64() != Some(expected_op) {
                        continue;
                    }
                    tx.send(packet).await.expect("auth capture");
                    for frame in frames {
                        ws.send(frame).await.expect("scripted frame");
                    }
                    break;
                }
                if idx == last {
                    let _ = ws.next().await;
                }
            }
        });
        Self { url, auth, task }
    }

    async fn next_auth(&mut self) -> Value {
        tokio::time::timeout(DEADLINE, self.auth.recv())
            .await
            .expect("auth deadline")
            .expect("auth")
    }
}

fn spawn_runner(
    store: GatewaySessionStore,
    url: &str,
    saved: Option<&GatewaySession>,
    milestones: Vec<two_bot_core::FunnelEvent>,
) -> JoinHandle<Result<(), sqlx::Error>> {
    ensure_crypto_provider();
    let guild = GUILD.parse().expect("guild");
    let resume_url = saved.is_some().then_some(url);
    let shard = transport::test_shard(saved, url, resume_url).expect("loopback");
    let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
    state.capture_guild = Some(Id::new(guild));
    state.lifecycle_guild = Some(Id::new(guild));
    state.guild_dispatch_capture = DispatchCapture::all(guild);
    let pipeline = Arc::new(build_pipeline(milestones, None));
    tokio::spawn(run_shard(
        shard,
        pipeline,
        state,
        store,
        None,
        None,
        None,
        None,
        None,
        std::future::pending(),
    ))
}

async fn wait_for_sequence(
    store: &GatewaySessionStore,
    expected: u64,
    runner: &JoinHandle<Result<(), sqlx::Error>>,
) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(saved) = store.load().await.expect("load checkpoint") {
            if saved.sequence == expected {
                return;
            }
        }
        assert!(
            !runner.is_finished(),
            "runner stopped before sequence {expected}"
        );
        assert!(Instant::now() < deadline, "sequence {expected} expected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn stop(runner: JoinHandle<Result<(), sqlx::Error>>, peer: Peer) {
    runner.abort();
    let _ = runner.await;
    peer.task.abort();
    let _ = peer.task.await;
}

async fn member_events(pool: &PgPool, member: &str) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT event_type, source, floor(extract(epoch FROM occurred_at) * 1000)::bigint
         FROM events
         WHERE guild_id = $1 AND member_id = $2
           AND event_type IN ('first_message', 'second_message', 'third_message')
         ORDER BY event_type",
    )
    .bind(GUILD)
    .bind(member)
    .fetch_all(pool)
    .await
    .expect("member milestone events")
}

#[tokio::test]
async fn a_returned_members_pre_erasure_message_does_not_count_after_restore() {
    let db = database().await;
    let pool = db.pool().clone();
    let before_ms = two_bot_core::funnel::now_millis_for_test() - 60_000;

    // 1. Initial session records a pre-erasure message from ERASED and one from OTHER.
    let mut peer = Peer::start(|url| {
        vec![(
            2,
            vec![
                Message::text(ready(url, "session-1").to_string()),
                message_frame(2, 10, 100, ERASED, before_ms),
                message_frame(3, 11, 200, OTHER, before_ms),
            ],
        )]
    })
    .await;
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some(&peer.url)),
    );
    let (saved, _) = store.load_for_boot().await.expect("boot load 1");
    let runner = spawn_runner(store.clone(), &peer.url, saved.as_ref(), vec![]);
    assert_eq!(peer.next_auth().await["op"], 2);
    wait_for_sequence(&store, 3, &runner).await;
    stop(runner, peer).await;
    assert_eq!(
        member_events(&pool, ERASED).await,
        vec![(
            "first_message".to_owned(),
            "channel:100".to_owned(),
            before_ms
        )]
    );

    // 2. Erase ERASED and confirm an unreturned erased member is omitted from ReplayLimit.
    erase_member(&pool, GUILD, ERASED, ErasureMode::Execute { actor: "test" })
        .await
        .expect("erasure");
    assert!(member_events(&pool, ERASED).await.is_empty());
    let erased_at_ms: i64 = sqlx::query_scalar(
        "SELECT floor(extract(epoch FROM erased_at) * 1000)::bigint
         FROM steam_member_erasure_fences
         WHERE guild_id = $1
           AND member_key = sha256(convert_to($1 || ':' || $2, 'UTF8'))",
    )
    .bind(GUILD)
    .bind(ERASED)
    .fetch_one(&pool)
    .await
    .expect("erasure fence");

    let check_store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0);
    check_store.load_for_boot().await.expect("check boot load");
    let limit = check_store
        .limits_replay_to()
        .await
        .expect("replay limit")
        .expect("replay limit active after erasure");
    assert!(!limit.on_record.contains(ERASED));
    assert!(!limit.erased_at.contains_key(ERASED));

    // 3. ERASED returns in a fresh session (op 9 -> IDENTIFY) and sends their first new message.
    let new_1 = erased_at_ms + 1_000;
    let new_2 = erased_at_ms + 2_000;
    let new_3 = erased_at_ms + 3_000;
    let mut peer = Peer::start(|url| {
        vec![
            (6, vec![Message::text(r#"{"op":9,"d":false}"#.to_owned())]),
            (
                2,
                vec![
                    Message::text(ready(url, "session-2").to_string()),
                    message_frame(2, 20, 101, ERASED, new_1),
                ],
            ),
        ]
    })
    .await;
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some(&peer.url)),
    );
    let (saved, _) = store.load_for_boot().await.expect("boot load 2");
    let milestones = store.milestones().await.expect("milestones 2");
    let runner = spawn_runner(store.clone(), &peer.url, saved.as_ref(), milestones);
    assert_eq!(peer.next_auth().await["op"], 6);
    assert_eq!(peer.next_auth().await["op"], 2);
    wait_for_sequence(&store, 2, &runner).await;
    stop(runner, peer).await;
    assert_eq!(
        member_events(&pool, ERASED).await,
        vec![("first_message".to_owned(), "channel:101".to_owned(), new_1)]
    );

    // 4. Backup and restore (clears verified_checkpoint so the next start limits replay).
    let backup = TempBackup::new();
    dump(&pool, &backup.0).await.expect("dump");
    assert!(restore(&pool, &backup.0).await.expect("restore").ok);

    // 5. After restore, ReplayLimit carries ERASED's cutoff (not OTHER's).
    let mut peer = Peer::start(|_| {
        vec![(
            6,
            vec![
                message_frame(3, 10, 100, ERASED, before_ms),
                message_frame(4, 21, 102, ERASED, new_2),
                message_frame(5, 22, 103, ERASED, new_3),
            ],
        )]
    })
    .await;
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0).with_resume_policy(
        two_bot_core::gateway_session::ResumePolicy::for_bootstrap(Some(&peer.url)),
    );
    let (saved, _) = store.load_for_boot().await.expect("boot load 3");
    let limit = store
        .limits_replay_to()
        .await
        .expect("replay limit 3")
        .expect("replay limit active after restore");
    assert!(limit.on_record.contains(ERASED));
    assert_eq!(limit.erased_at.get(ERASED), Some(&erased_at_ms));
    assert!(!limit.erased_at.contains_key(OTHER));

    let milestones = store.milestones().await.expect("milestones 3");
    let runner = spawn_runner(store.clone(), &peer.url, saved.as_ref(), milestones);
    let resume = peer.next_auth().await;
    assert_eq!(resume["op"], 6);
    assert_eq!(resume["d"]["session_id"], "session-2");
    assert_eq!(resume["d"]["seq"], 2);
    wait_for_sequence(&store, 5, &runner).await;
    stop(runner, peer).await;

    // Only post-erasure messages count toward ERASED's milestones; OTHER is untouched.
    assert_eq!(
        member_events(&pool, ERASED).await,
        vec![
            ("first_message".to_owned(), "channel:101".to_owned(), new_1),
            ("second_message".to_owned(), "channel:102".to_owned(), new_2),
            ("third_message".to_owned(), "channel:103".to_owned(), new_3),
        ]
    );
    let (first_ms, third_ms): (i64, i64) = sqlx::query_as(
        "SELECT floor(extract(epoch FROM first_message_at) * 1000)::bigint,
                floor(extract(epoch FROM third_message_at) * 1000)::bigint
         FROM members
         WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD)
    .bind(ERASED)
    .fetch_one(&pool)
    .await
    .expect("member milestones");
    assert_eq!((first_ms, third_ms), (new_1, new_3));
    assert_eq!(
        member_events(&pool, OTHER).await,
        vec![(
            "first_message".to_owned(),
            "channel:200".to_owned(),
            before_ms
        )]
    );

    db.close().await.expect("close fixture");
}
