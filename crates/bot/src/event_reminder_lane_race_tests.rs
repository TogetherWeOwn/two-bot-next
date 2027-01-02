//! Regression tests for issue #3830: when another request takes the send
//! lane right after the reminder attempt is saved and before the POST reaches
//! Discord, the claim is given back so a later run sends the reminder. Any
//! failure that may have reached Discord keeps the claim and is never retried.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use serde_json::json;
use two_bot_core::{
    event_reminder_store::{begin_event_reminder_delivery, due_event_reminders, EventReminder},
    rsvp::{RsvpRecord, RsvpStatus},
    rsvp_store::put_rsvp,
    scheduled_events::{EventStatus, ScheduledEvent},
    send_admission::{
        AdmissionError, AdmissionPermit, ClaimFuture, PgSendAdmission, SendAdmission, TokenKey,
    },
    website_store::replace_events,
};
use two_bot_discord::repost::{give_back_event_reminder, NotPosted};
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::discord_test_common::{MockRest, ScriptedResponse};

const GUILD: &str = "3333";
const EVENT: &str = "1546451670500642999";
const CHANNEL: &str = "1546451670500642111";
const MEMBER: &str = "1546451670500642888";
const FIXTURE_BOT: &str = "synthetic-reminder-lane-race-bot";
const T0: u64 = 1_790_000_000_000;
const START: u64 = T0 + 600_000;

async fn fixture() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded disposable database"
        );
        eprintln!("SKIP event reminder lane race: TWO_TEST_DATABASE_URL is not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable database"),
    )
}

async fn seed_event(pool: &PgPool, starts_at: u64, read_at: u64) {
    let event = ScheduledEvent {
        id: EVENT.to_owned(),
        name: "Games night".to_owned(),
        starts_at: format_iso_ms(starts_at),
        ends_at: None,
        channel_id: Some(CHANNEL.to_owned()),
        description: None,
        status: EventStatus::Scheduled,
    };
    assert!(
        replace_events(pool, GUILD, &format_iso_ms(read_at), &[event])
            .await
            .expect("store scheduled event")
            .is_none()
    );
}

async fn seed_due_event(pool: &PgPool) {
    seed_event(pool, START, T0).await;
    put_rsvp(
        pool,
        &RsvpRecord {
            guild_id: GUILD.to_owned(),
            event_id: EVENT.to_owned(),
            user_id: MEMBER.to_owned(),
            status: RsvpStatus::Going,
            responded_at: format_iso_ms(T0),
        },
    )
    .await
    .expect("store attendee");
}

async fn candidate(pool: &PgPool, now: u64) -> EventReminder {
    let mut due = due_event_reminders(pool, GUILD, now)
        .await
        .expect("read due reminder");
    assert_eq!(due.len(), 1);
    due.pop().expect("one due reminder")
}

async fn count_actions(pool: &PgPool, action: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM automation_audit_log WHERE guild_id = $1 AND action = $2",
    )
    .bind(GUILD)
    .bind(action)
    .fetch_one(pool)
    .await
    .expect("count audit rows")
}

async fn audits(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT action, outcome FROM automation_audit_log
          WHERE guild_id = $1 AND target_key = $2 ORDER BY action",
    )
    .bind(GUILD)
    .bind(EVENT)
    .fetch_all(pool)
    .await
    .expect("read audit rows")
}

/// Wraps the real send lane and lets another request take it right after the
/// reminder claim is saved and before the POST calls `admit`.
#[derive(Clone)]
struct TakeLaneBeforePost {
    pool: PgPool,
    lane: PgSendAdmission,
    calls: Arc<AtomicUsize>,
    held: Arc<Mutex<Option<AdmissionPermit>>>,
}

impl std::fmt::Debug for TakeLaneBeforePost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TakeLaneBeforePost")
            .field("lane", &self.lane)
            .field("calls", &self.calls)
            .finish_non_exhaustive()
    }
}

