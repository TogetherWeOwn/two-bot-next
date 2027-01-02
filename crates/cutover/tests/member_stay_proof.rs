//! `members.stay_proven` is true only while `joined_at` is a time that Discord
//! gave and the bot has missed no member event since. Every way to write a join
//! or a checkpoint is checked here, also those of versions that do not know the
//! columns.

use serde_json::{json, Value};
use two_bot_core::backup::dump::end_stay_proofs;
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_core::onboarding_store::{
    begin_prompt, begin_prompt_for_stay, has_onboarding_prompt, has_prompt_for_stay,
};
use two_bot_core::{EventType, FunnelEvent};
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_cutover::gateway_session::{
    mark_onboarding_send, FunnelDispatch, GatewayJob, GatewaySessionStore,
};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1_773_000_000_000_000_001;
const MEMBER: u64 = 123_456_789_012_345_678;
/// 2026-10-20T12:00:00Z
const NOON: i64 = 1_792_497_600_000;

/// The time of an event, in minutes.
fn at(minute: u32) -> String {
    format!("2026-10-20T12:{minute:02}:00.000Z")
}

fn millis(minute: i64) -> i64 {
    NOON + minute * 60_000
}

fn event(event_type: EventType, at: String) -> FunnelEvent {
    FunnelEvent {
        guild_id: GUILD,
        member_id: Some(MEMBER),
        event_type,
        occurred_at: at,
        source: "unknown".to_owned(),
        metadata: None,
        dedupe_token: None,
    }
}

struct Gateway {
    test_db: TestDatabase,
    store: GatewaySessionStore,
    session: &'static str,
    sequence: u64,
}

impl Gateway {
    async fn new() -> Self {
        let gateway = Self::with_erasures().await;
        two_bot_store::migrate(gateway.test_db.pool())
            .await
            .expect("the second migration chain");
        gateway
    }

    /// An erasure refuses the tables of the second migration chain.
    async fn with_erasures() -> Self {
        let url =
            std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
        let test_db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .expect("disposable migrated database");
        let store = GatewaySessionStore::new(test_db.pool().clone(), GUILD.to_string(), 0);
        Self {
            test_db,
            store,
            session: "first-session",
            sequence: 0,
        }
    }

    fn next(&mut self) -> GatewaySession {
        self.sequence += 1;
        GatewaySession {
            session_id: self.session.into(),
            sequence: self.sequence,
            resume_url: "ws://member-stay-proof".into(),
            updated_at_ms: NOON + self.sequence as i64,
        }
    }

    /// Returns the payload of the stored job.
    async fn commit(&mut self, batch: FunnelBatch, job: Option<&Value>) -> Option<Value> {
        let session = self.next();
        let job = job.map(|payload| GatewayJob {
            payload: payload.to_string(),
            occurred_at_ms: NOON,
        });
        let (action, id) = self
            .store
            .commit_dispatch_with_job(&session, batch, job)
            .await
            .unwrap();
        assert_ne!(action, DispatchAction::Duplicate);
        let payload: String =
            sqlx::query_scalar("SELECT payload FROM gateway_onboarding_jobs WHERE id = $1")
                .bind(id?)
                .fetch_one(self.test_db.pool())
                .await
                .unwrap();
        Some(serde_json::from_str(&payload).unwrap())
    }

    /// A join as the gateway commits it, with its welcome.
    async fn join(&mut self, at: String, discord_join: Option<(u64, String)>) {
        let batch = FunnelBatch {
            events: vec![event(EventType::MemberJoin, at)],
            discord_join,
            ..Default::default()
        };
        let joined_at = self.welcome(batch).await;
        assert_eq!(joined_at.is_some(), self.proven().await, "{joined_at:?}");
    }

    /// Commit a welcome. Returns what it says about the stay.
    async fn welcome(&mut self, batch: FunnelBatch) -> Option<i64> {
        let job = json!({"Welcome": {"member_id": MEMBER}});
        let mut stored = self.commit(batch, Some(&job)).await.unwrap();
        let welcome = stored["Welcome"].as_object_mut().unwrap();
        let joined_at = welcome.remove("proven_join_ms");
        assert_eq!(stored, job, "the rest of the job stays the same");
        joined_at.map(|at| at.as_i64().unwrap())
    }

    async fn dated_join(&mut self, minute: u32) {
        self.dated_join_or_not(minute, true).await;
    }

    async fn dated_join_or_not(&mut self, minute: u32, proven: bool) {
        self.join(at(minute), Some((MEMBER, at(minute)))).await;
        assert_eq!(self.proven().await, proven, "a time that Discord gave");
    }

    /// A leave as the gateway commits it. Returns what its goodbye says about
    /// the leave and the stay.
    async fn leave(&mut self, minute: u32) -> (Value, Value) {
        let batch = FunnelBatch {
            events: vec![event(EventType::MemberLeave, at(minute))],
            ..Default::default()
        };
        let job = json!({"Goodbye": {"member_id": MEMBER, "username": "mock-member"}});
        let mut stored = self.commit(batch, Some(&job)).await.unwrap();
        assert!(!self.proven().await, "a leave ends the stay");
        let goodbye = stored["Goodbye"].as_object_mut().unwrap();
        let left_at = goodbye.remove("left_at_ms").unwrap_or_default();
        let joined_at = goodbye.remove("proven_join_ms").unwrap_or_default();
        assert_eq!(stored, job, "the rest of the job stays the same");
        (left_at, joined_at)
    }

