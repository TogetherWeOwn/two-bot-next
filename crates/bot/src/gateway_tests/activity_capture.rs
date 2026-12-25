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

/// The gateway with every collector on. Its peer plays `script` once `deliver`
/// releases it, then accepts one more handshake and stays silent.
struct Fixture {
    db: TestDatabase,
    store: GatewaySessionStore,
    auth: mpsc::Receiver<Value>,
    release: Option<tokio::sync::oneshot::Sender<()>>,
    peer: JoinHandle<()>,
    runner: JoinHandle<Result<(), sqlx::Error>>,
}

impl Fixture {
    async fn start(script: Vec<Message>) -> Self {
        ensure_crypto_provider();
        let db = database().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let url = format!("ws://{}", listener.local_addr().expect("address"));
        let (sender, auth) = mpsc::channel(4);
        let (release, released) = tokio::sync::oneshot::channel();
        let ready = Message::text(ready(&url, "sentinel-session").to_string());
        let peer = tokio::spawn(async move {
            let mut script = Some((released, script));
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("accept");
                let (_, mut ws) = ServerBuilder::new()
                    .accept(stream)
                    .await
                    .expect("websocket");
                let hello = json!({"op":10,"d":{"heartbeat_interval":45000}}).to_string();
                ws.send(Message::text(hello)).await.expect("hello");
                while let Some(Ok(message)) = ws.next().await {
                    let Some(text) = message.as_text() else {
                        continue;
                    };
                    let packet: Value = serde_json::from_str(text).expect("packet");
                    if !matches!(packet["op"].as_u64(), Some(2 | 6)) {
                        continue;
                    }
                    sender.send(packet).await.expect("auth capture");
                    if let Some((released, script)) = script.take() {
                        ws.send(ready.clone()).await.expect("ready");
                        released.await.expect("release");
                        for frame in script {
                            ws.send(frame).await.expect("scripted frame");
                        }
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
        state.channel_activity = two_bot::channel_activity::Capture::start(
            db.pool().clone(),
            guild,
            Some("1"),
            state.fact_capture.gaps(),
        )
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
            release: Some(release),
            peer,
            runner,
        }
    }

    async fn identified(&mut self) {
        let packet = tokio::time::timeout(DEADLINE, self.auth.recv()).await;
        assert_eq!(packet.expect("auth deadline").expect("auth")["op"], 2);
    }

    fn deliver(&mut self) {
        let release = self.release.take().expect("one delivery");
        release.send(()).expect("peer waits");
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
    let mut fixture = Fixture::start(vec![
        create,
        vote(3, 2),
        frame(4, "MESSAGE_UPDATE", message),
        frame(5, "MESSAGE_DELETE", json!({"id":"17","channel_id":"4"})),
    ])
    .await;
    fixture.identified().await;
    fixture.deliver();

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

/// Discord ends the session while votes still wait for a checkpoint. A trigger
/// records what each deletion of the session row could see, because the
/// reconnect can delete the row again and hide a wrong first order.
async fn clear_stores_votes_first(end: Message) {
    let mut fixture = Fixture::start(vec![vote(2, 1), vote(3, 2), end]).await;
    sqlx::raw_sql(
        "CREATE TABLE session_deletions (id bigserial, answers bigint[], seq bigint);
         CREATE FUNCTION record_session_deletion() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO session_deletions (answers, seq)
             SELECT coalesce(array_agg(dispatch_answer_id::bigint ORDER BY id), '{}'), OLD.seq
             FROM event_store WHERE event_type = 'MESSAGE_POLL_VOTE_ADD';
             RETURN OLD;
         END $$;
         CREATE TRIGGER record_session_deletion BEFORE DELETE ON gateway_sessions
             FOR EACH ROW EXECUTE FUNCTION record_session_deletion();",
    )
    .execute(fixture.db.pool())
    .await
    .expect("deletion trigger");
    fixture.identified().await;
    fixture.deliver();
    fixture.identified().await;

    let deadline = Instant::now() + DEADLINE;
    let first: (Vec<i64>, i64) = loop {
        let seen = sqlx::query_as("SELECT answers, seq FROM session_deletions ORDER BY id LIMIT 1")
            .fetch_optional(fixture.db.pool())
            .await
            .expect("deletions");
        if let Some(seen) = seen {
            break seen;
        }
        assert!(Instant::now() < deadline, "the session row was not deleted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(first, (vec![1, 2], 3), "votes and cursor at first deletion");
    while fixture.sequence().await.is_some() {
        assert!(Instant::now() < deadline, "the session row stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!fixture.runner.is_finished());
    fixture.close().await;
}

#[tokio::test]
async fn op_9_stores_pending_votes_before_it_clears_the_session() {
    clear_stores_votes_first(Message::text("{\"op\":9,\"d\":false}".to_owned())).await;
}

#[tokio::test]
async fn close_4009_stores_pending_votes_before_it_clears_the_session() {
    let expired = tokio_websockets::CloseCode::try_from(4009).expect("close code");
    clear_stores_votes_first(Message::close(Some(expired), "expired")).await;
}

/// A presence update commits nothing, so it neither stores nor drops a vote
/// that waits. The timer then stores the vote and moves the cursor past both.
#[tokio::test]
async fn a_vote_before_a_presence_update_waits_for_the_timer() {
    let presence = json!({"user":{"id":"42"},"status":"online","activities":[],
        "client_status":{"desktop":"online"}});
    let script = vec![vote(2, 1), frame(3, "PRESENCE_UPDATE", presence)];
    let mut fixture = Fixture::start(script).await;
    fixture.identified().await;
    let delivered = Instant::now();
    fixture.deliver();
    let rows = fixture.rows_at_least(1).await;
    assert!(
        delivered.elapsed() >= Duration::from_secs(5),
        "the vote was stored before the timer"
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event_type"], "MESSAGE_POLL_VOTE_ADD");
    assert_eq!(fixture.sequence().await, Some(3));
    fixture.close().await;
}
