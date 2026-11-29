use time::{Duration, OffsetDateTime};
use twilight_model::id::{marker::MessageMarker, Id};
use two_bot_cutover::{
    backfill_metadata::{HistoricalMessage, HistoryChannel, HistoryError},
    date_to_snowflake,
    staging_migrate::MIGRATOR,
};
use two_bot_testsupport::TestDatabase;

fn message(at: OffsetDateTime, sequence: u64, author: Option<u64>) -> HistoricalMessage {
    let millis = (at.unix_timestamp_nanos() / 1_000_000).try_into().unwrap();
    let id = date_to_snowflake(millis).parse::<u64>().unwrap() + sequence;
    HistoricalMessage {
        id: Id::new(id),
        author: author.map(Id::new),
    }
}

#[tokio::test]
async fn page_splits_by_age_and_checkpoints_atomically_without_author_leaks() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test database bootstrap required");
    let db = TestDatabase::create(&url, &MIGRATOR).await.unwrap();
    let pool = db.pool();
    let scope = HistoryChannel {
        guild: Id::new(10),
        channel: Id::new(20),
    };
    let now: OffsetDateTime = sqlx::query_scalar("SELECT now()")
        .fetch_one(pool)
        .await
        .unwrap();
    let fresh = now - Duration::days(89);
    let old = now - Duration::days(91);
    sqlx::query(
        "INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ('10','30'), ('11','40')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO retention_deletion_requests
            (request_id, guild_id, user_id, status, completed_at, receipt_id)
         VALUES ('completed', '10', '42', 'completed', now(), 'receipt'),
                ('pending', '10', '43', 'pending', NULL, NULL)",
    )
    .execute(pool)
    .await
    .unwrap();
    let page = [
        message(fresh, 6, Some(42)),
        message(fresh, 5, Some(43)),
        message(fresh, 4, Some(40)),
        message(fresh, 3, Some(30)),
        message(fresh, 2, None),
        message(fresh, 1, Some(41)),
        message(old, 9, Some(40)),
        message(old, 8, Some(30)),
        message(old, 7, Some(42)),
        message(old, 6, Some(43)),
    ];
    // A gateway delivery for the same message wins first.
    sqlx::query("INSERT INTO event_store (event_type, guild_id, channel_id, message_id, user_id, event_time, dedup_key)
                 VALUES ('MESSAGE_CREATE', '10', '20', $1, '41', $2, 'MESSAGE_CREATE:' || $1)")
        .bind(page[5].id.to_string()).bind(fresh).execute(pool).await.unwrap();
    assert!(matches!(
        scope.record_page(pool, None, &[]).await,
        Err(HistoryError::Invalid)
    ));
    let (a, b) = tokio::join!(
        scope.record_page(pool, None, &page),
        scope.record_page(pool, None, &page)
    );
    assert!(matches!(
        (a, b),
        (Ok(_), Err(HistoryError::Concurrent)) | (Err(HistoryError::Concurrent), Ok(_))
    ));
    let cursor: Option<Id<MessageMarker>> = scope.cursor(pool).await.unwrap();
    assert_eq!(cursor, page.last().map(|row| row.id));
    assert!(matches!(
        scope.record_page(pool, cursor, &page).await,
        Err(HistoryError::Invalid)
    ));
    let authors: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM event_store ORDER BY user_id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(authors, ["40", "41"]);

    let older_page = [
        message(old, 5, Some(40)),
        message(now - Duration::days(366), 1, Some(40)),
    ];
    // Force an overflow in the derived write and verify that the cursor rolls back.
    sqlx::query("UPDATE backfill_metadata_daily_counts SET message_count = 9223372036854775807")
        .execute(pool)
        .await
        .unwrap();
    assert!(matches!(
        scope.record_page(pool, cursor, &older_page).await,
        Err(HistoryError::Database)
    ));
    assert_eq!(scope.cursor(pool).await.unwrap(), cursor);
    sqlx::query("UPDATE backfill_metadata_daily_counts SET message_count = 1")
        .execute(pool)
        .await
        .unwrap();
    scope.record_page(pool, cursor, &older_page).await.unwrap();
    let counts: Vec<(String, String, time::Date, i64)> = sqlx::query_as(
        "SELECT guild_id, channel_id, day, message_count FROM backfill_metadata_daily_counts",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(counts, [("10".into(), "20".into(), old.date(), 2)]);
    db.close().await.unwrap();
}