    /// An event without a job goes through the database function that earlier
    /// versions already use.
    async fn through_the_function(&mut self, event_type: EventType, minute: u32) {
        let batch = FunnelBatch {
            events: vec![event(event_type, at(minute))],
            ..Default::default()
        };
        assert_eq!(self.commit(batch, None).await, None);
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::raw_sql(statement)
            .execute(self.test_db.pool())
            .await
            .unwrap();
    }

    async fn proven(&self) -> bool {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM members WHERE member_id = $1 AND stay_proven)",
        )
        .bind(MEMBER.to_string())
        .fetch_one(self.test_db.pool())
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn only_a_join_with_a_time_from_discord_begins_a_proof() {
    let mut gateway = Gateway::new().await;
    let db = CutoverDb::from_pool(gateway.test_db.pool().clone());

    gateway.join(at(1), None).await;
    assert!(!gateway.proven().await, "Discord gave no time");
    gateway.join(at(2), Some((MEMBER + 1, at(2)))).await;
    assert!(!gateway.proven().await, "the time is about somebody else");
    gateway.join(at(3), Some((MEMBER, at(2)))).await;
    assert!(!gateway.proven().await, "the time is about another join");
    gateway.dated_join(4).await;
    gateway.dated_join(5).await;

    gateway
        .through_the_function(EventType::FirstMessage, 6)
        .await;
    assert!(gateway.proven().await, "the stay is still the same");
    gateway.join(at(5), None).await;
    assert!(gateway.proven().await, "a replay of the recorded join");

    gateway.join(at(8), None).await;
    assert!(!gateway.proven().await, "replaced without a time");
    gateway.dated_join(9).await;
    gateway
        .through_the_function(EventType::MemberJoin, 10)
        .await;
    assert!(!gateway.proven().await, "replaced by the function");
    gateway.dated_join(11).await;
    gateway
        .sql("UPDATE members SET joined_at = '2026-10-20T12:12:00Z'")
        .await;
    assert!(!gateway.proven().await, "replaced by an earlier version");
    gateway.dated_join(13).await;
    let write = FunnelWrite {
        member_id: Some(MEMBER.to_string()),
        guild_id: GUILD.to_string(),
        event_type: "member_join".into(),
        occurred_at: at(14),
        source: "unknown".into(),
        metadata: None,
    };
    assert!(record_event(&db, &write).await.unwrap().0);
    assert!(!gateway.proven().await, "replaced by record_event");
    gateway.dated_join(17).await;
    gateway
        .sql(
            "INSERT INTO members AS t (guild_id, member_id, joined_at)
             SELECT guild_id, member_id, joined_at + interval '1 minute' FROM members
             ON CONFLICT (guild_id, member_id) DO UPDATE SET joined_at = EXCLUDED.joined_at",
        )
        .await;
    assert!(!gateway.proven().await, "replaced by the legacy copy");

    gateway.dated_join(19).await;
    gateway.sql("DELETE FROM members").await;
    gateway
        .through_the_function(EventType::MemberJoin, 20)
        .await;
    assert!(!gateway.proven().await, "recorded again after an erasure");

    gateway.test_db.close().await.expect("drop the database");
}

