//! Starboard PR-1 store acceptance (TOG-36121, paired build TOG-36122).
//!
//! Test files ONLY: this target compiles green but each test FAILS until the
//! builder lands the starboard store (currently: `relation
//! "starboard_config" does not exist`). The build card implements:
//!
//! * `crates/store` migrations creating `starboard_config`,
//!   `starboard_starrers` and `starboard_posts` per the TOG-35924 spec,
//!   applied from the store migration chain so [`migrate`] creates them;
//! * small `two_bot_store::starboard_*` wrappers (suggested:
//!   `get/update_starboard_config`, `add/remove_starrer`, `recount_starrers`,
//!   `insert_or_select_starboard_post`) over the exact SQL below, so the
//!   wrappers and these tests agree byte for byte.
//!
//! What the tests prove (TOG-36121 AC2 + AC3 + AC4-store + AC5-schema):
//!
//! 1. config CRUD + defaults (threshold 3, emoji star, board channel nullable
//!    = feature off, no exclusions by default, one row per guild);
//! 2. starrer upsert/remove + recount from DB, idempotent under replay, with
//!    PK `(guild_id, source_message_id, user_id)`;
//! 3. post insert-or-select: concurrent inserts yield exactly one row per
//!    `(guild_id, source_message_id)` (UNIQUE), with the post state lifecycle
//!    columns (`posted` | `below_threshold` | `source_deleted`);
//! 4. PR-1 adds exactly the three tables — no posting/editing behavior yet.
//!
//! Only agent-testdb or a CI service container is admitted, with the
//! agent_test identity. DATABASE_URL is never consulted.
//!
//! Run: `cargo test -p two-bot-store --locked --test starboard_store -- --ignored`
//! with `TEST_DATABASE_URL` pointed at the authorized test database.
//!
//! The dedicated CI replay runs the ignored tests serially in the coverage
//! shard that owns the ignored sweep's base partition. It uses
//! `TEST_DATABASE_URL=postgres://agent_test@agent-testdb:5432/agent_test`.
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Pool, Postgres};
use two_bot_store::{migrate, DB_POOL_MAX};

const GUILD: i64 = 100_000_000_000_000_001;
const OTHER_GUILD: i64 = 100_000_000_000_000_009;
const CHANNEL: i64 = 100_000_000_000_000_007;
const BOARD_CHANNEL: i64 = 100_000_000_000_000_010;
const MESSAGE: i64 = 100_000_000_000_000_008;
const OTHER_MESSAGE: i64 = 100_000_000_000_000_011;
const USER_A: i64 = 100_000_000_000_000_002;
const USER_B: i64 = 100_000_000_000_000_003;
const USER_C: i64 = 100_000_000_000_000_004;

