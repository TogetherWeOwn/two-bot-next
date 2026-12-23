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
use two_bot_cutover::gateway_session::{GatewayJob, GatewaySessionStore};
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
        let url =
            std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
        let test_db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .expect("disposable migrated database");
        two_bot_store::migrate(test_db.pool())
            .await
            .expect("the second migration chain");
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
        self.join(at(minute), Some((MEMBER, at(minute)))).await;
        assert!(self.proven().await, "a time that Discord gave");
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
        sqlx::query_scalar("SELECT stay_proven IS TRUE FROM members WHERE member_id = $1")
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

/// The session from a backup is not resumed. A session that an earlier version
/// saved, or in which the gateway reported a gap, still is.
#[tokio::test]
async fn only_a_start_after_a_restore_begins_a_new_session() {
    let mut gateway = Gateway::new().await;
    gateway.dated_join(1).await;
    let resumes =
        async |gateway: &Gateway| gateway.store.load_for_boot().await.unwrap().0.is_some();
    assert!(resumes(&gateway).await, "a normal start");
    gateway.store.unverify().await.unwrap();
    assert!(resumes(&gateway).await, "after a gap or an earlier version");

    let mut tx = gateway.test_db.pool().begin().await.unwrap();
    end_stay_proofs(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(gateway.store.load().await.unwrap().is_some());
    assert!(!resumes(&gateway).await, "after a restore");
    assert!(!resumes(&gateway).await, "if that start stops early");

    gateway.dated_join(2).await;
    assert!(resumes(&gateway).await, "once a new session is saved");
    let (_, joined_at) = gateway.leave(3).await;
    assert_eq!(joined_at, millis(2));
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