/// The member accepts the rules some time after the join.
#[tokio::test]
async fn a_welcome_says_when_the_stay_began_only_while_it_is_proven() {
    let mut gateway = Gateway::new().await;
    let accepts = FunnelBatch::default;
    assert_eq!(gateway.welcome(accepts()).await, None, "no record");

    gateway.dated_join(1).await;
    assert_eq!(gateway.welcome(accepts()).await, Some(millis(1)));
    gateway.join(at(3), None).await;
    assert_eq!(gateway.welcome(accepts()).await, None, "without a time");

    gateway.dated_join(4).await;
    gateway.leave(5).await;
    assert_eq!(gateway.welcome(accepts()).await, None, "they left");

    gateway.dated_join(6).await;
    gateway.store.unverify().await.unwrap();
    assert_eq!(gateway.welcome(accepts()).await, None, "after a gap");

    gateway.dated_join(7).await;
    (gateway.session, gateway.sequence) = ("second-session", 0);
    assert_eq!(gateway.welcome(accepts()).await, None, "another session");
    assert_eq!(gateway.welcome(accepts()).await, None, "and later in it");

    gateway.dated_join(8).await;
    assert_eq!(gateway.welcome(accepts()).await, Some(millis(8)));

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn only_the_first_leave_after_the_join_takes_the_proof() {
    let mut gateway = Gateway::new().await;
    gateway.dated_join(1).await;
    let first = gateway.leave(2).await;
    assert_eq!(first, (json!(millis(2)), json!(millis(1))));
    let second = gateway.leave(3).await;
    assert_eq!(second, (json!(millis(3)), Value::Null), "no join between");

    gateway.dated_join(5).await;
    let earlier = gateway.leave(4).await;
    assert_eq!(earlier, (json!(millis(4)), Value::Null), "before the join");
    let later = gateway.leave(6).await;
    assert_eq!(later, (json!(millis(6)), Value::Null), "already ended");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn a_proof_lasts_only_while_no_member_event_is_missed() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    gateway
        .through_the_function(EventType::FirstMessage, 2)
        .await;
    let session = gateway.next();
    assert!(gateway.store.advance(&session).await.unwrap());
    let (_, joined_at) = gateway.leave(3).await;
    assert_eq!(joined_at, millis(1), "every checkpoint followed the last");

    gateway.dated_join(4).await;
    gateway.store.unverify().await.unwrap();
    let (_, joined_at) = gateway.leave(5).await;
    assert_eq!(joined_at, Value::Null, "the gateway reported a gap");

    gateway.dated_join(6).await;
    gateway.store.unverify().await.unwrap();
    gateway
        .through_the_function(EventType::FirstMessage, 7)
        .await;
    let session = gateway.next();
    assert!(gateway.store.advance(&session).await.unwrap());
    let (_, joined_at) = gateway.leave(8).await;
    assert_eq!(joined_at, Value::Null, "later checkpoints do not hide it");

    gateway.dated_join(9).await;
    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;
    gateway.sequence += 1;
    let (_, joined_at) = gateway.leave(10).await;
    assert_eq!(joined_at, Value::Null, "an earlier version saved this one");

    gateway.dated_join(11).await;
    (gateway.session, gateway.sequence) = ("second-session", 0);
    let (_, joined_at) = gateway.leave(12).await;
    assert_eq!(joined_at, Value::Null, "another session");

    gateway.dated_join(13).await;
    (gateway.session, gateway.sequence) = ("third-session", 0);
    gateway
        .through_the_function(EventType::FirstMessage, 14)
        .await;
    let (_, joined_at) = gateway.leave(15).await;
    assert_eq!(joined_at, Value::Null, "another session, and then its next");

    gateway.dated_join(16).await;
    let (_, joined_at) = gateway.leave(17).await;
    assert_eq!(joined_at, millis(16), "a new join has a new proof");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn a_normal_run_keeps_its_proof_across_every_way_of_saving() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    let session = gateway.next();
    let batch = FunnelBatch::default();
    let empty = vec![FunnelDispatch { session, batch }];
    let actions = gateway.store.commit_funnel_group(empty).await.unwrap();
    assert_eq!(actions, vec![DispatchAction::Apply]);

    let session = gateway.next();
    assert!(gateway.store.advance(&session).await.unwrap());

    let session = gateway.next();
    let batch = FunnelBatch {
        events: vec![event(EventType::FirstMessage, at(2))],
        ..Default::default()
    };
    let milestone = vec![FunnelDispatch { session, batch }];
    let actions = gateway.store.commit_funnel_group(milestone).await.unwrap();
    assert_eq!(actions, vec![DispatchAction::Apply]);

    let session = gateway.next();
    gateway
        .store
        .commit_activity(&session, Vec::new())
        .await
        .unwrap();

    let (_, joined_at) = gateway.leave(3).await;
    assert_eq!(joined_at, millis(1), "normal saves keep the stay proof");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn an_empty_funnel_group_does_not_restore_proof_after_an_earlier_version() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;
    gateway.sequence += 1;

    let session = gateway.next();
    let batch = FunnelBatch::default();
    let empty = vec![FunnelDispatch { session, batch }];
    let actions = gateway.store.commit_funnel_group(empty).await.unwrap();
    assert_eq!(actions, vec![DispatchAction::Apply]);

    let (_, joined_at) = gateway.leave(2).await;
    assert_eq!(
        joined_at,
        Value::Null,
        "empty funnel group must not restore proof"
    );

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn an_advance_does_not_restore_proof_after_an_earlier_version() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;
    gateway.sequence += 1;

    let session = gateway.next();
    assert!(gateway.store.advance(&session).await.unwrap());

    let (_, joined_at) = gateway.leave(2).await;
    assert_eq!(joined_at, Value::Null, "advance must not restore proof");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn a_milestone_funnel_group_does_not_restore_proof_after_an_earlier_version() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;
    gateway.sequence += 1;

    let session = gateway.next();
    let batch = FunnelBatch {
        events: vec![event(EventType::FirstMessage, at(2))],
        ..Default::default()
    };
    let milestone = vec![FunnelDispatch { session, batch }];
    let actions = gateway.store.commit_funnel_group(milestone).await.unwrap();
    assert_eq!(actions, vec![DispatchAction::Apply]);

    let (_, joined_at) = gateway.leave(3).await;
    assert_eq!(
        joined_at,
        Value::Null,
        "milestone funnel group must not restore proof"
    );

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn a_moved_checkpoint_skips_replayed_messages_without_restoring_the_stay() {
    let mut gateway = Gateway::new().await;
    gateway.dated_join(1).await;
    gateway
        .through_the_function(EventType::FirstMessage, 5)
        .await;
    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;

    let writes = [2, 4, 6, 3]
        .into_iter()
        .map(|minute| FunnelDispatch {
            session: gateway.next(),
            batch: FunnelBatch {
                events: vec![event(EventType::FirstMessage, at(minute))],
                ..Default::default()
            },
        })
        .collect();
    use DispatchAction::{Apply, Duplicate};
    assert_eq!(
        gateway.store.commit_funnel_group(writes).await.unwrap(),
        [Duplicate, Apply, Apply, Apply]
    );
    let mut messages = gateway.store.milestones().await.unwrap();
    messages.sort_by_key(|message| message.occurred_at.clone());
    assert_eq!(
        messages,
        [
            event(EventType::FirstMessage, at(3)),
            event(EventType::SecondMessage, at(4)),
            event(EventType::ThirdMessage, at(5)),
        ]
    );
    assert_eq!(gateway.leave(7).await, (json!(millis(7)), Value::Null));
    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn a_full_commit_does_not_restore_proof_after_an_earlier_version() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;
    gateway.sequence += 1;

    let session = gateway.next();
    gateway
        .store
        .commit_activity(&session, Vec::new())
        .await
        .unwrap();

    let (_, joined_at) = gateway.leave(2).await;
    assert_eq!(joined_at, Value::Null, "full commit must not restore proof");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn an_earlier_version_move_during_limited_replay_keeps_the_replay_limit() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    let mut tx = gateway.test_db.pool().begin().await.unwrap();
    end_stay_proofs(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    gateway.store.load_for_boot().await.unwrap();
    assert!(gateway.store.limits_replay_to().await.unwrap().is_some());

    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;
    gateway.sequence += 1;

    gateway.join(at(2), Some((MEMBER, at(2)))).await;
    assert!(
        !gateway.proven().await,
        "limited replay must not prove a join after an earlier version moved seq"
    );
    assert!(
        gateway.store.limits_replay_to().await.unwrap().is_some(),
        "replay limit must survive an earlier version moving seq"
    );

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn an_earlier_version_new_session_is_rejected_by_empty_funnel_group() {
    let mut gateway = Gateway::new().await;

    gateway.dated_join(1).await;
    gateway
        .sql("UPDATE gateway_sessions SET session_id = 'old-bot-session', seq = 5")
        .await;
    gateway.sequence = 5;

    let session = gateway.next();
    let batch = FunnelBatch::default();
    let empty = vec![FunnelDispatch { session, batch }];
    let reason = gateway
        .store
        .commit_funnel_group(empty)
        .await
        .expect_err("different session_id from earlier version must be rejected")
        .to_string();
    assert!(reason.contains("record changed from outside"), "{reason}");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn unverify_leaves_foreign_and_cleared_marks_untouched() {
    let mut gateway = Gateway::new().await;
    let pool = gateway.test_db.pool().clone();

    gateway.dated_join(1).await;
    gateway
        .sql("UPDATE gateway_sessions SET seq = seq + 1")
        .await;
    gateway.sequence += 1;

    gateway.store.unverify().await.unwrap();
    assert_eq!(mark(&gateway).await.as_deref(), Some("first-session:1"));

    let fresh = GatewaySessionStore::new(pool.clone(), GUILD.to_string(), 0);
    fresh.unverify().await.unwrap();
    assert_eq!(mark(&gateway).await.as_deref(), Some("first-session:1"));

    let mut tx = pool.begin().await.unwrap();
    end_stay_proofs(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    fresh.unverify().await.unwrap();
    assert_eq!(mark(&gateway).await, None);

    gateway.test_db.close().await.expect("drop the database");
}

/// Counts PostgreSQL v3 `CommandComplete` (`'C'`) tags and non-ping `ReadyForQuery`
/// (`'Z'`) frames in steady state, excluding bare `Sync` and empty-query pool pings.
#[tokio::test]
async fn checkpoint_save_round_trips_stay_minimal() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Default)]
    struct WireCounts {
        commands: Vec<String>,
        round_trips: usize,
    }

    const FAST_GROUP: &[&str] = &["BEGIN", "INSERT 0 1", "COMMIT"];
    const ADVANCE: &[&str] = &["BEGIN", "INSERT 0 1", "COMMIT"];
    const MILESTONE_GROUP: &[&str] = &[
        "BEGIN",
        "LOCK TABLE",
        "SELECT 1",
        "SELECT 1",
        "SELECT 1",
        "INSERT 0 1",
        "COMMIT",
    ];
    let expected = |tags: &[&str]| -> (Vec<String>, usize) {
        (
            tags.iter().map(|tag| (*tag).to_owned()).collect(),
            tags.len(),
        )
    };

    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let test_db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated database");
    two_bot_store::migrate(test_db.pool())
        .await
        .expect("the second migration chain");

    let parsed = url::Url::parse(&url).unwrap();
    let upstream_host = parsed.host_str().unwrap().to_owned();
    let upstream_port = parsed.port().unwrap_or(5432);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let wire = Arc::new(Mutex::new(WireCounts::default()));
    let shared = Arc::clone(&wire);

    let proxy = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream = TcpStream::connect((upstream_host.as_str(), upstream_port))
                .await
                .unwrap();
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = upstream.into_split();
            let counts = Arc::clone(&shared);

            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
            });
            tokio::spawn(async move {
                let mut header = [0_u8; 5];
                let mut body = Vec::new();
                let mut saw_work = false;
                while server_read.read_exact(&mut header).await.is_ok() {
                    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
                    let payload_len = usize::try_from(len).unwrap().saturating_sub(4);
                    body.resize(payload_len, 0);
                    if server_read.read_exact(&mut body).await.is_err() {
                        break;
                    }
                    match header[0] {
                        b'C' => {
                            saw_work = true;
                            let tag = std::str::from_utf8(&body)
                                .unwrap()
                                .trim_end_matches('\0')
                                .to_owned();
                            counts.lock().unwrap().commands.push(tag);
                        }
                        b'1' | b'2' | b'D' | b'E' | b'T' => saw_work = true,
                        b'Z' if saw_work => {
                            saw_work = false;
                            counts.lock().unwrap().round_trips += 1;
                        }
                        _ => {}
                    }
                    if client_write.write_all(&header).await.is_err()
                        || client_write.write_all(&body).await.is_err()
                    {
                        break;
                    }
                }
            });
        }
    });

    let options = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(proxy_port)
        .username("agent_test")
        .password("")
        .database(test_db.name())
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect_with(options)
        .await
        .unwrap();
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_string(), 0);
    let cursor = |sequence: u64| GatewaySession {
        session_id: "rtt-session".into(),
        sequence,
        resume_url: "ws://member-stay-proof".into(),
        updated_at_ms: NOON + sequence as i64,
    };
    let take_wire = || {
        let mut guard = wire.lock().unwrap();
        let commands = std::mem::take(&mut guard.commands);
        let round_trips = std::mem::take(&mut guard.round_trips);
        (commands, round_trips)
    };

    let join_batch = FunnelBatch {
        events: vec![event(EventType::MemberJoin, at(1))],
        discord_join: Some((MEMBER, at(1))),
        ..Default::default()
    };
    let job = GatewayJob {
        payload: json!({"Welcome": {"member_id": MEMBER}}).to_string(),
        occurred_at_ms: NOON,
    };
    store
        .commit_dispatch_with_job(&cursor(1), join_batch, Some(job))
        .await
        .unwrap();
    let warm_empty = vec![FunnelDispatch {
        session: cursor(2),
        batch: FunnelBatch::default(),
    }];
    store.commit_funnel_group(warm_empty).await.unwrap();
    assert!(store.advance(&cursor(3)).await.unwrap());
    let warm_milestone = vec![FunnelDispatch {
        session: cursor(4),
        batch: FunnelBatch {
            events: vec![event(EventType::FirstMessage, at(2))],
            ..Default::default()
        },
    }];
    store.commit_funnel_group(warm_milestone).await.unwrap();

    take_wire();
    let one = vec![FunnelDispatch {
        session: cursor(5),
        batch: FunnelBatch::default(),
    }];
    assert_eq!(
        store.commit_funnel_group(one).await.unwrap(),
        vec![DispatchAction::Apply]
    );
    assert_eq!(take_wire(), expected(FAST_GROUP), "empty funnel group");

    let four = (6..=9)
        .map(|seq| FunnelDispatch {
            session: cursor(seq),
            batch: FunnelBatch::default(),
        })
        .collect();
    assert_eq!(
        store.commit_funnel_group(four).await.unwrap(),
        vec![DispatchAction::Apply; 4]
    );
    assert_eq!(take_wire(), expected(FAST_GROUP), "four-event group");

    sqlx::query("DELETE FROM gateway_starts")
        .execute(test_db.pool())
        .await
        .unwrap();
    assert!(store.advance(&cursor(10)).await.unwrap());
    assert_eq!(take_wire(), expected(ADVANCE), "cursor advance");
    let advanced: (i64, Option<String>, bool) = sqlx::query_as(
        "SELECT seq, verified_checkpoint, EXISTS (SELECT FROM gateway_starts)
         FROM gateway_sessions WHERE guild_id = $1 AND shard_id = 0",
    )
    .bind(GUILD.to_string())
    .fetch_one(test_db.pool())
    .await
    .unwrap();
    assert_eq!(advanced, (10, Some("rtt-session:10".into()), true));

    let second = vec![FunnelDispatch {
        session: cursor(11),
        batch: FunnelBatch {
            events: vec![event(EventType::SecondMessage, at(3))],
            ..Default::default()
        },
    }];
    assert_eq!(
        store.commit_funnel_group(second).await.unwrap(),
        vec![DispatchAction::Apply]
    );
    assert_eq!(take_wire(), expected(MILESTONE_GROUP), "milestone group");

    let saved: (String, i64, Option<String>) = sqlx::query_as(
        "SELECT session_id, seq, verified_checkpoint FROM gateway_sessions
         WHERE guild_id = $1 AND shard_id = 0",
    )
    .bind(GUILD.to_string())
    .fetch_one(test_db.pool())
    .await
    .unwrap();
    assert_eq!(saved.0, "rtt-session");
    assert_eq!(saved.1, 11);
    assert_eq!(saved.2.as_deref(), Some("rtt-session:11"));
    let milestones: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events
         WHERE guild_id = $1 AND event_type = 'second_message'",
    )
    .bind(GUILD.to_string())
    .fetch_one(test_db.pool())
    .await
    .unwrap();
    assert_eq!(milestones, 1);

    pool.close().await;
    proxy.abort();
    test_db.close().await.expect("drop the database");
}

