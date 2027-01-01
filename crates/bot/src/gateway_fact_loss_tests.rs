//! A known loss of community facts must reach the weekly scorecard. Real
//! worker, queue, storage and scorecard job; only the event times are made up.

use super::*;
use crate::community_jobs::{run_once, CaptureSpan, Kind, State};
use two_bot_core::{parse_iso_millis, ClassifierConfig, FactsSink, RulesAcceptedFact};
use two_bot_testsupport::TestDatabase;

/// One more than the queue keeps after a failed write.
const OVERFLOW: u64 = 8_193;
/// Long enough to store a full queue.
const PATIENT: std::time::Duration = std::time::Duration::from_secs(90);

fn at(iso: &str) -> i64 {
    parse_iso_millis(iso).expect("fixture time")
}

struct Bot {
    db: TestDatabase,
    pipeline: GatewayPipeline<two_bot_discord::NoInvites>,
    store: GatewaySessionStore,
    liveness: Arc<CheckpointLiveness>,
    capture: Arc<CaptureSpan>,
    rest: two_bot_discord::ActionExecutor,
    sequence: u64,
}

impl Bot {
    /// Connected since before the week of 21 September.
    async fn start() -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(
                std::env::var("GITHUB_ACTIONS").is_err(),
                "CI must supply the guarded test database"
            );
            eprintln!("SKIP community fact loss: TWO_TEST_DATABASE_URL is not set");
            return None;
        };
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated agent-testdb fixture");
        ensure_crypto_provider();
        let pipeline = build_pipeline(vec![], None);
        let version = (
            "TWO_COMMUNITY_CLASSIFIER_VERSION".to_owned(),
            "community-v1".to_owned(),
        );
        pipeline
            .handlers()
            .facts()
            .expect("facts sink")
            .enable_with_config(
                db.pool().clone(),
                ClassifierConfig::from_map(&[version].into_iter().collect()),
            )
            .expect("arm capture");
        let capture = Arc::<CaptureSpan>::default();
        let mut bot = Self {
            store: GatewaySessionStore::new(db.pool().clone(), "22".into(), 1),
            liveness: CheckpointLiveness::new(None, Arc::clone(&capture)),
            rest: two_bot_discord::ActionExecutor::with_proxy(
                "mock-only-token".into(),
                Some("http://127.0.0.1:1".into()),
            )
            .expect("loopback-only executor"),
            db,
            pipeline,
            capture,
            sequence: 0,
        };
        bot.deliver("2026-09-20T12:00:00.000Z", PATIENT).await;
        Some(bot)
    }

    fn queue(&self, facts: u64, occurred_at: &str) {
        let sink = self.pipeline.handlers().facts().expect("facts sink");
        for member_id in 1..=facts {
            sink.record_rules_accepted(RulesAcceptedFact {
                guild_id: 22,
                member_id,
                is_bot: false,
                occurred_at,
                source_event_id: format!("22:{member_id}:{occurred_at}"),
                source: "gateway",
            });
        }
    }

    fn evicted(&self) -> u64 {
        let facts = self.pipeline.handlers().facts().expect("facts sink");
        facts.dropped_counts().expect("healthy queue").1
    }

    /// The next event of the same Discord session, through the real worker.
    async fn deliver(&mut self, received: &str, deadline: std::time::Duration) {
        self.try_deliver(received, deadline)
            .expect("a failed fact write never stops the worker");
    }

    fn try_deliver(
        &mut self,
        received: &str,
        deadline: std::time::Duration,
    ) -> Result<(), sqlx::Error> {
        self.sequence += 1;
        let checkpoint = GatewaySession {
            session_id: "fixture-session".into(),
            sequence: self.sequence,
            resume_url: "wss://gateway.discord.gg".into(),
            updated_at_ms: at(received),
        };
        self.capture
            .received(checkpoint.updated_at_ms, self.sequence == 1, false);
        tokio::task::block_in_place(|| {
            apply_dispatch(
                &tokio::runtime::Handle::current(),
                &RwLock::new(GatewayState::Armed),
                &AtomicU64::new(0),
                &Default::default(),
                &self.pipeline,
                &self.store,
                None,
                None,
                None,
                None,
                LiveInteractions::default(),
                Arc::new(tokio::sync::Notify::new()),
                Some(Box::new(ReceivedDispatch::new(Event::Resumed))),
                None,
                None,
                None,
                checkpoint,
                deadline,
                0,
                None,
                None,
                None,
                Some(&*self.liveness),
            )
        })
    }

    /// Run the job on `monday` and read the coverage of the week before it.
    async fn score(&self, monday: &str) -> String {
        run_once(
            Kind::Scorecard,
            self.db.pool(),
            &self.rest,
            "22",
            &State::scoring(Arc::clone(&self.capture)),
            at(&format!("{monday}T06:15:00.000Z")),
        )
        .await
        .expect("scorecard tick");
        sqlx::query_scalar(
            "SELECT coverage_state FROM community_scorecard_runs WHERE left(week_end, 10)=$1",
        )
        .bind(monday)
        .fetch_one(self.db.pool())
        .await
        .expect("scored week")
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement)
            .execute(self.db.pool())
            .await
            .expect("fixture statement");
    }

    async fn stored(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM community_facts")
            .fetch_one(self.db.pool())
            .await
            .expect("count facts")
    }
}

