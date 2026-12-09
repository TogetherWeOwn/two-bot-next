//! Production-path tests for the event voice SQL primitives: claim ordering,
//! stale/orphan selects and transitions, presence join/leave/flush, and
//! per-instance isolation. Only on the guarded disposable test service.

use time::{Duration, OffsetDateTime};
use two_bot_cutover::event_voice::{
    bind_event_voice_channel, bound_event_voice_channels, bound_event_voice_channels_for_guild,
    claim_event_voice_channel, clear_event_voice_lease, close_event_voice_spans_absent,
    mark_event_voice_orphaned, record_event_voice_join, record_event_voice_leave,
    stale_event_voice_claims,
};
use two_bot_testsupport::TestDatabase;

async fn database() -> Option<TestDatabase> {
    let url = std::env::var("TWO_TEST_DATABASE_URL").ok()?;
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .expect("disposable fixture database with the cutover migration set"),
    )
}

fn instance(offset_weeks: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + Duration::weeks(offset_weeks)
}

async fn claim(pool: &sqlx::PgPool, event_id: &str, at: OffsetDateTime, lease: &str) -> bool {
    claim_event_voice_channel(pool, event_id, at, at, None, lease)
        .await
        .expect("claim runs")
}

async fn lease_of(pool: &sqlx::PgPool, event_id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT owner_tick_lease FROM event_voice_channels WHERE event_id = $1")
        .bind(event_id)
        .fetch_one(pool)
        .await
        .expect("lease reads")
}

async fn backdate_updated(pool: &sqlx::PgPool, event_id: &str, minutes: i64) {
    sqlx::query(
        "UPDATE event_voice_channels SET updated_at = NOW() - make_interval(mins => $1::integer) \
         WHERE event_id = $2",
    )
    .bind(minutes)
    .bind(event_id)
    .execute(pool)
    .await
    .expect("backdate runs");
}

async fn span_counts(pool: &sqlx::PgPool, user_id: &str) -> (i64, i64) {
    let row: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE left_at IS NULL) \
         FROM event_voice_presence WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("span counts read");
    row
}

#[tokio::test]
async fn claims_use_confirmed_window_and_preserve_stable_identity_and_lease_age() {
    use two_bot_core::{
        scheduled_events::{EventStatus, ScheduledEvent},
        website_store::upsert_event,
    };

    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap();
    let pool = db.pool();
    let at = OffsetDateTime::from_unix_timestamp(1_793_707_200).unwrap();
    let mut event = ScheduledEvent {
        id: "200000000000000001".to_owned(),
        name: "fixture".to_owned(),
        starts_at: two_bot_core::funnel::format_iso_millis(at.unix_timestamp() * 1000),
        ends_at: None,
        channel_id: None,
        description: None,
        status: EventStatus::Scheduled,
    };
    // Claim first: fresh observation adopts the legacy instance, not its
    // unfenced mutable schedule. Losing claims never refresh the lease age.
    assert!(claim(pool, &event.id, at, "tick-a").await);
    upsert_event(
        pool,
        "100000000000000001",
        "2026-11-03T10:00:00.000Z",
        &event,
    )
    .await
    .unwrap();
    backdate_updated(pool, &event.id, 10).await;
    let before: OffsetDateTime =
        sqlx::query_scalar("SELECT updated_at FROM event_voice_channels WHERE event_id = $1")
            .bind(&event.id)
            .fetch_one(pool)
            .await
            .unwrap();
    let moved = at + Duration::hours(2);
    event.starts_at = two_bot_core::funnel::format_iso_millis(moved.unix_timestamp() * 1000);
    upsert_event(
        pool,
        "100000000000000001",
        "2026-11-03T10:01:00.000Z",
        &event,
    )
    .await
    .unwrap();
    assert!(!claim_event_voice_channel(
        pool,
        &event.id,
        at,
        at - Duration::days(1),
        Some(at),
        "tick-b"
    )
    .await
    .unwrap());
    let (identity, start, end, updated): (OffsetDateTime, OffsetDateTime, Option<OffsetDateTime>, OffsetDateTime) =
        sqlx::query_as("SELECT instance_starts_at, starts_at, ends_at, updated_at FROM event_voice_channels WHERE event_id = $1")
            .bind(&event.id).fetch_one(pool).await.unwrap();
    assert_eq!((identity, start, end, updated), (at, moved, None, before));
    assert!(
        !claim(pool, &event.id, moved, "tick-c").await,
        "reschedule cannot establish another instance"
    );
    assert!(
        bind_event_voice_channel(pool, &event.id, at, "300000000000000001")
            .await
            .unwrap()
    );
    event.status = EventStatus::Cancelled;
    upsert_event(
        pool,
        "100000000000000001",
        "2026-11-03T10:02:00.000Z",
        &event,
    )
    .await
    .unwrap();
    assert!(!claim(pool, &event.id, at, "tick-d").await);
    assert!(
        !bind_event_voice_channel(pool, &event.id, at, "300000000000000002")
            .await
            .unwrap()
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn concurrent_claims_yield_a_single_winner() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    let (won_a, won_b) = tokio::join!(
        claim_event_voice_channel(pool, "ev-2", at, at, None, "tick-a"),
        claim_event_voice_channel(pool, "ev-2", at, at, None, "tick-b"),
    );
    let (won_a, won_b) = (won_a.expect("claim runs"), won_b.expect("claim runs"));
    assert!(won_a ^ won_b, "exactly one concurrent claim wins");
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM event_voice_channels WHERE event_id = 'ev-2'")
            .fetch_one(pool)
            .await
            .expect("count reads");
    assert_eq!(rows, 1);
    db.close().await.expect("fixture teardown");
}

#[tokio::test]
async fn claims_are_isolated_per_instance() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    let at_b = instance(3);
    assert!(claim(pool, "ev-3", at, "tick-a").await);
    assert!(claim(pool, "ev-3", at_b, "tick-b").await);
    assert!(!claim(pool, "ev-3", at, "tick-c").await);
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM event_voice_channels WHERE event_id = 'ev-3'")
            .fetch_one(pool)
            .await
            .expect("count reads");
    assert_eq!(rows, 2);
    db.close().await.expect("fixture teardown");
}

