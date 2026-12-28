use super::{read, Range};
use time::{macros::datetime, Duration, OffsetDateTime};
use two_bot_testsupport::TestDatabase;

const BOUNDARY: OffsetDateTime = datetime!(2026-01-01 00:00 UTC);

async fn messages_at_window_edges() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("migrated test database");
    // Separate guilds keep an expired message and a newly eligible one from cancelling out.
    sqlx::query(
        "INSERT INTO event_store
             (guild_id, event_type, event_time, user_id, channel_id, message_id, dedup_key)
         SELECT guild, 'MESSAGE_CREATE', $1::timestamptz - age_hours * interval '1 hour',
                '200', '300', message, 'MESSAGE_CREATE:' || message
         FROM (VALUES ('101', 24, '401'), ('101', 168, '402'), ('101', 720, '403'),
                      ('102', 0, '404')) AS events(guild, age_hours, message)",
    )
    .bind(BOUNDARY)
    .execute(db.pool())
    .await
    .expect("captured messages");
    db
}

async fn message_counts(db: &TestDatabase, at: OffsetDateTime) -> Vec<(i64, i64)> {
    let mut counts = Vec::new();
    for range in [Range::Day, Range::Week, Range::Month] {
        let older = read(db.pool(), 101, at, range)
            .await
            .expect("older messages");
        let newest = read(db.pool(), 102, at, range).await.expect("new message");
        counts.push((older.messages, newest.messages));
    }
    counts
}

#[tokio::test]
async fn control_messages_cross_both_window_edges_after_one_microsecond() {
    let db = messages_at_window_edges().await;
    let exact = message_counts(&db, BOUNDARY).await;
    let later = message_counts(&db, BOUNDARY + Duration::microseconds(1)).await;
    db.close().await.expect("drop disposable database");
    assert_eq!(exact, [(1, 0), (2, 0), (3, 0)]);
    assert_eq!(later, [(0, 1), (1, 1), (2, 1)]);
}

/// bug 25d0337c: Between microseconds, stats should drop expired messages and count new ones.
#[tokio::test]
async fn bug_25d0337c_stats_drop_expired_messages_and_count_new_ones_between_microseconds() {
    let db = messages_at_window_edges().await;
    let counts = message_counts(&db, BOUNDARY + Duration::nanoseconds(500)).await;
    db.close().await.expect("drop disposable database");
    assert_eq!(counts, [(0, 1), (1, 1), (2, 1)], "bug 25d0337c");
}
