//! Real websocket acceptance for the poll collectors beside the other captures,
//! and for the two flushes a poll vote can wait for when no ordinary dispatch
//! commits after it: the session-clear flush and the five-second timer.
use super::*;
use crate::gateway::{DispatchCapture, ShardState};
use std::collections::BTreeMap;
use std::time::Instant;
use twilight_model::id::Id;
use two_bot_testsupport::TestDatabase;

const MEMBER: &str = "77";
const DEADLINE: Duration = Duration::from_secs(20);

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("migrated test database")
}

fn frame(sequence: u64, kind: &str, mut data: Value) -> Message {
    data["guild_id"] = json!(GUILD);
    Message::text(json!({"op":0,"s":sequence,"t":kind,"d":data}).to_string())
}

fn vote(sequence: u64, answer: u64) -> Message {
    let data = json!({"channel_id":"4","message_id":"17","user_id":MEMBER,"answer_id":answer});
    frame(sequence, "MESSAGE_POLL_VOTE_ADD", data)
}

/// The gateway with every collector on, against a peer that plays one script
/// per connection after its handshake and then stays silent.
struct Fixture {
    db: TestDatabase,
    store: GatewaySessionStore,
    auth: mpsc::Receiver<Value>,
    peer: JoinHandle<()>,
    runner: JoinHandle<Result<(), sqlx::Error>>,
}

impl Fixture {
    async fn start(scripts: Vec<Vec<Message>>) -> Self {
        ensure_crypto_provider();
        let db = database().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let url = format!("ws://{}", listener.local_addr().expect("address"));
        let (sender, auth) = mpsc::channel(4);
        let ready = Message::text(ready(&url, "sentinel-session").to_string());
        let peer = tokio::spawn(async move {
            for (connection, script) in scripts.into_iter().enumerate() {
                let (stream, _) = listener.accept().await.expect("accept");
                let (_, mut ws) = ServerBuilder::new()
                    .accept(stream)
                    .await
                    .expect("websocket");
                let hello = json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string();
                ws.send(Message::text(hello)).await.expect("hello");
                let mut script = Some(script);
                while let Some(Ok(message)) = ws.next().await {
                    let Some(text) = message.as_text() else {
                        continue;
                    };
                    let packet: Value = serde_json::from_str(text).expect("packet");
                    if !matches!(packet["op"].as_u64(), Some(2 | 6)) {
                        continue;
                    }
                    sender.send(packet).await.expect("auth capture");
                    if connection == 0 {
                        ws.send(ready.clone()).await.expect("ready");
                    }
                    for frame in script.take().into_iter().flatten() {
                        ws.send(frame).await.expect("scripted frame");
                    }
                }
            }
        });
        let guild = GUILD.parse().expect("guild");
        let store = GatewaySessionStore::new(db.pool().clone(), GUILD.to_owned(), 0)
            .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
                Some("ws://127.0.0.1:1"),
            ));
        let shard = transport::test_shard(None, &url, None).expect("loopback transport");
        let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
        state.capture_guild = Some(Id::new(guild));
        state.lifecycle_guild = Some(Id::new(guild));
        state.guild_dispatch_capture = DispatchCapture::all(guild);
        state.channel_activity =
            two_bot::channel_activity::Capture::start(db.pool().clone(), guild, Some("1"))
                .map(|(capture, _writer)| capture);
        let runner = tokio::spawn(run_shard(
            shard,
            Arc::new(build_pipeline(vec![], None)),
            state,
            store.clone(),
            None,
            None,
            None,
            None,
            None,
            std::future::pending(),
        ));
        Self {
            db,
            store,
            auth,
            peer,
            runner,
        }
    }

    async fn identified(&mut self) {
        let packet = tokio::time::timeout(DEADLINE, self.auth.recv()).await;
        assert_eq!(packet.expect("auth deadline").expect("auth")["op"], 2);
    }

    /// Every stored row without its nulls, by event type and then insertion.
    async fn rows(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT jsonb_strip_nulls(to_jsonb(e)) FROM event_store e
             ORDER BY event_type COLLATE \"C\", id",
        )
        .fetch_all(self.db.pool())
        .await
        .expect("rows")
    }

    async fn rows_at_least(&self, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let rows = self.rows().await;
            if rows.len() >= count {
                return rows;
            }
            assert!(!self.runner.is_finished(), "the runner stopped: {rows:?}");
            assert!(Instant::now() < deadline, "{count} rows expected: {rows:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn sequence(&self) -> Option<u64> {
        let saved = self.store.load().await.expect("checkpoint");
        saved.map(|saved| saved.sequence)
    }

    async fn close(self) {
        self.runner.abort();
        let _ = self.runner.await;
        self.peer.abort();
        self.db.close().await.expect("close fixture");
    }
}