#[tokio::test]
async fn stale_select_uses_lease_age_not_claim_age() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    assert!(claim(pool, "ev-stale", at, "tick-old").await);
    backdate_updated(pool, "ev-stale", 6).await;
    assert!(claim(pool, "ev-fresh", at, "tick-new").await);
    assert!(claim(pool, "ev-bound", at, "tick-bound").await);
    assert!(bind_event_voice_channel(pool, "ev-bound", at, "7701")
        .await
        .expect("bind runs"));
    // Bound but untouched for 6 minutes: excluded by the bound rule alone.
    backdate_updated(pool, "ev-bound", 6).await;
    // A row claimed long ago but re-leased just now is not stale: backdate
    // the claim instant only and leave updated_at fresh.
    assert!(claim(pool, "ev-released", at, "tick-re").await);
    sqlx::query(
        "UPDATE event_voice_channels SET created_at = NOW() - make_interval(mins => 30) \
         WHERE event_id = 'ev-released'",
    )
    .execute(pool)
    .await
    .expect("claim backdate runs");

    let stale = stale_event_voice_claims(pool, 300)
        .await
        .expect("stale select runs");
    assert_eq!(stale.len(), 1, "only the untouched old row is stale");
    assert_eq!(stale[0].0, "ev-stale");
    assert_eq!(stale[0].2.as_deref(), Some("tick-old"));
    db.close().await.expect("fixture teardown");
}

#[tokio::test]
async fn bind_wins_once_and_never_overwrites() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    assert!(claim(pool, "ev-bind", at, "tick-a").await);
    assert!(bind_event_voice_channel(pool, "ev-bind", at, "7702")
        .await
        .expect("bind runs"));
    assert!(
        !bind_event_voice_channel(pool, "ev-bind", at, "7703")
            .await
            .expect("rebind runs"),
        "a racing bind must not overwrite the live binding"
    );
    let channel: Option<String> = sqlx::query_scalar(
        "SELECT voice_channel_id FROM event_voice_channels WHERE event_id = 'ev-bind'",
    )
    .fetch_one(pool)
    .await
    .expect("channel reads");
    assert_eq!(channel.as_deref(), Some("7702"));
    db.close().await.expect("fixture teardown");
}

#[tokio::test]
async fn lease_clear_is_fenced_to_the_expected_lease() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    assert!(claim(pool, "ev-clear", at, "tick-a").await);
    assert!(
        !clear_event_voice_lease(pool, "ev-clear", at, "tick-stale-probe")
            .await
            .expect("clear runs"),
        "a stale probe must not wipe a lease it never saw"
    );
    assert_eq!(lease_of(pool, "ev-clear").await.as_deref(), Some("tick-a"));
    assert!(clear_event_voice_lease(pool, "ev-clear", at, "tick-a")
        .await
        .expect("clear runs"));
    assert_eq!(lease_of(pool, "ev-clear").await, None);
    db.close().await.expect("fixture teardown");
}

