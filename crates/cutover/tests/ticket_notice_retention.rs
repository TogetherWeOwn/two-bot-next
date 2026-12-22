//! Cleanup follows the retention period each ticket's opening notice stated.
//! Synthetic rows in a disposable database only.

use sqlx::PgPool;
use two_bot_core::funnel::parse_iso_millis;
use two_bot_core::tickets::format_transcript;
use two_bot_cutover::retention::V12Cutover;
use two_bot_cutover::tickets::TicketStore;
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "111111111111111111";
const DAY: i64 = 86_400_000;

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the ticket retention suite"
        );
        eprintln!("SKIP ticket notice retention: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

fn at(iso: &str) -> i64 {
    parse_iso_millis(iso).unwrap()
}

fn store(pool: &PgPool, guild: &str) -> TicketStore {
    TicketStore::new(pool.clone(), guild.to_owned()).unwrap()
}

/// Every ticket opened before the correction was told 90 days.
#[tokio::test]
async fn a_ticket_told_90_days_expires_90_days_after_close() {
    let Some(db) = database().await else { return };
    let tickets = store(db.pool(), GUILD);
    let closed = at("2026-12-10T12:00:00.000Z");
    tickets
        .reserve("told-90", "opener", at("2026-11-20T12:00:00.000Z"), 0)
        .await
        .unwrap();
    tickets.activate("told-90", "channel").await.unwrap();
    tickets.begin_close("told-90", closed - 1).await.unwrap();
    tickets
        .save_transcript("told-90", closed - 1, closed, format_transcript(vec![]))
        .await
        .unwrap();
    let v12 = V12Cutover::from_setting(Some("2026-12-02T10:21:42Z"));
    let purge = |now| tickets.purge_expired_with_cutover(now, v12);
    assert_eq!(purge(closed + 90 * DAY - 1).await.unwrap(), 0);
    assert_eq!(purge(closed + 90 * DAY).await.unwrap(), 1);
    db.close().await.unwrap();
}