/// One poll message reaches three captures. Each keeps its own row under its
/// own event type, none replaces another, and no row holds what a member wrote.
#[tokio::test]
async fn a_poll_message_keeps_one_row_in_each_capture() {
    let text = json!({"text": "sentinel-poll"});
    let mut message = json!({
        "id":"17","channel_id":"4","type":0,"content":"sentinel-body",
        "author":{"id":MEMBER,"username":"sentinel-name","discriminator":"0"},
        "timestamp": two_bot_core::now_iso().replace('Z', "+00:00"),
        "edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],
        "mention_roles":[],"attachments":[],"embeds":[],"pinned":false,
        "poll":{"question":text,"answers":[{"answer_id":1,"poll_media":text},
            {"answer_id":2,"poll_media":text}],"expiry":"2099-01-01T00:00:00+00:00",
            "allow_multiselect":false,"layout_type":1}
    });
    let create = frame(2, "MESSAGE_CREATE", message.clone());
    message["edited_timestamp"] = json!("2026-11-30T00:01:02+00:00");
    let mut fixture = Fixture::start(vec![vec![
        create,
        vote(3, 2),
        frame(4, "MESSAGE_UPDATE", message),
        frame(5, "MESSAGE_DELETE", json!({"id":"17","channel_id":"4"})),
    ]])
    .await;
    fixture.identified().await;

    let rows = fixture.rows_at_least(5).await;
    let kinds: Vec<_> = rows.iter().map(|row| row["event_type"].clone()).collect();
    assert_eq!(
        kinds,
        [
            "MESSAGE_CREATE",
            "MESSAGE_DELETE",
            "MESSAGE_POLL_CREATE",
            "MESSAGE_POLL_VOTE_ADD",
            "MESSAGE_UPDATE"
        ]
    );
    for row in &rows {
        assert_eq!(row["user_id"], MEMBER, "erasable: {row}");
        assert_eq!(row["channel_id"], "4", "{row}");
        assert!(!row.to_string().contains("sentinel"), "{row}");
    }
    let by_kind: BTreeMap<_, _> = rows
        .iter()
        .map(|row| (row["event_type"].as_str().expect("kind"), row))
        .collect();
    // Only the raw projection counts answers; only the message captures name
    // the message in `message_id`.
    let poll = by_kind["MESSAGE_POLL_CREATE"];
    assert_eq!(poll["dispatch_ids"], json!([17]));
    assert_eq!(poll["dispatch_count"], 2);
    assert!(poll.get("message_id").is_none());
    assert_eq!(by_kind["MESSAGE_POLL_VOTE_ADD"]["dispatch_answer_id"], 2);
    for kind in ["MESSAGE_CREATE", "MESSAGE_UPDATE", "MESSAGE_DELETE"] {
        assert_eq!(by_kind[kind]["message_id"], "17");
        assert!(by_kind[kind].get("dispatch_count").is_none());
    }
    assert_eq!(by_kind["MESSAGE_UPDATE"]["message_edited"], true);
    assert_eq!(fixture.sequence().await, Some(5));
    fixture.close().await;
}

/// Discord ends the session while votes still wait for a checkpoint. They are
/// stored before the session row goes, whichever way Discord ends it.
#[tokio::test]
async fn a_cleared_session_stores_its_pending_votes_first() {
    let expired = tokio_websockets::CloseCode::try_from(4009).expect("close code");
    for (label, end) in [
        ("op 9", Message::text("{\"op\":9,\"d\":false}".to_owned())),
        ("close 4009", Message::close(Some(expired), "expired")),
    ] {
        let mut fixture = Fixture::start(vec![vec![vote(2, 1), vote(3, 2), end], vec![]]).await;
        fixture.identified().await;
        // The second connection starts a fresh session and never confirms it,
        // so nothing but the clear can store the votes or remove the row.
        fixture.identified().await;
        let rows = fixture.rows_at_least(2).await;
        let answers: Vec<_> = rows.iter().map(|row| &row["dispatch_answer_id"]).collect();
        assert_eq!(answers, [1, 2], "{label}");
        let deadline = Instant::now() + DEADLINE;
        while let Some(sequence) = fixture.sequence().await {
            assert_eq!(sequence, 3, "{label}: the votes carried their cursor");
            assert!(Instant::now() < deadline, "{label}: the session row stays");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!fixture.runner.is_finished(), "{label}");
        fixture.close().await;
    }
}

/// A presence update commits nothing, so it neither stores nor drops a vote
/// that waits. The timer then stores the vote and moves the cursor past both.
#[tokio::test]
async fn a_vote_before_a_presence_update_waits_for_the_timer() {
    let presence = json!({"user":{"id":"42"},"status":"online","activities":[],
        "client_status":{"desktop":"online"}});
    let started = Instant::now();
    let mut fixture = Fixture::start(vec![vec![
        vote(2, 1),
        frame(3, "PRESENCE_UPDATE", presence),
    ]])
    .await;
    fixture.identified().await;
    let rows = fixture.rows_at_least(1).await;
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "the presence update must not flush the vote early"
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event_type"], "MESSAGE_POLL_VOTE_ADD");
    assert_eq!(fixture.sequence().await, Some(3));
    fixture.close().await;
}