#[tokio::test]
async fn bound_select_skips_orphaned_rows() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    assert!(claim(pool, "ev-live", at, "tick-a").await);
    assert!(bind_event_voice_channel(pool, "ev-live", at, "7711")
        .await
        .expect("bind runs"));
    assert!(claim(pool, "ev-gone", at, "tick-b").await);
    assert!(bind_event_voice_channel(pool, "ev-gone", at, "7712")
        .await
        .expect("bind runs"));
    mark_event_voice_orphaned(pool, "ev-gone", at)
        .await
        .expect("orphan runs");
    let bound = bound_event_voice_channels(pool)
        .await
        .expect("bound select runs");
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].0, "ev-live");
    assert_eq!(bound[0].2, "7711");
    db.close().await.expect("fixture teardown");
}

#[tokio::test]
async fn guild_bindings_list_only_live_bound_channels() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    for event in ["ev-gb-live", "ev-gb-gone", "ev-gb-open", "ev-gb-foreign"] {
        assert!(claim(pool, event, at, "tick-a").await);
    }
    assert!(bind_event_voice_channel(pool, "ev-gb-live", at, "7761")
        .await
        .expect("bind runs"));
    assert!(bind_event_voice_channel(pool, "ev-gb-gone", at, "7762")
        .await
        .expect("bind runs"));
    mark_event_voice_orphaned(pool, "ev-gb-gone", at)
        .await
        .expect("orphan runs");
    assert!(bind_event_voice_channel(pool, "ev-gb-foreign", at, "7763")
        .await
        .expect("bind runs"));
    for (guild, event) in [
        ("100", "ev-gb-live"),
        ("100", "ev-gb-gone"),
        ("100", "ev-gb-open"),
        ("200", "ev-gb-foreign"),
    ] {
        sqlx::query(
            "INSERT INTO scheduled_events (guild_id, event_id, name, starts_at, updated_at) \
             VALUES ($1, $2, 'show', '2026-11-01T20:00:00.000Z', '2026-10-22T00:00:00.000Z')",
        )
        .bind(guild)
        .bind(event)
        .execute(pool)
        .await
        .expect("mirror seeds");
    }
    let bindings = bound_event_voice_channels_for_guild(pool, "100")
        .await
        .expect("guild bindings read");
    assert_eq!(bindings.len(), 1, "only the live bound row of guild 100");
    assert_eq!(bindings[0].0, "ev-gb-live");
    assert_eq!(bindings[0].2, "7761");
    let foreign = bound_event_voice_channels_for_guild(pool, "200")
        .await
        .expect("foreign guild bindings read");
    assert_eq!(foreign.len(), 1);
    assert_eq!(foreign[0].0, "ev-gb-foreign");
    db.close().await.expect("fixture teardown");
}

#[tokio::test]
async fn close_absent_stamps_only_the_missing_members() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let at = instance(2);
    assert!(claim(pool, "ev-absent", at, "tick-a").await);
    assert!(bind_event_voice_channel(pool, "ev-absent", at, "7771")
        .await
        .expect("bind runs"));
    for user in ["3111", "3112", "3113"] {
        record_event_voice_join(pool, "7771", user)
            .await
            .expect("join runs");
    }
    // One member left earlier through the packet path: their closed span is
    // history the repair must not touch.
    record_event_voice_leave(pool, "7771", "3113")
        .await
        .expect("leave runs");
    let closed = close_event_voice_spans_absent(pool, "ev-absent", at, &["3111".to_owned()])
        .await
        .expect("close-absent runs");
    assert_eq!(closed, 1, "only the absent member with an open span closes");
    assert_eq!(span_counts(pool, "3111").await, (1, 1));
    assert_eq!(span_counts(pool, "3112").await, (1, 0));
    assert_eq!(span_counts(pool, "3113").await, (1, 0));
    // Nobody present closes every remaining open span of the instance.
    let closed_all = close_event_voice_spans_absent(pool, "ev-absent", at, &[])
        .await
        .expect("empty close-absent runs");
    assert_eq!(closed_all, 1);
    assert_eq!(span_counts(pool, "3111").await, (1, 0));
    db.close().await.expect("fixture teardown");
}
