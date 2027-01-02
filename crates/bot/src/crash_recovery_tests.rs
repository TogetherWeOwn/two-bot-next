//! Kill the bot at every save and every Discord change of its feed, schedule
//! and reminder jobs, restart it and count what a member sees.

#[allow(dead_code)] // The jobs here need only part of the shared harness.
#[path = "../../discord/tests/support/crash.rs"]
mod crash;

use std::sync::Arc;

use two_bot_core::rsvp::{RsvpRecord, RsvpStatus};
use two_bot_core::scheduled_events::{normalize_event, RawScheduledEvent};
use two_bot_core::{
    feeds::FeedKind, format_iso_ms, get_scheduled, put_scheduled, rsvp_store::put_rsvp,
    send_admission::PgSendAdmission, website_store::replace_events, ScheduledWrite,
};

use self::crash::{sweep, Lane, Outcome, Process, Work, TOKEN};
use super::*;

const GUILD: &str = "1550102030405060801";
const CHANNEL: &str = "1550102030405060802";
const STAFF: &str = "1550102030405060811";
const MEMBER: &str = "1550102030405060821";
const EVENT: &str = "1550102030405060841";

static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("../cutover/migrations");

fn executor(process: &Process) -> ActionExecutor {
    let lane = PgSendAdmission::new(process.pool.clone(), TOKEN).unwrap();
    ActionExecutor::with_admission(
        TOKEN.to_owned(),
        Some(process.discord.clone()),
        Arc::new(lane),
    )
    .unwrap()
}

fn now_ms() -> u64 {
    u64::try_from(now_millis_for_test()).unwrap()
}

/// The supervised job, which posts due messages and then event reminders.
fn schedule_tick(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let rest = executor(&process);
        let _ = crate::scheduled_jobs::tick(&process.pool, &rest, GUILD, now_ms).await;
    })
}

async fn seed_schedule(pool: &PgPool, interval_seconds: Option<i64>) {
    let now = format_iso_ms(now_ms());
    let row = ScheduledWrite {
        id: "daily".into(),
        guild_id: GUILD.into(),
        channel_id: CHANNEL.into(),
        body: "Test message".into(),
        next_run_at: now.clone(),
        interval_seconds,
        enabled: true,
        created_by: STAFF.into(),
        created_at: now.clone(),
        updated_by: STAFF.into(),
        updated_at: now,
    };
    assert!(put_scheduled(pool, &row).await.unwrap());
}

/// `wanted` posts, or fewer with the schedule marked for an operator.
async fn judge_schedule(pool: &PgPool, discord: &crash::Discord, wanted: usize) -> Outcome {
    let row = get_scheduled(pool, GUILD, "daily").await.unwrap();
    let held = row.is_some_and(|row| row.delivery_uncertain);
    Outcome::of(discord.visible(CHANNEL).len(), wanted, held)
}

const SCHEDULE_TIMES: &[(&str, &[&str])] =
    &[("scheduled_messages", &["next_run_at", "claimed_at"])];

static SCHEDULE_ONCE: Lane = Lane {
    name: "schedule_once",
    aged: SCHEDULE_TIMES,
    seed: |pool, _| Box::pin(seed_schedule(pool, None)),
    act: schedule_tick,
    recover: schedule_tick,
    settle: None,
    judge: |pool, discord| Box::pin(judge_schedule(pool, discord, 1)),
    twice: false,
};

#[tokio::test]
async fn schedule_once() {
    let test = "feed_jobs::crash_recovery::schedule_once";
    if let Some(sweep) = sweep(&SCHEDULE_ONCE, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Held]);
        assert!(!sweep.blocks_lane);
    }
}

/// Comes due again before the last restart, an hour later.
static SCHEDULE_HOURLY: Lane = Lane {
    name: "schedule_hourly",
    aged: SCHEDULE_TIMES,
    seed: |pool, _| Box::pin(seed_schedule(pool, Some(3_600))),
    act: schedule_tick,
    recover: schedule_tick,
    settle: None,
    judge: |pool, discord| Box::pin(judge_schedule(pool, discord, 2)),
    twice: false,
};