impl TakeLaneBeforePost {
    async fn release_held(&self) {
        let permit = self.held.lock().expect("held permit").take();
        if let Some(permit) = permit {
            permit
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("free the lane");
        }
    }
}

impl SendAdmission for TakeLaneBeforePost {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> ClaimFuture<'_> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 1 {
                assert_eq!(
                    (
                        count_actions(&self.pool, "rsvp.reminder_attempt").await,
                        count_actions(&self.pool, "rsvp.reminder_start").await,
                    ),
                    (1, 1),
                    "claim must be committed before the competing request takes the lane"
                );
                let other = self.lane.admit().await.expect("other request takes lane");
                *self.held.lock().expect("held permit") = Some(other);
                let refused = self.lane.admit().await;
                assert!(matches!(refused, Err(AdmissionError::Blocked)));
                return refused;
            }
            self.lane.admit().await
        })
    }
}

/// A real proof for `event`: the send lane refuses before reaching Discord.
async fn refused_reminder(pool: &PgPool, event: &EventReminder) -> NotPosted {
    crate::gateway::ensure_crypto_provider();
    let lane = PgSendAdmission::new(pool.clone(), FIXTURE_BOT).expect("send lane");
    let nowhere = Some("http://127.0.0.1:9".to_owned());
    let nonce = format!(
        "r-{:x}",
        std::time::UNIX_EPOCH
            .elapsed()
            .unwrap_or_default()
            .as_nanos()
            & u128::from(u64::MAX)
    );
    ActionExecutor::with_admission(FIXTURE_BOT.to_owned(), nowhere, Arc::new(lane))
        .expect("governed executor")
        .sending_if(|| false)
        .post_event_reminder(
            CHANNEL,
            "text",
            &nonce,
            GUILD,
            &event.event_id,
            &event.starts_at,
        )
        .await
        .expect_err("refused post")
        .not_posted
        .expect("send-lane refusal proof")
}

/// A claim given back leaves nothing behind when it wrote the retained fact,
/// and leaves the retained fact alone when an earlier start shares it (even at
/// the exact same millisecond).
#[tokio::test]
async fn a_claim_given_back_can_be_claimed_again_and_an_earlier_start_cannot() {
    let Some(db) = fixture().await else { return };
    let pool = db.pool();
    seed_due_event(pool).await;
    let first = candidate(pool, T0).await;
    for _ in 0..2 {
        assert!(begin_event_reminder_delivery(pool, GUILD, &first, T0)
            .await
            .expect("claim first start"));
        let proof = refused_reminder(pool, &first).await;
        assert!(give_back_event_reminder(pool, GUILD, &first, proof)
            .await
            .expect("give back first start"));
        assert_eq!(
            (
                count_actions(pool, "rsvp.reminder_attempt").await,
                count_actions(pool, "rsvp.reminder_start").await,
            ),
            (0, 0)
        );
    }
    assert!(begin_event_reminder_delivery(pool, GUILD, &first, T0)
        .await
        .expect("reclaim first start"));

    // Same millisecond as the first claim.
    seed_event(pool, START - 60_000, T0).await;
    let same_ms = candidate(pool, T0).await;
    assert!(begin_event_reminder_delivery(pool, GUILD, &same_ms, T0)
        .await
        .expect("claim second start at same timestamp"));
    let proof = refused_reminder(pool, &same_ms).await;
    assert!(give_back_event_reminder(pool, GUILD, &same_ms, proof)
        .await
        .expect("give back second start at same timestamp"));
    assert_eq!(
        (
            count_actions(pool, "rsvp.reminder_attempt").await,
            count_actions(pool, "rsvp.reminder_start").await,
        ),
        (1, 1)
    );

    // Later millisecond than the first claim.
    seed_event(pool, START - 120_000, T0 + 1).await;
    let later = candidate(pool, T0 + 1).await;
    assert!(begin_event_reminder_delivery(pool, GUILD, &later, T0 + 1)
        .await
        .expect("claim third start"));
    let wrong_proof = refused_reminder(pool, &first).await;
    assert!(!give_back_event_reminder(pool, GUILD, &later, wrong_proof)
        .await
        .expect("mismatched proof rejected"));
    assert_eq!(count_actions(pool, "rsvp.reminder_start").await, 2);
    let proof = refused_reminder(pool, &later).await;
    assert!(give_back_event_reminder(pool, GUILD, &later, proof)
        .await
        .expect("give back third start"));
    assert_eq!(
        (
            count_actions(pool, "rsvp.reminder_attempt").await,
            count_actions(pool, "rsvp.reminder_start").await,
        ),
        (1, 1)
    );

    seed_event(pool, START, T0 + 2).await;
    assert!(!begin_event_reminder_delivery(pool, GUILD, &first, T0 + 2)
        .await
        .expect("first start stays blocked"));
    db.close().await.expect("verified teardown");
}

