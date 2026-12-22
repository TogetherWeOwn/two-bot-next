//! Fix 36641d9df (#3275): voice audit rows expire after 30 days and other audit rows after 45,
//! the periods the privacy policy promised. Needs a disposable `TWO_TEST_DATABASE_URL`.

use two_bot_cutover::retention::{run_retention_with_cutover, RetentionMode, V12Cutover};
use two_bot_cutover::staging_migrate::MIGRATOR;
use two_bot_testsupport::TestDatabase;

const VOICE_DAYS: i32 = 30;
const OTHER_DAYS: i32 = 45;

#[tokio::test]
async fn each_audit_row_expires_on_its_promised_day() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
    let db = TestDatabase::create(&url, &MIGRATOR)
        .await
        .expect("a test database");
    let mut kept = Vec::new();
    for (kind, days) in [
        ("voice_join", VOICE_DAYS),
        ("voice_leave", VOICE_DAYS),
        ("voice_move", VOICE_DAYS),
        ("message_edit", OTHER_DAYS),
    ] {
        for age in 0..60 {
            sqlx::query(
                "INSERT INTO operational_audit_log (entry_id, event_kind, guild_id, occurred_at,
                    actor_id, target_id, metadata_json, created_at)
                 VALUES ($1 || '-' || $2, $1, '10', now() - make_interval(days => $2),
                    '7', '7', '{}', now() - make_interval(days => $2))",
            )
            .bind(kind)
            .bind(age)
            .execute(db.pool())
            .await
            .expect("an audit row");
            if age < days {
                kept.push(format!("{kind}-{age}"));
            }
        }
    }
    run_retention_with_cutover(
        db.pool(),
        RetentionMode::Execute,
        V12Cutover::from_setting(None),
    )
    .await
    .expect("a retention run");
    let mut left: Vec<String> = sqlx::query_scalar("SELECT entry_id FROM operational_audit_log")
        .fetch_all(db.pool())
        .await
        .expect("the remaining rows");
    db.close().await.expect("a dropped database");
    kept.sort();
    left.sort();
    assert_eq!(left, kept);
}