#[tokio::test]
async fn schedule_hourly() {
    let test = "feed_jobs::crash_recovery::schedule_hourly";
    if let Some(sweep) = sweep(&SCHEDULE_HOURLY, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Held]);
        assert!(!sweep.blocks_lane);
    }
}

static REMINDER: Lane = Lane {
    name: "event_reminder",
    aged: &[
        ("scheduled_events", &["starts_at"]),
        ("automation_audit_log", &["created_at"]),
    ],
    seed: |pool, _| {
        Box::pin(async move {
            let now = now_ms();
            let event = normalize_event(&RawScheduledEvent {
                id: Some(EVENT.into()),
                name: Some("Test event".into()),
                scheduled_start_time: Some(format_iso_ms(now + 600_000)),
                scheduled_end_time: None,
                channel_id: Some(CHANNEL.into()),
                description: None,
                status: Some(1),
            })
            .unwrap();
            replace_events(pool, GUILD, &format_iso_ms(now), &[event])
                .await
                .unwrap();
            let going = RsvpRecord {
                guild_id: GUILD.into(),
                event_id: EVENT.into(),
                user_id: MEMBER.into(),
                status: RsvpStatus::Going,
                responded_at: format_iso_ms(now - 60_000),
            };
            put_rsvp(pool, &going).await.unwrap();
        })
    },
    act: schedule_tick,
    recover: schedule_tick,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let tried: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM automation_audit_log WHERE action LIKE 'rsvp.reminder%')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            Outcome::of(discord.visible(CHANNEL).len(), 1, tried)
        })
    },
    twice: false,
};

#[tokio::test]
async fn event_reminder() {
    let test = "feed_jobs::crash_recovery::event_reminder";
    if let Some(sweep) = sweep(&REMINDER, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Held]);
        assert!(!sweep.blocks_lane);
    }
}

struct OneItem;
impl FeedFetch for OneItem {
    fn fetch(&self, _feed: FeedRelay) -> FetchFuture {
        Box::pin(async {
            Ok(vec![FeedItem {
                key: "item-1".into(),
                title: "Test item".into(),
                url: "https://example.org/item-1".into(),
                published_at: None,
            }])
        })
    }
}

fn feed_poll(process: Process) -> Work<'static, ()> {
    Box::pin(async move {
        let rest = executor(&process);
        let _ = FeedPoller::default()
            .run_once(&process.pool, &rest, GUILD, &OneItem)
            .await;
    })
}

static FEED: Lane = Lane {
    name: "feed_item",
    aged: &[("feed_deliveries", &["claimed_at", "first_seen_at"])],
    seed: |pool, _| {
        Box::pin(async move {
            let feed = FeedRelay {
                id: "feed".into(),
                guild_id: GUILD.into(),
                channel_id: CHANNEL.into(),
                kind: FeedKind::Rss,
                source: "https://example.org/feed.xml".into(),
                enabled: true,
                last_checked_at: None,
                created_by: STAFF.into(),
                created_at: 1,
                updated_at: 1,
            };
            store::add_feed(pool, &feed).await.unwrap();
        })
    },
    act: feed_poll,
    recover: feed_poll,
    settle: None,
    judge: |pool, discord| {
        Box::pin(async move {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM feed_deliveries WHERE state = 'pending')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            Outcome::of(discord.visible(CHANNEL).len(), 1, held)
        })
    },
    twice: false,
};

#[tokio::test]
async fn feed_item() {
    let test = "feed_jobs::crash_recovery::feed_item";
    if let Some(sweep) = sweep(&FEED, test, &MIGRATIONS).await {
        sweep.assert_only(&[Outcome::Once, Outcome::Held]);
        assert_eq!(sweep.after_another_kill(), Outcome::Once);
        assert!(!sweep.blocks_lane);
    }
}
