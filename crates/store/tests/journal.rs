//! Rollback journal acceptance: every write journaled, watermark monotonic,
//! restorable point queryable. Only agent-testdb or a CI service container is
//! admitted, with the agent_test identity. DATABASE_URL is never consulted.
//!
//! Run: `cargo test -p two-bot-store --locked --test journal`
//! with `TEST_DATABASE_URL` pointed at the authorized test database.
use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::postgres::PgPoolOptions;
use sqlx::{Pool, Postgres};
use two_bot_core::database_tls::{connect_options, TlsPolicy};
use two_bot_store::journal::{
    advance_watermark, entries_since, identity, record, record_in, restorable_point, watermark_for,
    JournalEntry, JournalOp,
};
use two_bot_store::{migrate, DB_POOL_MAX};

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    admin: Pool<Postgres>,
    pool: Pool<Postgres>,
    schema: String,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect("set TEST_DATABASE_URL for DB tests");
        let options =
            connect_options(&url, TlsPolicy::LocalOnly).expect("invalid TEST_DATABASE_URL");
        let ci_container = std::env::var("CI").as_deref() == Ok("true")
            && matches!(options.get_host(), "localhost" | "127.0.0.1" | "postgres");
        assert!(
            options.get_host() == "agent-testdb" || ci_container,
            "test containers only"
        );
        assert_eq!(options.get_username(), "agent_test", "test identity only");
        let admin = two_bot_store::connect_pool_with_tls(
            &url,
            two_bot_core::database_tls::TlsPolicy::LocalOnly,
        )
        .await
        .expect("test DB connect failed");
        let schema = format!(
            "journal_test_{}_{}",
            std::process::id(),
            NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed)
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(DB_POOL_MAX)
            .connect_with(options.options([
                ("search_path", schema.clone()),
                ("statement_timeout", "15000ms".to_owned()),
            ]))
            .await
            .unwrap();
        migrate(&pool).await.unwrap();
        Self {
            admin,
            pool,
            schema,
        }
    }

    async fn finish(self) {
        self.pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }

    async fn journal_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM rollback_journal")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn insert(table: &str, row: &str) -> JournalEntry {
    JournalEntry {
        table_name: table.to_owned(),
        row_identity: row.to_owned(),
        op: JournalOp::Insert,
        pre_image: None,
    }
}