/// What Discord sends again after a restore proves nothing, until it begins a new
/// session. A session in which the gateway reported a gap has no such limit.
#[tokio::test]
async fn a_restore_limits_what_the_next_start_takes_for_new() {
    let mut gateway = Gateway::new().await;
    /// One start. Whether its replay is limited.
    async fn starts(gateway: &Gateway) -> bool {
        let (saved, _) = gateway.store.load_for_boot().await.unwrap();
        assert!(saved.is_some(), "every start resumes the session");
        gateway.store.limits_replay_to().await.unwrap().is_some()
    }
    let restore = async |gateway: &Gateway| {
        let mut tx = gateway.test_db.pool().begin().await.unwrap();
        end_stay_proofs(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
    };
    gateway.dated_join(1).await;
    assert!(!starts(&gateway).await, "a normal start");
    gateway.store.unverify().await.unwrap();
    assert!(!starts(&gateway).await, "after a gap");

    restore(&gateway).await;
    let next = gateway.next();
    let refused = gateway.store.commit_dispatch(&next, FunnelBatch::default());
    refused.await.expect_err("the bot ran through the restore");
    gateway.sequence -= 1;
    assert!(starts(&gateway).await, "after a restore");
    let limit = gateway.store.limits_replay_to().await.unwrap().unwrap();
    assert_eq!(limit.on_record, [MEMBER.to_string()].into());
    for minute in [2, 3] {
        gateway.join(at(minute), Some((MEMBER, at(minute)))).await;
        assert!(!gateway.proven().await, "it may be from before the restore");
        gateway
            .through_the_function(EventType::FirstMessage, 4)
            .await;
        assert!(starts(&gateway).await, "that start stopped early");
    }
    gateway.leave(5).await;

    (gateway.session, gateway.sequence) = ("after-the-replay", 0);
    gateway.dated_join(6).await;
    assert!(!starts(&gateway).await, "Discord has begun a new session");
    let (_, joined_at) = gateway.leave(7).await;
    assert_eq!(joined_at, millis(6));

    for grouped in [false, true] {
        restore(&gateway).await;
        assert!(starts(&gateway).await);
        gateway.session = if grouped { "third" } else { "second" };
        gateway.sequence = 0;
        if grouped {
            gateway
                .through_the_function(EventType::FirstMessage, 8)
                .await;
        } else {
            gateway.welcome(FunnelBatch::default()).await;
        }
        gateway.dated_join(if grouped { 10 } else { 9 }).await;
        assert!(!starts(&gateway).await, "another session");
    }
    gateway.test_db.close().await.expect("drop the database");
}

/// The checkpoint's mark on record.
async fn mark(gateway: &Gateway) -> Option<String> {
    sqlx::query_scalar("SELECT verified_checkpoint FROM gateway_sessions")
        .fetch_one(gateway.test_db.pool())
        .await
        .unwrap()
}

/// An erasure or a restore only withdraws the trust in the checkpoint. Neither how
/// often that happened, nor when, is on record. It reads like a checkpoint from
/// before the bot kept one.
#[tokio::test]
async fn an_erasure_and_a_restore_leave_nothing_of_their_own_at_the_checkpoint() {
    let mut gateway = Gateway::with_erasures().await;
    let execute = || ErasureMode::Execute { actor: "1" };
    let guild = GUILD.to_string();
    let member = MEMBER.to_string();
    gateway.dated_join(1).await;
    assert_eq!(mark(&gateway).await.unwrap(), "first-session:1");

    for (minute, next_session) in [(2, "second-session"), (3, "third-session")] {
        let pool = gateway.test_db.pool();
        erase_member(pool, &guild, &member, execute())
            .await
            .unwrap();
        assert_eq!(mark(&gateway).await, None);
        erase_member(pool, &guild, &member, execute())
            .await
            .unwrap();
        assert_eq!(mark(&gateway).await, None, "a repeated erasure");
        let mut tx = pool.begin().await.unwrap();
        end_stay_proofs(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(mark(&gateway).await, None, "a restore");

        gateway.store.load_for_boot().await.unwrap();
        assert!(mark(&gateway).await.unwrap().contains(" replay "));
        (gateway.session, gateway.sequence) = (next_session, 0);
        gateway.dated_join(minute).await;
        assert_eq!(mark(&gateway).await, Some(format!("{next_session}:1")));
    }
    gateway.test_db.close().await.expect("drop the database");
}

/// One start takes over, and another change comes while Discord still sends what the
/// bot missed. Neither that start nor an older one may save anything after it.
#[tokio::test]
async fn no_older_writer_undoes_what_a_change_did_to_the_checkpoint() {
    let mut gateway = Gateway::with_erasures().await;
    let pool = gateway.test_db.pool().clone();
    let guild = GUILD.to_string();
    let member = MEMBER.to_string();
    let new_store = || GatewaySessionStore::new(pool.clone(), guild.clone(), 0);
    let erase = async || {
        let mode = ErasureMode::Execute { actor: "1" };
        erase_member(&pool, &guild, &member, mode).await.unwrap();
    };
    let restore = async || {
        let mut tx = pool.begin().await.unwrap();
        end_stay_proofs(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
    };
    gateway.dated_join(1).await;

    let mut minute = 1;
    let mut next_sessions = ["second-session", "third", "fourth", "fifth"].into_iter();
    for erasure in [true, false] {
        for catching_up in [false, true] {
            minute += 3;
            let case = format!("erasure: {erasure}, catching up: {catching_up}");
            if catching_up {
                restore().await;
            }
            let older = gateway.store.clone();
            gateway.store = new_store();
            older.load_for_boot().await.unwrap();
            gateway.store.load_for_boot().await.unwrap();
            let limited = gateway.store.limits_replay_to().await.unwrap();
            assert_eq!(limited.is_some(), catching_up, "{case}");
            gateway.dated_join_or_not(minute, !catching_up).await;
            if erasure {
                erase().await;
            } else {
                restore().await;
            }

            for store in [&older, &gateway.store] {
                let next = GatewaySession {
                    session_id: gateway.session.into(),
                    sequence: gateway.sequence + 1,
                    resume_url: "ws://member-stay-proof".into(),
                    updated_at_ms: NOON,
                };
                store.unverify().await.unwrap();
                assert!(!store.advance(&next).await.unwrap(), "{case}");
                let batch = || FunnelBatch {
                    events: vec![event(EventType::MemberJoin, at(minute + 1))],
                    discord_join: Some((MEMBER, at(minute + 1))),
                    ..Default::default()
                };
                for refused in [
                    store.commit_dispatch(&next, batch()).await.map(|_| ()),
                    store
                        .commit_funnel_group(vec![FunnelDispatch {
                            session: next.clone(),
                            batch: FunnelBatch {
                                events: vec![event(EventType::FirstMessage, at(minute + 1))],
                                ..Default::default()
                            },
                        }])
                        .await
                        .map(|_| ()),
                    store.commit_activity(&next, Vec::new()).await,
                ] {
                    let reason = refused.expect_err(&case).to_string();
                    assert!(reason.contains("record changed from outside"), "{reason}");
                }
                assert_eq!(mark(&gateway).await, None, "{case}");
                assert!(!gateway.proven().await, "{case}");
            }

            gateway.store = new_store();
            gateway.store.load_for_boot().await.unwrap();
            let limited = gateway.store.limits_replay_to().await.unwrap();
            assert!(limited.is_some(), "the next start after {case}");
            (gateway.session, gateway.sequence) = (next_sessions.next().unwrap(), 0);
            gateway.dated_join(minute + 2).await;
        }
    }
    gateway.test_db.close().await.expect("drop the database");
}

/// An earlier version moves the checkpoint and does not know the mark. The record may
/// have changed while it ran, so its mark must not count again.
#[tokio::test]
async fn a_checkpoint_from_an_earlier_version_limits_the_next_replay() {
    let mut gateway = Gateway::new().await;
    let marks = [
        ("first-session", None),
        ("second-session", Some("second-session:1 gap")),
        ("third-session", Some("third-session:1")),
    ];
    for (minute, (session, old)) in (1..).zip(marks) {
        (gateway.session, gateway.sequence) = (session, 0);
        gateway.dated_join(minute).await;
        sqlx::query("UPDATE gateway_sessions SET seq = seq + 1, verified_checkpoint = $1")
            .bind(old)
            .execute(gateway.test_db.pool())
            .await
            .unwrap();
        gateway.sequence += 1;
        gateway.store.load_for_boot().await.unwrap();
        let limited = gateway.store.limits_replay_to().await.unwrap();
        assert!(limited.is_some(), "{old:?}");
    }
    gateway.test_db.close().await.expect("drop the database");
}

/// The bot can miss a leave, and the receipt for the welcome then stays. A stay that
/// begins later has its own welcome. Without a proven join nothing shows that.
#[tokio::test]
async fn a_receipt_counts_only_for_the_stay_that_it_is_from() {
    let gateway = Gateway::new().await;
    let pool = gateway.test_db.pool();
    let (guild, member) = (GUILD.to_string(), MEMBER.to_string());
    let others = [
        (guild.clone(), (MEMBER + 1).to_string()),
        ("200000000000000099".to_owned(), member.clone()),
    ];
    let receipts = async || -> Vec<String> {
        sqlx::query_scalar(
            "SELECT guild_id || ' ' || member_id FROM events
             WHERE event_type = 'onboarding_prompted' ORDER BY 1",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let all = [(guild.clone(), member.clone())].into_iter().chain(others);
    for (guild, member) in all {
        let guard = begin_prompt(pool, &guild, &member).await.unwrap().unwrap();
        assert!(guard.record_sent("1", &at(5)).await.unwrap());
    }
    let before = receipts().await;
    assert_eq!(before.len(), 3);

    let second = 1000;
    for same_stay in [None, Some(millis(3)), Some(millis(5) + second)] {
        let counts = has_prompt_for_stay(pool, &guild, &member, same_stay).await;
        assert!(counts.unwrap(), "{same_stay:?}");
        let guard = begin_prompt_for_stay(pool, &guild, &member, same_stay).await;
        assert!(guard.unwrap().is_none(), "{same_stay:?}");
    }
    assert_eq!(receipts().await, before);

    let later = Some(millis(5) + second + 1);
    let counts = has_prompt_for_stay(pool, &guild, &member, later).await;
    assert!(!counts.unwrap());
    let not_sent = begin_prompt_for_stay(pool, &guild, &member, later).await;
    drop(not_sent.unwrap().expect("a later stay"));
    assert!(has_onboarding_prompt(pool, &guild, &member).await.unwrap());
    let sent = begin_prompt_for_stay(pool, &guild, &member, later).await;
    let sent = sent.unwrap().expect("a later stay");
    assert!(sent.record_sent("1", &at(6)).await.unwrap());
    assert_eq!(receipts().await, before, "one each");
    let again = begin_prompt_for_stay(pool, &guild, &member, later).await;
    assert!(again.unwrap().is_none(), "one welcome for one stay");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn an_uncertain_welcome_of_an_earlier_stay_does_not_suppress_a_rejoin() {
    let mut gateway = Gateway::new().await;
    let pool = gateway.test_db.pool().clone();
    let (guild, member) = (GUILD.to_string(), MEMBER.to_string());

    gateway.dated_join(1).await;
    let first = gateway.store.claim_onboarding_job().await.unwrap().unwrap();
    assert!(mark_onboarding_send(&pool, first.id).await.unwrap());

    gateway.dated_join(5).await;
    gateway.store.recover_onboarding_jobs().await.unwrap();

    let (state, payload): (String, Option<String>) =
        sqlx::query_as("SELECT state, payload FROM gateway_onboarding_jobs WHERE id = $1")
            .bind(first.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((state.as_str(), payload), ("interrupted", None));
    let second = gateway.store.claim_onboarding_job().await.unwrap().unwrap();
    assert_ne!(second.id, first.id);

    assert!(!has_onboarding_prompt(&pool, &guild, &member).await.unwrap());
    let counts = has_prompt_for_stay(&pool, &guild, &member, Some(millis(5))).await;
    assert!(!counts.unwrap());
    let guard = begin_prompt_for_stay(&pool, &guild, &member, Some(millis(5))).await;
    let guard = guard.unwrap().expect("new stay gets its welcome");
    assert!(guard.record_sent("1", &at(5)).await.unwrap());
    let again = begin_prompt_for_stay(&pool, &guild, &member, Some(millis(5))).await;
    assert!(again.unwrap().is_none(), "new stay welcome is sent once");

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn an_uncertain_welcome_of_the_same_stay_is_not_sent_again() {
    let mut gateway = Gateway::new().await;
    let pool = gateway.test_db.pool().clone();
    let (guild, member) = (GUILD.to_string(), MEMBER.to_string());

    gateway.dated_join(1).await;
    let first = gateway.store.claim_onboarding_job().await.unwrap().unwrap();
    assert!(mark_onboarding_send(&pool, first.id).await.unwrap());
    gateway.store.recover_onboarding_jobs().await.unwrap();

    assert!(gateway
        .store
        .claim_onboarding_job()
        .await
        .unwrap()
        .is_none());
    let same = has_prompt_for_stay(&pool, &guild, &member, Some(millis(1))).await;
    assert!(same.unwrap());
    let same_guard = begin_prompt_for_stay(&pool, &guild, &member, Some(millis(1))).await;
    assert!(same_guard.unwrap().is_none());
    let later = has_prompt_for_stay(&pool, &guild, &member, Some(millis(5))).await;
    assert!(!later.unwrap());

    gateway.test_db.close().await.expect("drop the database");
}

#[tokio::test]
async fn an_uncertain_welcome_without_proven_join_ms_keeps_current_behavior() {
    let mut gateway = Gateway::new().await;
    let pool = gateway.test_db.pool().clone();
    let (guild, member) = (GUILD.to_string(), MEMBER.to_string());

    gateway.dated_join(1).await;
    let first = gateway.store.claim_onboarding_job().await.unwrap().unwrap();
    assert!(mark_onboarding_send(&pool, first.id).await.unwrap());
    gateway
        .sql(
            r#"UPDATE gateway_onboarding_jobs
               SET payload = regexp_replace(payload, ',"proven_join_ms":[0-9]+', '')"#,
        )
        .await;
    gateway.store.recover_onboarding_jobs().await.unwrap();

    let same = has_prompt_for_stay(&pool, &guild, &member, Some(millis(1))).await;
    assert!(same.unwrap());
    let same_guard = begin_prompt_for_stay(&pool, &guild, &member, Some(millis(1))).await;
    assert!(same_guard.unwrap().is_none());

    gateway.dated_join(2).await;
    let second = gateway.store.claim_onboarding_job().await.unwrap().unwrap();
    assert!(mark_onboarding_send(&pool, second.id).await.unwrap());
    gateway
        .sql(
            r#"UPDATE gateway_onboarding_jobs
               SET payload = regexp_replace(payload, ',"proven_join_ms":[0-9]+', '');
               DELETE FROM members;
               DELETE FROM events;"#,
        )
        .await;
    gateway.store.recover_onboarding_jobs().await.unwrap();

    assert!(!has_onboarding_prompt(&pool, &guild, &member).await.unwrap());

    gateway.test_db.close().await.expect("drop the database");
}
