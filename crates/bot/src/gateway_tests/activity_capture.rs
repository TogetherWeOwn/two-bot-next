//! Real websocket acceptance for the poll collectors beside the other captures,
//! and for the two flushes a poll vote can wait for when no ordinary dispatch
//! commits after it: the session-clear flush and the five-second timer. Also
//! what a store error during either flush, or in the gap marker before a dispatch,
//! counts, keeps and lets a new runner retry, and writers that run after an erasure.
use super::*;
use crate::gateway::{DispatchCapture, ShardState};
use std::collections::BTreeMap;
use std::time::Instant;
use twilight_model::id::Id;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "200000000000002222";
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

/// A leave from the server of these tests.
fn leave(sequence: u64) -> Value {
    let mut leave = super::leave(sequence);
    leave["d"]["guild_id"] = json!(GUILD);
    leave
}

fn vote(sequence: u64, answer: u64) -> Message {
    let data = json!({"channel_id":"4","message_id":"17","user_id":MEMBER,"answer_id":answer});
    frame(sequence, "MESSAGE_POLL_VOTE_ADD", data)
}

fn message(sequence: u64, id: u64, member: &str) -> Message {
    let data = json!({
        "id":id.to_string(),"channel_id":"4","type":0,"content":"sentinel-body",
        "author":{"id":member,"username":"sentinel-name","discriminator":"0"},
        "timestamp": two_bot_core::now_iso().replace('Z', "+00:00"),
        "edited_timestamp":null,"tts":false,"mention_everyone":false,"mentions":[],
        "mention_roles":[],"attachments":[],"embeds":[],"pinned":false});
    frame(sequence, "MESSAGE_CREATE", data)
}

/// The gateway with every collector on. Its peer answers an IDENTIFY with READY,
/// plays `script` once `deliver` releases it, then accepts one more handshake
/// and stays silent.
struct Fixture {
    db: TestDatabase,
    store: GatewaySessionStore,
    auth: mpsc::Receiver<Value>,
    script: Vec<Message>,
    frames: Option<mpsc::Sender<Vec<Message>>>,
    peer: JoinHandle<()>,
    runner: JoinHandle<Result<(), sqlx::Error>>,
    writer: Option<JoinHandle<()>>,
}

impl Fixture {
    async fn start(script: Vec<Message>) -> Self {
        Self::start_with(script, |_| build_pipeline(vec![], None)).await
    }

    /// A new runner in this process, so the global counters carry over.
    async fn restart(self, script: Vec<Message>) -> Self {
        assert!(self.runner.is_finished(), "one runner at a time");
        self.peer.abort();
        Self::open(self.db, script, |_| build_pipeline(vec![], None)).await
    }

    async fn start_with(
        script: Vec<Message>,
        pipeline: impl FnOnce(&PgPool) -> crate::gateway::GatewayPipeline,
    ) -> Self {
        Self::open(database().await, script, pipeline).await
    }