fn update(table: &str, row: &str) -> JournalEntry {
    JournalEntry {
        table_name: table.to_owned(),
        row_identity: row.to_owned(),
        op: JournalOp::Update,
        pre_image: Some(r#"{"left_at":null}"#.to_owned()),
    }
}

fn delete(table: &str, row: &str) -> JournalEntry {
    JournalEntry {
        table_name: table.to_owned(),
        row_identity: row.to_owned(),
        op: JournalOp::Delete,
        pre_image: Some(r#"{"guild_id":"42","member_id":"123"}"#.to_owned()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn journal_captures_insert_update_delete_and_returns_a_restorable_point() {
    let f = Fixture::new().await;
    assert_eq!(watermark_for(&f.pool, "members").await.unwrap(), None);
    assert_eq!(restorable_point(&f.pool).await.unwrap(), 0);

    let row = identity(&["42", "123"]);
    let first = record(&f.pool, &insert("members", &row)).await.unwrap();
    let second = record(&f.pool, &update("members", &row)).await.unwrap();
    let third = record(&f.pool, &delete("members", &row)).await.unwrap();
    assert!(first < second && second < third);

    assert_eq!(
        watermark_for(&f.pool, "members").await.unwrap(),
        Some(third)
    );
    assert_eq!(restorable_point(&f.pool).await.unwrap(), third);

    let replay = entries_since(&f.pool, "members", 0).await.unwrap();
    assert_eq!(replay.len(), 3);
    let ops: Vec<JournalOp> = replay.iter().map(|entry| entry.op).collect();
    assert_eq!(
        ops,
        vec![JournalOp::Insert, JournalOp::Update, JournalOp::Delete]
    );
    assert!(replay[0].pre_image.is_none());
    assert!(replay[1].pre_image.is_some() && replay[2].pre_image.is_some());
    assert!(replay.windows(2).all(|pair| pair[0].id < pair[1].id));

    let tail = entries_since(&f.pool, "members", second).await.unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].op, JournalOp::Delete);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watermark_stays_monotonic_under_concurrent_stale_advances() {
    let f = Fixture::new().await;
    let row = identity(&["42", "999"]);
    let committed = record(&f.pool, &insert("sticky_messages", &row))
        .await
        .unwrap();
    let mut handles = Vec::new();
    for stale in 0..committed {
        let pool = f.pool.clone();
        handles.push(tokio::spawn(async move {
            advance_watermark(&pool, "sticky_messages", stale).await
        }));
    }
    for handle in handles {
        handle.await.unwrap().unwrap();
    }
    assert_eq!(
        watermark_for(&f.pool, "sticky_messages").await.unwrap(),
        Some(committed)
    );

    // A lower journal ID can finish after a higher one. Appending must
    // return its own ID while keeping the already advanced watermark.
    let ahead = committed + 2;
    advance_watermark(&f.pool, "sticky_messages", ahead)
        .await
        .unwrap();
    let appended = record(
        &f.pool,
        &insert("sticky_messages", &identity(&["42", "1000"])),
    )
    .await
    .unwrap();
    let tail = entries_since(&f.pool, "sticky_messages", committed)
        .await
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(appended, tail[0].id);
    assert!(appended < ahead);
    assert_eq!(
        watermark_for(&f.pool, "sticky_messages").await.unwrap(),
        Some(ahead)
    );
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validation_refuses_uncovered_and_imageless_writes_before_any_sql() {
    let f = Fixture::new().await;
    let bad_table = JournalEntry {
        table_name: "pg_stat_activity".to_owned(),
        ..insert("members", "42:1")
    };
    assert!(record(&f.pool, &bad_table).await.is_err());
    assert!(advance_watermark(&f.pool, "pg_stat_activity", 1)
        .await
        .is_err());
    let no_image = JournalEntry {
        pre_image: None,
        ..delete("members", "42:1")
    };
    assert!(record(&f.pool, &no_image).await.is_err());
    assert_eq!(f.journal_count().await, 0);
    assert_eq!(watermark_for(&f.pool, "members").await.unwrap(), None);
    f.finish().await;
}

/// A milestone move is stored with its event or not at all, and is read back as
/// what it was. The same stored shape anywhere else is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_milestone_move_round_trips_with_its_event() {
    let f = Fixture::new().await;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, idempotency_key)
         VALUES ('third_message', '123', '42', '2026-01-02T00:00:00Z', 'test', 'third') RETURNING id",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let moved = JournalEntry::milestone_move(id);
    assert!(record(&f.pool, &moved).await.is_err(), "not on its own");
    for keep in [false, true] {
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query("UPDATE events SET occurred_at = '2026-01-01T00:00:00Z' WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
        let journal_id = record_in(&mut tx, &moved).await.unwrap();
        if keep {
            tx.commit().await.unwrap();
        } else {
            tx.rollback().await.unwrap();
        }
        let is_moved: bool =
            sqlx::query_scalar("SELECT occurred_at = '2026-01-01T00:00:00Z' FROM events")
                .fetch_one(&f.pool)
                .await
                .unwrap();
        let read = entries_since(&f.pool, "events", 0).await.unwrap();
        let watermark = watermark_for(&f.pool, "events").await.unwrap();
        assert_eq!((is_moved, read.len()), (keep, usize::from(keep)));
        assert_eq!(watermark, keep.then_some(journal_id));
    }
    let read = entries_since(&f.pool, "events", 0).await.unwrap().remove(0);
    assert_eq!(read.op, JournalOp::MilestoneMove);
    let again = JournalEntry {
        table_name: read.table_name,
        row_identity: read.row_identity,
        op: read.op,
        pre_image: read.pre_image,
    };
    assert_eq!(again, moved);

    for (table, op) in [("members", "update"), ("events", "delete")] {
        sqlx::query(
            "INSERT INTO rollback_journal (table_name, row_identity, op) VALUES ($1, '7', $2)",
        )
        .bind(table)
        .bind(op)
        .execute(&f.pool)
        .await
        .unwrap();
        assert!(
            entries_since(&f.pool, table, 0).await.is_err(),
            "{table} {op}"
        );
    }
    f.finish().await;
}