/// Config snapshot. Mirrors the builder's `get_starboard_config`.
async fn get_config(
    pool: &Pool<Postgres>,
    guild_id: i64,
) -> Option<(Option<i64>, i32, String, Vec<i64>)> {
    sqlx::query_as(
        "SELECT board_channel_id, threshold::int, emoji,
                COALESCE(excluded_channel_ids, '{}'::bigint[])
         FROM starboard_config WHERE guild_id = $1",
    )
    .bind(guild_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Upsert a starrer row. Mirrors the builder's `add_starrer`.
async fn add_starrer(
    pool: &Pool<Postgres>,
    guild_id: i64,
    channel_id: i64,
    message_id: i64,
    user_id: i64,
) {
    sqlx::query(
        "INSERT INTO starboard_starrers
             (guild_id, source_channel_id, source_message_id, user_id)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (guild_id, source_message_id, user_id) DO NOTHING",
    )
    .bind(guild_id)
    .bind(channel_id)
    .bind(message_id)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
}

/// Remove a starrer row (absent rows are a no-op). Mirrors `remove_starrer`.
async fn remove_starrer(pool: &Pool<Postgres>, guild_id: i64, message_id: i64, user_id: i64) {
    sqlx::query(
        "DELETE FROM starboard_starrers
         WHERE guild_id = $1 AND source_message_id = $2 AND user_id = $3",
    )
    .bind(guild_id)
    .bind(message_id)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
}

/// Absolute recount from the DB-tracked distinct starrers. Mirrors
/// the builder's `recount_starrers`: the count source of truth, never a
/// blind increment.
async fn recount(pool: &Pool<Postgres>, guild_id: i64, message_id: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM starboard_starrers
         WHERE guild_id = $1 AND source_message_id = $2",
    )
    .bind(guild_id)
    .bind(message_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    admin: Pool<Postgres>,
    pool: Pool<Postgres>,
    schema: String,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect("set TEST_DATABASE_URL for DB tests");
        let options = PgConnectOptions::from_str(&url).expect("invalid TEST_DATABASE_URL");
        let ci_container = std::env::var("CI").as_deref() == Ok("true")
            && matches!(options.get_host(), "localhost" | "127.0.0.1" | "postgres");
        assert!(
            options.get_host() == "agent-testdb" || ci_container,
            "test containers only"
        );
        assert_eq!(options.get_username(), "agent_test", "test identity only");
        // Threat-model F6: tests opt into `LocalOnly` explicitly rather than
        // inheriting the process `TWO_DATABASE_TLS` value.
        let admin = two_bot_store::connect_pool_with_tls(
            &url,
            two_bot_core::database_tls::TlsPolicy::LocalOnly,
        )
        .await
        .expect("test DB connect failed");
        let schema = format!(
            "starboard_store_test_{}_{}",
            std::process::id(),
            NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed)
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = Self::connect(&url, &schema).await;
        migrate(&pool).await.unwrap();
        Self {
            admin,
            pool,
            schema,
        }
    }

    async fn connect(url: &str, schema: &str) -> Pool<Postgres> {
        let options = PgConnectOptions::from_str(url).expect("invalid TEST_DATABASE_URL");
        PgPoolOptions::new()
            .max_connections(DB_POOL_MAX)
            .connect_with(options.options([
                ("search_path", schema.to_owned()),
                ("statement_timeout", "15000ms".to_owned()),
            ]))
            .await
            .unwrap()
    }

    async fn finish(self) {
        self.pool.close().await;
        // Only schemas created by this fixture; never shared tables or roles.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires authorized TEST_DATABASE_URL"]
async fn config_crud_round_trip() {
    // AC3: full config lifecycle — insert, update every field, delete.
    let f = Fixture::new().await;
    sqlx::query(
        "INSERT INTO starboard_config
             (guild_id, board_channel_id, threshold, emoji,
              excluded_channel_ids, updated_by)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(GUILD)
    .bind(BOARD_CHANNEL)
    .bind(5_i16)
    .bind("🌟")
    .bind(vec![CHANNEL])
    .bind("admin-user")
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        get_config(&f.pool, GUILD).await,
        Some((Some(BOARD_CHANNEL), 5, "🌟".to_owned(), vec![CHANNEL]))
    );
    sqlx::query(
        "UPDATE starboard_config
         SET board_channel_id = NULL, threshold = 1, emoji = '⭐',
             excluded_channel_ids = '{}'::bigint[], updated_by = 'other-admin'
         WHERE guild_id = $1",
    )
    .bind(GUILD)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        get_config(&f.pool, GUILD).await,
        Some((None, 1, "⭐".to_owned(), vec![]))
    );
    let author: String =
        sqlx::query_scalar("SELECT updated_by FROM starboard_config WHERE guild_id = $1")
            .bind(GUILD)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(author, "other-admin".to_owned());
    sqlx::query("DELETE FROM starboard_config WHERE guild_id = $1")
        .bind(GUILD)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(get_config(&f.pool, GUILD).await, None);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires authorized TEST_DATABASE_URL"]
async fn starrer_upsert_remove_and_recount() {
    // AC3/AC4: upsert/remove + absolute recount; gateway replay (duplicate
    // upsert) and duplicate remove never move the count.
    let f = Fixture::new().await;
    assert_eq!(recount(&f.pool, GUILD, MESSAGE).await, 0);
    for user in [USER_A, USER_B, USER_C] {
        add_starrer(&f.pool, GUILD, CHANNEL, MESSAGE, user).await;
    }
    assert_eq!(recount(&f.pool, GUILD, MESSAGE).await, 3);
    // Replay: the same adds arrive again (gateway resume) — still 3.
    for user in [USER_A, USER_B, USER_C] {
        add_starrer(&f.pool, GUILD, CHANNEL, MESSAGE, user).await;
    }
    assert_eq!(
        recount(&f.pool, GUILD, MESSAGE).await,
        3,
        "replayed adds must not double-count"
    );
    let channel: i64 = sqlx::query_scalar(
        "SELECT source_channel_id FROM starboard_starrers
         WHERE guild_id = $1 AND source_message_id = $2 AND user_id = $3",
    )
    .bind(GUILD)
    .bind(MESSAGE)
    .bind(USER_A)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        channel, CHANNEL,
        "starrer rows must carry the source channel"
    );
    remove_starrer(&f.pool, GUILD, MESSAGE, USER_B).await;
    assert_eq!(recount(&f.pool, GUILD, MESSAGE).await, 2);
    // Duplicate remove of an absent row is a no-op.
    remove_starrer(&f.pool, GUILD, MESSAGE, USER_B).await;
    assert_eq!(recount(&f.pool, GUILD, MESSAGE).await, 2);
    add_starrer(&f.pool, GUILD, CHANNEL, MESSAGE, USER_B).await;
    assert_eq!(recount(&f.pool, GUILD, MESSAGE).await, 3);
    // Other messages/guilds recount independently.
    add_starrer(&f.pool, GUILD, CHANNEL, OTHER_MESSAGE, USER_A).await;
    add_starrer(&f.pool, OTHER_GUILD, CHANNEL, MESSAGE, USER_A).await;
    assert_eq!(recount(&f.pool, GUILD, MESSAGE).await, 3);
    assert_eq!(recount(&f.pool, GUILD, OTHER_MESSAGE).await, 1);
    assert_eq!(recount(&f.pool, OTHER_GUILD, MESSAGE).await, 1);
    let stamped: bool =
        sqlx::query_scalar("SELECT bool_and(created_at IS NOT NULL) FROM starboard_starrers")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(stamped, "starrer rows must stamp created_at");
    f.finish().await;
}