/// A database outage on Saturday, over before the week closes.
async fn saturday_outage(facts: u64) -> Option<(Bot, String)> {
    let mut bot = Bot::start().await?;
    bot.queue(facts, "2026-09-26T11:00:00.000Z");
    bot.sql("ALTER TABLE community_facts RENAME TO outage")
        .await;
    bot.deliver("2026-09-26T12:00:00.000Z", PATIENT).await;
    bot.sql("ALTER TABLE outage RENAME TO community_facts")
        .await;
    bot.deliver("2026-09-26T12:05:00.000Z", PATIENT).await;
    let kept = i64::try_from(facts - bot.evicted()).expect("small count");
    assert_eq!(bot.stored().await, kept, "the retry stored what was kept");
    bot.deliver("2026-09-28T00:00:30.000Z", PATIENT).await;
    let coverage = bot.score("2026-09-28").await;
    Some((bot, coverage))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recovered_outage_without_loss_keeps_the_week_complete() {
    let Some((bot, coverage)) = saturday_outage(3).await else {
        return;
    };
    assert_eq!(bot.evicted(), 0);
    assert_eq!(coverage, "complete");
    bot.db.close().await.expect("drop database");
}

#[tokio::test(flavor = "multi_thread")]
async fn facts_evicted_by_a_failed_write_leave_only_that_week_incomplete() {
    let Some((mut bot, coverage)) = saturday_outage(OVERFLOW).await else {
        return;
    };
    assert_eq!(bot.evicted(), 1);
    assert_eq!(coverage, "incomplete");
    bot.deliver("2026-10-05T00:00:30.000Z", PATIENT).await;
    assert_eq!(bot.score("2026-10-05").await, "complete");
    bot.db.close().await.expect("drop database");
}

#[tokio::test(flavor = "multi_thread")]
async fn facts_evicted_by_a_cancelled_write_after_the_week_closed_still_count() {
    let Some(mut bot) = Bot::start().await else {
        return;
    };
    bot.queue(OVERFLOW, "2026-09-27T23:00:00.000Z");
    let mut lock = bot.db.pool().begin().await.expect("begin");
    sqlx::query("LOCK TABLE community_facts IN EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .expect("block fact writes");
    let short = std::time::Duration::from_secs(1);
    bot.deliver("2026-09-28T00:10:00.000Z", short).await;
    lock.rollback().await.expect("unblock fact writes");
    assert_eq!(bot.evicted(), 1);
    // The other test stores a full queue. Here only the next success matters.
    let facts = bot.pipeline.handlers().facts().expect("facts sink");
    assert_eq!(facts.take().expect("healthy queue").len(), 8_192);
    bot.deliver("2026-09-28T00:11:00.000Z", PATIENT).await;
    assert_eq!(bot.score("2026-09-28").await, "incomplete");
    // The lost facts were received up to 00:10, so they may belong to this week.
    bot.deliver("2026-10-05T00:00:30.000Z", PATIENT).await;
    assert_eq!(bot.score("2026-10-05").await, "incomplete");
    bot.deliver("2026-10-12T00:00:30.000Z", PATIENT).await;
    assert_eq!(bot.score("2026-10-12").await, "complete");
    bot.db.close().await.expect("drop database");
}

/// The record changed from outside, as after an erasure, so the facts are not written.
#[tokio::test(flavor = "multi_thread")]
async fn facts_that_wait_for_a_changed_record_are_not_stored_yet() {
    let Some(mut bot) = Bot::start().await else {
        return;
    };
    bot.queue(3, "2026-09-27T23:00:00.000Z");
    bot.sql("UPDATE gateway_sessions SET verified_checkpoint = NULL")
        .await;
    bot.try_deliver("2026-09-28T00:00:30.000Z", PATIENT)
        .expect_err("the record changed");
    assert_eq!(bot.stored().await, 0);
    assert_eq!(bot.score("2026-09-28").await, "incomplete");
    bot.db.close().await.expect("drop database");
}
