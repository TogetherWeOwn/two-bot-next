//! Supplemental acceptance for complete projections, materialized fetch bounds,
//! and continuation past guarded deletions. The original handoff stays frozen.
//! Breaks caught: first-page-only membership/retention; independently removing
//! any one database fetch bound even when the caller still takes 25 rows.

#[path = "../../core/tests/support/hotpath_queries.rs"]
mod hotpath_queries;

use hotpath_queries::{assert_fetch_bound, Queries};
use two_bot_cutover::retention::{run_retention, RetentionMode};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "111111111111111111";

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("hot-path regression requires disposable TWO_TEST_DATABASE_URL");
    TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap()
}

async fn pending(pool: &sqlx::PgPool, index: usize) {
    sqlx::query(
        "INSERT INTO retention_deletion_requests (request_id, guild_id, user_id)
         VALUES ($1, $2, $3)",
    )
    .bind(format!("pending-{index:03}"))
    .bind(GUILD)
    .bind(format!("{index:018}"))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn retention_pending_actual_fetch_is_bounded_independently_of_output_cap() {
    let db = database().await;
    for index in 0..60 {
        pending(db.pool(), index).await;
    }
    sqlx::query(
        "UPDATE retention_deletion_requests SET requested_at = now() - interval '73 hours'
         WHERE request_id >= 'pending-010'",
    )
    .execute(db.pool())
    .await
    .unwrap();
    for mode in [RetentionMode::DryRun, RetentionMode::Execute] {
        let (report, receipts) = Queries::capture(run_retention(db.pool(), mode)).await;
        let report = report.unwrap();
        assert_eq!(report.deletions_completed, 25);
        assert!(report.pending_truncated);
        assert_eq!(report.deletions_overdue, 50, "all are counted");
        assert_fetch_bound(
            &receipts,
            |q| q.contains("select request_id") && q.contains("from retention_deletion_requests"),
            26,
        );
        assert_fetch_bound(
            &receipts,
            |q| q.contains("from retention_deletion_requests"),
            26,
        );
    }
    db.close().await.unwrap();
}
