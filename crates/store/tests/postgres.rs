//! Opt-in database tests. Only agent-testdb or a CI service container is
//! admitted, with the agent_test identity. DATABASE_URL is never consulted.
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Pool, Postgres};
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
        let options = PgConnectOptions::from_str(&url).expect("invalid TEST_DATABASE_URL");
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
            "s6_test_{}_{}",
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
        Self {
            admin,
            pool,
            schema,
        }
    }

    async fn finish(self) {
        self.pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {}_web_v1 CASCADE; DROP SCHEMA {} CASCADE",
            self.schema, self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires authorized TEST_DATABASE_URL"]
async fn legacy_normalization_rejects_dependencies_without_losing_views_or_grants() {
    let f = Fixture::new().await;
    let mut legacy = sqlx::migrate::Migrator::with_migrations(
        two_bot_store::MIGRATOR
            .iter()
            .filter(|m| m.version < 405)
            .cloned()
            .collect(),
    );
    legacy.dangerous_set_table_name(two_bot_store::TABLE_NAME);
    legacy.run(&f.pool).await.unwrap();
    let web = format!("{}_web_v1", f.schema);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {web};
         CREATE VIEW {web}.members AS SELECT member_id, joined_at FROM members;
         GRANT SELECT ON {web}.members TO PUBLIC;
         CREATE VIEW consumer AS SELECT * FROM {web}.members"
    )))
    .execute(&f.pool)
    .await
    .unwrap();
    let before: (String, String, String, String) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT oid::text, relowner::text, relacl::text, pg_get_viewdef(oid)
         FROM pg_class WHERE oid = '{web}.members'::regclass"
    )))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let error = migrate(&f.pool).await.unwrap_err();
    assert!(error
        .to_string()
        .contains("authorized dependency-preserving schema transition"));
    let after: (String, String, String, String) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT oid::text, relowner::text, relacl::text, pg_get_viewdef(oid)
         FROM pg_class WHERE oid = '{web}.members'::regclass"
    )))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        before, after,
        "view identity, owner, ACL and definition must survive"
    );
    let columns: (String, String) = sqlx::query_as(
        "SELECT
          (SELECT data_type FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'members' AND column_name = 'joined_at'),
          (SELECT data_type FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'members' AND column_name = 'is_bot')"
    ).fetch_one(&f.pool).await.unwrap();
    assert_eq!(columns, ("text".to_owned(), "smallint".to_owned()));
    let applied: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _two_bot_migrations WHERE version = 405 AND success)",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!applied);
    sqlx::query("SELECT * FROM consumer")
        .fetch_all(&f.pool)
        .await
        .unwrap();
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires authorized TEST_DATABASE_URL"]
async fn logged_bot_departures_are_excluded_from_human_web_projections() {
    let f = Fixture::new().await;
    migrate(&f.pool).await.unwrap();
    two_bot_store::apply_web_contract(&f.pool).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO members (guild_id, member_id, joined_at, left_at, is_bot) VALUES
           ('123', '456', NULL, '2026-09-29T13:00:00Z', TRUE),
           ('123', '789', NULL, '2026-09-29T13:00:00Z', FALSE),
           ('123', '900', '2026-09-29T12:00:00Z', '2026-09-29T13:00:00Z', TRUE);
         INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, idempotency_key) VALUES
           ('member_join', '900', '123', '2026-09-29T12:00:00Z', 'unknown', 'join-900'),
           ('member_leave', '456', '123', '2026-09-29T13:00:00Z', 'gateway', 'leave-456'),
           ('member_leave', '789', '123', '2026-09-29T13:00:00Z', 'gateway', 'leave-789'),
           ('member_leave', '900', '123', '2026-09-29T13:00:00Z', 'gateway', 'leave-900')",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let web = format!("{}_web_v1", f.schema);
    for view in ["members", "member_milestones"] {
        let humans: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT member_id FROM {web}.{view} ORDER BY member_id"
        )))
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(humans, vec!["789"]);
    }
    let counts: (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT sum(joins)::bigint, sum(leaves)::bigint FROM {web}.funnel_daily"
    )))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 1));
    let sources: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM {web}.funnel_by_source"
    )))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(sources, 0);
    f.finish().await;
}
