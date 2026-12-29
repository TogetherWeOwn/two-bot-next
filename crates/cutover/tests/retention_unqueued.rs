use std::time::Duration;

use sqlx::PgPool;
use two_bot_cutover::retention::{cancel_guild_purge, handle_guild_delete};
use two_bot_cutover::retention_unqueued::{read, tables_by_server};
use two_bot_testsupport::TestDatabase;

const LEFT: &str = "555555555555555555";
const ALSO_LEFT: &str = "666666666666666666";
const SERVER_INDEX: &str = include_str!("../migration-candidates/event_store_guild_index.sql");

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the retention database suite"
        );
        eprintln!("SKIP unqueued servers: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"));
    Some(db.await.unwrap())
}

async fn run(pool: &PgPool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

async fn member(pool: &PgPool, guild: &str) {
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, '444444444444444444')")
        .bind(guild)
        .execute(pool)
        .await
        .unwrap();
}

async fn found(pool: &PgPool) -> Vec<String> {
    let mut found = read(pool).await.unwrap().servers;
    found.sort();
    found
}

#[tokio::test]
async fn only_a_queued_purge_of_the_same_server_hides_its_data() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    assert!(found(pool).await.is_empty());
    for guild in [LEFT, ALSO_LEFT] {
        member(pool, guild).await;
    }
    assert_eq!(found(pool).await, [LEFT, ALSO_LEFT]);
    handle_guild_delete(pool, LEFT, None).await.unwrap();
    assert_eq!(found(pool).await, [ALSO_LEFT]);
    assert!(cancel_guild_purge(pool, LEFT, None).await.unwrap());
    let queue = "SELECT guild_id FROM retention_guild_purge_queue";
    let notes: Vec<String> = sqlx::query_scalar(queue).fetch_all(pool).await.unwrap();
    assert!(matches!(&notes[..], [note] if note.starts_with("returned:")));
    assert_eq!(found(pool).await, [LEFT, ALSO_LEFT]);
    let after: Vec<String> = sqlx::query_scalar(queue).fetch_all(pool).await.unwrap();
    assert_eq!(after, notes, "the read changes nothing");
    db.close().await.unwrap();
}

#[tokio::test]
async fn every_kind_of_purgeable_row_counts_and_kept_rows_do_not() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    run(pool, SERVER_INDEX).await;
    run(
        pool,
        "INSERT INTO starboard_starrers (guild_id, source_channel_id, source_message_id, user_id)
             VALUES (100000000000000001, 1, 1, 1);
         INSERT INTO lfg_posts (id, guild_id, channel_id, title, starts_at, status, created_by, created_at)
             VALUES ('lfg', '100000000000000002', '1', 'fixture', now(), 'open', '1', now());
         INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at, reason, state, created_at)
             VALUES ('unban', '100000000000000003', '1', now(), 'fixture', 'completed', now());
         INSERT INTO scheduled_events (guild_id, event_id, name, starts_at, updated_at) VALUES
             ('100000000000000004', 'visited', 'fixture', '2026-01-01', '2026-01-01'),
             ('100000000000000007', 'empty', 'fixture', '2026-01-01', '2026-01-01');
         INSERT INTO event_voice_presence (event_id, instance, user_id, joined_at)
             VALUES ('visited', now(), '1', now());
         INSERT INTO moderation_idempotency (guild_id, idempotency_key, action, request_hash, state, outcome, claimed_at) VALUES
             ('100000000000000005', 'open', 'ban', 'fixture', 'pending', NULL, now()),
             ('100000000000000008', 'released', 'ban', 'fixture', 'done', 'operator_released', now());
         INSERT INTO event_store (event_type, guild_id, event_time, dedup_key)
             VALUES ('VOICE_STATE_UPDATE', '100000000000000006', now(), 'fixture');",
    )
    .await;
    let expected: Vec<_> = (1..=6).map(|n| format!("10000000000000000{n}")).collect();
    assert_eq!(found(pool).await, expected);
    db.close().await.unwrap();
}

#[tokio::test]
async fn raw_captures_are_read_only_through_a_usable_index_on_their_server() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    member(pool, ALSO_LEFT).await;
    run(
        pool,
        "INSERT INTO event_store (event_type, guild_id, event_time, dedup_key)
         VALUES ('VOICE_STATE_UPDATE', '555555555555555555', now(), 'fixture')",
    )
    .await;
    let index = |on: &str| format!("CREATE INDEX idx_event_store_guild_id ON {on}");
    let interrupted = "UPDATE pg_index SET indisvalid = false
                       WHERE indexrelid = 'idx_event_store_guild_id'::regclass";
    for (build, complete) in [
        (String::new(), false),
        (SERVER_INDEX.to_owned(), true),
        (index("event_store (guild_id, event_time)"), true),
        (index("event_store (guild_id)") + "; " + interrupted, false),
        (index("members (guild_id)"), false),
        (index("event_store (event_type)"), false),
        (index("event_store (event_type, guild_id)"), false),
        (index("event_store ((guild_id || ''))"), false),
        (index("event_store (guild_id) WHERE id > 0"), false),
        (index("event_store USING brin (guild_id)"), false),
        (index("event_store (guild_id text_pattern_ops)"), false),
        (index("event_store (guild_id COLLATE \"C\")"), false),
    ] {
        run(pool, "DROP INDEX IF EXISTS idx_event_store_guild_id").await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(build.clone()))
            .execute(pool)
            .await
            .unwrap();
        let mut unqueued = read(pool).await.unwrap();
        unqueued.servers.sort();
        let servers: &[&str] = if complete {
            &[LEFT, ALSO_LEFT]
        } else {
            &[ALSO_LEFT]
        };
        assert_eq!(unqueued.complete, complete, "{build}");
        assert_eq!(unqueued.servers, servers, "{build}");
        let all = tables_by_server(pool).await.unwrap();
        assert!(
            all[LEFT].contains("event_store") && all.len() == 2,
            "{build}"
        );
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_read_that_cannot_go_on_gives_up() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    member(pool, LEFT).await;
    let mut migration = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE members IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *migration)
        .await
        .unwrap();
    let read = tokio::time::timeout(Duration::from_secs(4), read(pool)).await;
    assert!(read.expect("the read ends by itself").is_err());
    migration.rollback().await.unwrap();
    assert_eq!(found(pool).await, [LEFT]);
    db.close().await.unwrap();
}
