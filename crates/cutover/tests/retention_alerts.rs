//! When a retention run raises an alert (#3310).

use std::time::Duration;

use sqlx::PgPool;
use two_bot_cutover::retention::{
    handle_guild_delete, request_user_deletion, run_retention, run_retention_with_cutover,
    RetentionMode, RetentionReport, V12Cutover,
};
use two_bot_cutover::retention_alerts::claim;
use two_bot_testsupport::TestDatabase;

const HELD: &str = "111111111111111111";
const LEFT: &str = "555555555555555555";
const ALSO_LEFT: &str = "666666666666666666";

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the retention database suite"
        );
        eprintln!("SKIP retention alerts: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"));
    Some(db.await.unwrap())
}

/// The bot was removed from `guild`, and the purge has `left` until its deadline.
async fn removed(pool: &PgPool, guild: &str, left: &str) {
    assert!(handle_guild_delete(pool, guild, None).await.unwrap());
    due_in(pool, guild, left).await;
}

async fn due_in(pool: &PgPool, guild: &str, left: &str) {
    sqlx::query(
        "UPDATE retention_guild_purge_queue
         SET enqueued_at = clock_timestamp() - interval '72 hours' + $2::interval
         WHERE guild_id = $1",
    )
    .bind(guild)
    .bind(left)
    .execute(pool)
    .await
    .unwrap();
}

/// One run. The bot may still be in [`HELD`].
async fn run(pool: &PgPool) -> RetentionReport {
    let out = |guilds: &[String]| guilds.iter().filter(|id| *id != HELD).cloned().collect();
    run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out)
        .await
        .unwrap()
}

/// The bodies of the alerts that this run raised.
async fn raised(pool: &PgPool) -> Vec<(i64, i64)> {
    run(pool).await;
    sqlx::query_as(
        "DELETE FROM retention_alerts RETURNING guild_purges_unconfirmed, guild_purges_overdue",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn each_new_problem_raises_one_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LEFT, "71 hours").await;
    removed(pool, ALSO_LEFT, "1 minute").await;
    assert_eq!(raised(pool).await, [], "purged on time");

    removed(pool, HELD, "71 hours").await;
    assert_eq!(raised(pool).await, [(1, 0)]);
    assert_eq!(raised(pool).await, [], "no repeat");
    removed(pool, LEFT, "-1 minute").await;
    assert_eq!(raised(pool).await, [(1, 1)], "purged late");
    assert_eq!(raised(pool).await, [], "no repeat");
    due_in(pool, HELD, "-1 minute").await;
    removed(pool, LEFT, "-1 minute").await;
    assert_eq!(raised(pool).await, [(1, 2)]);
    assert_eq!(raised(pool).await, [], "no repeat");

    run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(raised(pool).await, [], "the held purge finished, no news");
    removed(pool, LEFT, "-1 minute").await;
    assert_eq!(raised(pool).await, [(0, 1)]);
    removed(pool, HELD, "71 hours").await;
    assert_eq!(raised(pool).await, [(1, 0)], "a new removal is new");
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_return_that_is_being_recorded_neither_waits_nor_raises_an_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, HELD, "71 hours").await;
    let mut cancellation = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM retention_guild_purge_queue")
        .execute(&mut *cancellation)
        .await
        .unwrap();
    // A run gives up on a lock after five seconds, so a run that waits takes longer.
    let run = tokio::time::timeout(Duration::from_secs(4), raised(pool)).await;
    assert_eq!(run.expect("the run does not wait"), []);
    cancellation.rollback().await.unwrap();
    assert_eq!(raised(pool).await, [(1, 0)], "the cancellation failed");
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_run_that_fails_still_raises_the_alert_for_a_late_purge() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LEFT, "-1 minute").await;
    sqlx::query("ALTER TABLE presence_probe RENAME TO out_of_order")
        .execute(pool)
        .await
        .unwrap();
    run_retention(pool, RetentionMode::Execute)
        .await
        .unwrap_err();
    let alerts: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT guild_purges_unconfirmed, guild_purges_overdue FROM retention_alerts",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(alerts, [(0, 1)]);
    db.close().await.unwrap();
}

#[tokio::test]
async fn deletions_go_on_when_no_alert_can_be_recorded() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, LEFT, "-1 minute").await;
    removed(pool, HELD, "71 hours").await;
    request_user_deletion(pool, HELD, "444444444444444444")
        .await
        .unwrap();
    sqlx::query("ALTER TABLE retention_alerts RENAME TO missing")
        .execute(pool)
        .await
        .unwrap();
    let report = run(pool).await;
    assert_eq!(report.deletions_completed, 1);
    assert_eq!(report.guild_purges_unconfirmed, 1);
    let queued: Vec<String> =
        sqlx::query_scalar("SELECT guild_id FROM retention_guild_purge_queue")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(queued, [HELD]);

    sqlx::query("ALTER TABLE missing RENAME TO retention_alerts")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(raised(pool).await, [(1, 1)], "the next run raises both");
    db.close().await.unwrap();
}

/// A purge without a trace of its deadline could never be found late.
#[tokio::test]
async fn a_purge_waits_while_its_deadline_cannot_be_stored() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    const QUEUED: &str = "SELECT enqueued_at::text FROM retention_guild_purge_queue";
    removed(pool, LEFT, "-1 minute").await;
    request_user_deletion(pool, HELD, "444444444444444444")
        .await
        .unwrap();
    let since: String = sqlx::query_scalar(QUEUED).fetch_one(pool).await.unwrap();
    sqlx::query("ALTER TABLE retention_finished_purges RENAME TO missing")
        .execute(pool)
        .await
        .unwrap();
    let report = run(pool).await;
    assert_eq!(report.deletions_completed, 1);
    assert_eq!(report.guild_purges_failed, 1);
    assert_eq!(report.guild_purges_overdue, 1);
    let still: String = sqlx::query_scalar(QUEUED).fetch_one(pool).await.unwrap();
    assert_eq!(still, since, "the original time is kept");

    sqlx::query("ALTER TABLE missing RENAME TO retention_finished_purges")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(raised(pool).await, [(0, 1)], "the next run finishes it");
    let queued = sqlx::query_scalar::<_, String>(QUEUED).fetch_optional(pool);
    assert_eq!(queued.await.unwrap(), None);
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_alert_is_leased_to_one_delivery() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    removed(pool, HELD, "-1 minute").await;
    run(pool).await;
    let (one, other) = tokio::join!(claim(pool, None), claim(pool, None));
    let bodies: Vec<String> = [one.unwrap(), other.unwrap()]
        .iter()
        .flatten()
        .map(two_bot_cutover::retention_alerts::DueAlert::body)
        .collect();
    let body = r#"{"guild_purges_unconfirmed":1,"guild_purges_overdue":1}"#;
    assert_eq!(bodies, [body]);
    db.close().await.unwrap();
}