    async fn open(
        db: TestDatabase,
        script: Vec<Message>,
        pipeline: impl FnOnce(&PgPool) -> crate::gateway::GatewayPipeline,
    ) -> Self {
        ensure_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let url = format!("ws://{}", listener.local_addr().expect("address"));
        let (sender, auth) = mpsc::channel(4);
        let (frames, parts) = mpsc::channel::<Vec<Message>>(1);
        let ready = Message::text(ready(&url, "sentinel-session").to_string());
        let peer = tokio::spawn(async move {
            let mut parts = Some(parts);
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
                    let identify = packet["op"] == 2;
                    sender.send(packet).await.expect("auth capture");
                    if let Some(mut parts) = parts.take() {
                        if identify {
                            ws.send(ready.clone()).await.expect("ready");
                        }
                        while let Some(part) = parts.recv().await {
                            for frame in part {
                                ws.send(frame).await.expect("scripted frame");
                            }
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
        let saved = store.load().await.expect("saved session");
        let resume_url = saved.is_some().then_some(url.as_str());
        let shard = transport::test_shard(saved.as_ref(), &url, resume_url).expect("loopback");
        let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
        state.capture_guild = Some(Id::new(guild));
        state.lifecycle_guild = Some(Id::new(guild));
        state.guild_dispatch_capture = DispatchCapture::all(guild);
        let (capture, writer) = two_bot::channel_activity::Capture::start(
            store.clone(),
            guild,
            Some("1"),
            state.fact_capture.gaps(),
        )
        .unzip();
        state.channel_activity = capture;
        let pipeline = Arc::new(pipeline(db.pool()));
        let runner = tokio::spawn(run_shard(
            shard,
            pipeline,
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
            script,
            frames: Some(frames),
            peer,
            runner,
            writer,
        }
    }

    async fn authentication(&mut self) -> Value {
        let packet = tokio::time::timeout(DEADLINE, self.auth.recv()).await;
        packet.expect("auth deadline").expect("auth")
    }

    async fn identified(&mut self) {
        assert_eq!(self.authentication().await["op"], 2);
    }

    async fn resumed_from(&mut self, sequence: u64) {
        let packet = self.authentication().await;
        assert_eq!(packet["op"], 6);
        assert_eq!(packet["d"]["seq"], sequence);
    }

    fn deliver(&mut self) {
        let frames = self.frames.take().expect("one delivery");
        let script = std::mem::take(&mut self.script);
        frames.try_send(script).expect("peer waits");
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

    async fn sequence_is(&self, expected: Option<u64>) {
        let deadline = Instant::now() + DEADLINE;
        while self.sequence().await != expected {
            assert!(Instant::now() < deadline, "cursor {expected:?} expected");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
/// records what each clearing of the session row could see, because the
/// reconnect can clear the row again and hide a wrong first order.
async fn clear_stores_votes_first(end: Message) {
    let mut fixture = Fixture::start(vec![vote(2, 1), vote(3, 2), end]).await;
    sqlx::raw_sql(
        "CREATE TABLE session_ends (id bigserial, answers bigint[], seq bigint);
         CREATE FUNCTION record_session_end() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF TG_OP = 'UPDATE' AND NEW.resume_url <> '' THEN
                 RETURN NEW;
             END IF;
             INSERT INTO session_ends (answers, seq)
             SELECT coalesce(array_agg(dispatch_answer_id::bigint ORDER BY id), '{}'), OLD.seq
             FROM event_store WHERE event_type = 'MESSAGE_POLL_VOTE_ADD';
             RETURN CASE TG_OP WHEN 'UPDATE' THEN NEW ELSE OLD END;
         END $$;
         CREATE TRIGGER record_session_end BEFORE UPDATE OR DELETE ON gateway_sessions
             FOR EACH ROW EXECUTE FUNCTION record_session_end();",
    )
    .execute(fixture.db.pool())
    .await
    .expect("trigger");
    fixture.identified().await;
    fixture.deliver();
    fixture.identified().await;

    let deadline = Instant::now() + DEADLINE;
    let first: (Vec<i64>, i64) = loop {
        let seen = sqlx::query_as("SELECT answers, seq FROM session_ends ORDER BY id LIMIT 1")
            .fetch_optional(fixture.db.pool())
            .await
            .expect("ends");
        if let Some(seen) = seen {
            break seen;
        }
        assert!(Instant::now() < deadline, "the session row was not cleared");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        first,
        (vec![1, 2], 3),
        "votes and cursor at the first clearing"
    );
    fixture.sequence_is(None).await;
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

/// Levels, community facts and the rows about messages do not wait for the checkpoint. A
/// message that arrives after its author was erased must not bring any of them back.
#[tokio::test]
async fn a_message_after_an_erasure_leaves_no_row_about_its_author() {
    const ERASED: &str = "200000000000000007";
    const OTHER: &str = "200000000000000008";
    let mut fixture = Fixture::start_with(vec![], |pool| {
        let executor = two_bot_discord::ActionExecutor::with_proxy(
            TOKEN.into(),
            Some("http://127.0.0.1:1".into()),
        );
        let leveling = two_bot_discord::LevelingRuntime::new(
            pool.clone(),
            Arc::new(executor.expect("test executor")),
            GUILD.parse().expect("guild"),
            two_bot_core::OnboardingGates {
                mode: two_bot_core::OnboardingMode::Legacy,
                dry_run: true,
            },
        );
        let pipeline = build_pipeline(vec![], Some(leveling));
        pipeline
            .enable_community_facts(pool.clone())
            .expect("facts");
        pipeline
    })
    .await;
    fixture.identified().await;
    let frames = fixture.frames.take().expect("peer waits");
    let before = vec![message(2, 17, ERASED), message(3, 18, OTHER)];
    frames.send(before).await.expect("peer waits");
    fixture.rows_at_least(2).await;
    let deadline = Instant::now() + DEADLINE;
    while fixture.sequence().await != Some(3) {
        assert!(Instant::now() < deadline, "the first messages were saved");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let pool = fixture.db.pool().clone();
    let about = |member: &'static str| {
        let pool = pool.clone();
        async move {
            let tables = erase_member(&pool, GUILD, member, ErasureMode::DryRun)
                .await
                .expect("dry run");
            let named = tables.into_iter().filter(|table| table.rows > 0);
            named.map(|table| table.table).collect::<Vec<_>>()
        }
    };
    let kept = about(OTHER).await;
    for table in [
        "event_store",
        "community_facts",
        "xp_awards",
        "member_levels",
    ] {
        assert!(kept.iter().any(|kept| kept == table), "{table}: {kept:?}");
    }
    assert_eq!(about(ERASED).await, kept);
    let mode = ErasureMode::Execute { actor: "test" };
    erase_member(&pool, GUILD, ERASED, mode)
        .await
        .expect("erasure");
    assert_eq!(about(ERASED).await, Vec::<String>::new());

    let late = vec![message(4, 19, ERASED)];
    frames.send(late).await.expect("peer waits");
    let ended = tokio::time::timeout(DEADLINE, &mut fixture.runner).await;
    ended
        .expect("the bot stops")
        .expect("runner")
        .expect_err("the save was refused");
    let writer = fixture.writer.take().expect("writer");
    let ended = tokio::time::timeout(DEADLINE, writer).await;
    ended.expect("the writer ends").expect("writer");
    assert_eq!(about(ERASED).await, Vec::<String>::new());
    assert_eq!(about(OTHER).await, kept);
    fixture.peer.abort();
    fixture.db.close().await.expect("close fixture");
}

/// `[pre_commit, commit]`
fn checkpoint_failures() -> [u64; 2] {
    ["pre_commit", "commit"].map(|stage| {
        rsvp::global_series(&format!(
            "two_bot_gateway_checkpoint_failures_total{{stage=\"{stage}\"}} "
        ))
    })
}

/// The store refuses the checkpoint writes that match `when`, which leaves the
/// cursor at `kept`. It works again on return.
async fn refused_write(script: Vec<Message>, when: &str, kept: u64) -> Fixture {
    let mut fixture = Fixture::start(script).await;
    fixture.identified().await;
    fixture.sequence_is(Some(1)).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION refuse_checkpoint() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture checkpoint failure'; END $$;
         CREATE TRIGGER refuse_checkpoint BEFORE INSERT OR UPDATE ON gateway_sessions
             FOR EACH ROW WHEN ({when}) EXECUTE FUNCTION refuse_checkpoint();",
    )))
    .execute(fixture.db.pool())
    .await
    .expect("refusing trigger");
    let [pre_commit, commit] = checkpoint_failures();
    fixture.deliver();
    let stopped = tokio::time::timeout(DEADLINE, &mut fixture.runner).await;
    let error = stopped
        .expect("runner deadline")
        .expect("runner")
        .expect_err("a refused checkpoint stops the runner");
    assert!(
        error.to_string().contains("fixture checkpoint failure"),
        "{error}"
    );
    assert_eq!(checkpoint_failures(), [pre_commit, commit + 1]);
    assert_eq!(fixture.sequence().await, Some(kept));
    sqlx::raw_sql("DROP TRIGGER refuse_checkpoint ON gateway_sessions")
        .execute(fixture.db.pool())
        .await
        .expect("store recovers");
    fixture
}

/// `end` picks the refused write: the timer when `None`, else the session clear
/// or an ordinary dispatch.
async fn refused_votes(end: Option<Message>) -> Fixture {
    let mut script = vec![vote(2, 1), vote(3, 2)];
    script.extend(end);
    let fixture = refused_write(script, "true", 1).await;
    assert_eq!(fixture.rows().await, Vec::<Value>::new());
    fixture
}

/// The RESUME starts before the votes, so Discord sends them again.
async fn replay_stores_votes_once(fixture: Fixture) {
    let counted = checkpoint_failures();
    let resumed = Message::text(json!({"op":0,"s":4,"t":"RESUMED","d":{}}).to_string());
    let mut fixture = fixture.restart(vec![vote(2, 1), vote(3, 2), resumed]).await;
    fixture.resumed_from(1).await;
    fixture.deliver();
    fixture.sequence_is(Some(4)).await;
    let rows = fixture.rows().await;
    let answers: Vec<_> = rows.iter().map(|row| &row["dispatch_answer_id"]).collect();
    assert_eq!(answers, [1, 2], "{rows:?}");
    assert_eq!(checkpoint_failures(), counted);
    fixture.close().await;
}

// The counter is process-global, so each exact count runs in its own process.

#[tokio::test]
async fn a_refused_timer_flush_counts_once_and_replays() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    replay_stores_votes_once(refused_votes(None).await).await;
}

#[tokio::test]
async fn a_refused_dispatch_with_votes_counts_once_and_replays() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    let dispatch = Message::text(leave(4).to_string());
    replay_stores_votes_once(refused_votes(Some(dispatch)).await).await;
}

/// The first leave commits a checkpoint without a gap. Sequence 3 never arrives,
/// so the writer marks the gap on that checkpoint before it applies the next one.
/// The RESUME starts before the gap.
#[tokio::test]
async fn a_refused_gap_marker_counts_once_and_replays() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    let leaves = |sequences: [u64; 2]| {
        sequences
            .map(|sequence| Message::text(leave(sequence).to_string()))
            .to_vec()
    };
    let marks_gap = "NEW.verified_checkpoint LIKE '% gap'";
    let fixture = refused_write(leaves([2, 4]), marks_gap, 2).await;
    let counted = checkpoint_failures();
    let mut fixture = fixture.restart(leaves([3, 4])).await;
    fixture.resumed_from(2).await;
    fixture.deliver();
    fixture.sequence_is(Some(4)).await;
    assert_eq!(checkpoint_failures(), counted);
    fixture.close().await;
}

/// The session is over at Discord, so the next RESUME is refused and the clear
/// runs again.
#[tokio::test]
async fn a_refused_clear_flush_counts_once_and_clears_on_restart() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    let invalid = || Message::text("{\"op\":9,\"d\":false}".to_owned());
    let expired = tokio_websockets::CloseCode::try_from(4009).expect("close code");
    for end in [invalid(), Message::close(Some(expired), "expired")] {
        let fixture = refused_votes(Some(end)).await;
        let counted = checkpoint_failures();
        let mut fixture = fixture.restart(vec![invalid()]).await;
        fixture.resumed_from(1).await;
        fixture.deliver();
        fixture.identified().await;
        fixture.sequence_is(None).await;
        assert_eq!(fixture.rows().await, Vec::<Value>::new());
        assert_eq!(checkpoint_failures(), counted);
        fixture.close().await;
    }
}
