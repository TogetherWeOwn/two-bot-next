//! A deadline that passes while a run is working is a missed deadline (#3310).
//!
//! Each case makes work due shortly after the run starts. The run then waits in
//! its last look at the servers, right before the commit, until that moment has
//! passed.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sqlx::PgPool;
use two_bot_cutover::retention::{
    handle_guild_delete, request_user_deletion, run_retention_with_cutover, RetentionMode,
    RetentionReport, V12Cutover,
};
use two_bot_testsupport::TestDatabase;

const LATE: &str = "111111111111111111";
const ON_TIME: &str = "555555555555555555";
const MEMBER: &str = "444444444444444444";
const SOON: Duration = Duration::from_secs(5);

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the retention database suite"
        );
        eprintln!("SKIP retention deadline: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"));
    Some(db.await.unwrap())
}

async fn member_of(pool: &PgPool, guild: &str) {
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
        .bind(guild)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
}

async fn removed(pool: &PgPool, guild: &str) {
    member_of(pool, guild).await;
    assert!(handle_guild_delete(pool, guild, None).await.unwrap());
}

/// When the work is due: not before the first moment, and by the second.
type Due = (Instant, Instant);

const PURGE_DUE_IN: &str = "UPDATE retention_guild_purge_queue
     SET enqueued_at = clock_timestamp() - interval '72 hours' + make_interval(secs => $2)
     WHERE guild_id = $1";
const REQUEST_DUE_IN: &str = "UPDATE retention_deletion_requests
     SET requested_at = clock_timestamp() - interval '72 hours' + make_interval(secs => $2)
     WHERE guild_id = $1";

async fn due_in(pool: &PgPool, sql: &'static str, guild: &str, left: Duration) -> Due {
    let before = Instant::now();
    let updated = sqlx::query(sql)
        .bind(guild)
        .bind(left.as_secs_f64())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    (before + left, Instant::now() + left)
}

/// A run that starts before `due` and commits after it.
async fn run_across(pool: &PgPool, due: Due, bot_is_out: bool) -> RetentionReport {
    let looks = AtomicUsize::new(0);
    let look = |guilds: &[String]| -> HashSet<String> {
        if looks.fetch_add(1, Ordering::SeqCst) == 0 {
            assert!(Instant::now() < due.0, "the run started on time");
            // A run gives up three seconds after its last look, so most of the wait is here.
            let spare = due.0 - Duration::from_secs(2);
            std::thread::sleep(spare.saturating_duration_since(Instant::now()));
        } else {
            std::thread::sleep(due.1.saturating_duration_since(Instant::now()));
        }
        guilds.iter().filter(|_| bot_is_out).cloned().collect()
    };
    let report =
        run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), look)
            .await
            .unwrap();
    assert_eq!(looks.into_inner(), 2);
    report
}