/// Another request takes the real send lane between the saved attempt and the
/// POST. The first run gives the attempt back without posting; once the lane
/// is free, the next run sends the reminder exactly once.
#[tokio::test]
async fn a_reminder_refused_by_the_send_lane_goes_out_in_a_later_run() {
    let Some(db) = fixture().await else { return };
    let pool = db.pool();
    seed_due_event(pool).await;
    crate::gateway::ensure_crypto_provider();
    let discord = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9001"}))).await;
    let lane = PgSendAdmission::new(pool.clone(), FIXTURE_BOT).expect("send lane");
    let racing = TakeLaneBeforePost {
        pool: pool.clone(),
        lane,
        calls: Arc::default(),
        held: Arc::default(),
    };
    let rest = ActionExecutor::with_admission(
        FIXTURE_BOT.to_owned(),
        Some(discord.origin()),
        Arc::new(racing.clone()),
    )
    .expect("governed executor");

    tick(pool, &rest, GUILD, || T0).await.expect("first run");
    assert!(
        racing.held.lock().expect("held permit").is_some(),
        "test must take the lane between the saved attempt and the post"
    );
    assert!(discord.requests().is_empty(), "lane refusal never sends");
    assert_eq!(audits(pool).await, [], "refused attempt is given back");

    racing.release_held().await;
    tick(pool, &rest, GUILD, || T0).await.expect("second run");
    tick(pool, &rest, GUILD, || T0).await.expect("third run");
    assert_eq!(discord.requests().len(), 1, "reminder is sent once");
    assert_eq!(
        audits(pool).await,
        [
            ("rsvp.reminder".to_owned(), "posted".to_owned()),
            ("rsvp.reminder_attempt".to_owned(), "unknown".to_owned()),
            ("rsvp.reminder_start".to_owned(), "claimed".to_owned()),
        ]
    );
    discord.shutdown().await;
    db.close().await.expect("verified teardown");
}

/// An uncertain POST failure may have reached Discord, so its claim is kept
/// and later runs never retry it.
#[tokio::test]
async fn an_uncertain_post_failure_is_not_given_back_or_retried() {
    let Some(db) = fixture().await else { return };
    let pool = db.pool();
    seed_due_event(pool).await;
    crate::gateway::ensure_crypto_provider();
    let discord = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let lane = PgSendAdmission::new(pool.clone(), FIXTURE_BOT).expect("send lane");
    let rest = ActionExecutor::with_admission(
        FIXTURE_BOT.to_owned(),
        Some(discord.origin()),
        Arc::new(lane),
    )
    .expect("governed executor");

    tick(pool, &rest, GUILD, || T0).await.expect("first run");
    tick(pool, &rest, GUILD, || T0).await.expect("second run");
    assert_eq!(discord.requests().len(), 1, "uncertain send never retries");
    assert_eq!(
        audits(pool).await,
        [
            ("rsvp.reminder".to_owned(), "delivery_uncertain".to_owned()),
            ("rsvp.reminder_attempt".to_owned(), "unknown".to_owned()),
            ("rsvp.reminder_start".to_owned(), "claimed".to_owned()),
        ]
    );
    discord.shutdown().await;
    db.close().await.expect("verified teardown");
}