/// Member rows and queued purges that are left.
async fn left(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM members), (SELECT count(*) FROM retention_guild_purge_queue)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The counts of every alert, oldest first, and whether it can go out now.
async fn alerts(pool: &PgPool) -> Vec<(i64, i64, bool)> {
    sqlx::query_as(
        "SELECT guild_purges_unconfirmed, guild_purges_overdue, next_attempt_at <= clock_timestamp()
         FROM retention_alerts ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_purge_that_finishes_late_is_reported_and_one_on_time_is_not() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LATE).await;
    removed(pool, ON_TIME).await;
    due_in(pool, PURGE_DUE_IN, ON_TIME, Duration::from_secs(60)).await;
    let due = due_in(pool, PURGE_DUE_IN, LATE, SOON).await;
    let report = run_across(pool, due, true).await;
    assert_eq!(report.guild_rows_purged, 2);
    assert_eq!(left(pool).await, (0, 0));
    assert_eq!(report.guild_purges_overdue, 1, "no later run can see it");
    assert_eq!(alerts(pool).await, [(0, 1, true)]);
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_held_purge_is_reported_by_the_run_in_which_its_deadline_passes() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    const SINCE: &str = "SELECT enqueued_at::text FROM retention_guild_purge_queue";
    removed(pool, LATE).await;
    let due = due_in(pool, PURGE_DUE_IN, LATE, SOON).await;
    let since: String = sqlx::query_scalar(SINCE).fetch_one(pool).await.unwrap();
    let report = run_across(pool, due, false).await;
    assert_eq!(report.guild_purges_unconfirmed, 1);
    assert_eq!(left(pool).await, (1, 1));
    let still: String = sqlx::query_scalar(SINCE).fetch_one(pool).await.unwrap();
    assert_eq!(still, since, "the original time is kept");
    assert_eq!(report.guild_purges_overdue, 1);
    assert_eq!(alerts(pool).await, [(1, 1, true)]);
    let held = |_: &[String]| HashSet::new();
    run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), held)
        .await
        .unwrap();
    assert_eq!(alerts(pool).await, [(1, 1, true)], "no repeat");
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_member_request_that_finishes_late_is_reported_and_one_on_time_is_not() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for guild in [LATE, ON_TIME] {
        member_of(pool, guild).await;
        request_user_deletion(pool, guild, MEMBER).await.unwrap();
    }
    due_in(pool, REQUEST_DUE_IN, ON_TIME, Duration::from_secs(60)).await;
    let due = due_in(pool, REQUEST_DUE_IN, LATE, SOON).await;
    let report = run_across(pool, due, true).await;
    assert_eq!(report.deletions_completed, 2);
    assert_eq!(left(pool).await, (0, 0));
    assert_eq!(report.deletions_overdue, 1, "no later run can see it");
    db.close().await.unwrap();
}

/// The run that completed a request late may have ended before anybody read its report.
#[tokio::test]
async fn later_runs_report_a_late_member_request_for_an_hour() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for guild in [LATE, ON_TIME] {
        request_user_deletion(pool, guild, MEMBER).await.unwrap();
    }
    let overdue = async || {
        let out = |guilds: &[String]| guilds.iter().cloned().collect();
        let mode = RetentionMode::Execute;
        let run = run_retention_with_cutover(pool, mode, V12Cutover::default(), out);
        run.await.unwrap().deletions_overdue
    };
    assert_eq!(overdue().await, 0);
    // One second after the deadline and one second before it.
    sqlx::query(
        "UPDATE retention_deletion_requests SET requested_at = completed_at
         - interval '72 hours' - make_interval(secs => CASE guild_id WHEN $1 THEN 1 ELSE -1 END)",
    )
    .bind(LATE)
    .execute(pool)
    .await
    .unwrap();
    for (minutes_later, late) in [(0, 1), (59, 1), (2, 0)] {
        sqlx::query(
            "UPDATE retention_deletion_requests SET
             requested_at = requested_at - make_interval(mins => $1),
             completed_at = completed_at - make_interval(mins => $1)",
        )
        .bind(minutes_later)
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(overdue().await, late);
    }
    db.close().await.unwrap();
}

/// The last DELETE waits for a cancellation that fails in the end. That wait passes
/// once. Counted twice, it would make this purge late.
#[tokio::test]
async fn a_purge_on_time_after_a_lock_wait_raises_no_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, ON_TIME).await;
    let due = due_in(pool, PURGE_DUE_IN, ON_TIME, Duration::from_secs(5)).await;
    let mut cancellation = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM retention_guild_purge_queue FOR UPDATE")
        .execute(&mut *cancellation)
        .await
        .unwrap();
    let wait = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        cancellation.rollback().await.unwrap();
    };
    let out = |guilds: &[String]| guilds.iter().cloned().collect();
    let run = run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out);
    let (report, ()) = tokio::join!(run, wait);
    assert!(Instant::now() < due.0, "the run ended on time");
    let report = report.unwrap();
    assert_eq!(report.guild_rows_purged, 1);
    assert_eq!(report.guild_purges_overdue, 0);
    assert_eq!(alerts(pool).await, []);
    db.close().await.unwrap();
}
