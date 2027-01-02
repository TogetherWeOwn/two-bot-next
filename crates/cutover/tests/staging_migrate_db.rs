//! Real SQLx interoperability proof for the staging migration runner.
//! Only agent-testdb or the ephemeral CI service, never an application URL.
//! Controller: python3 scripts/cargo_cache.py run -- test -p two-bot-cutover
//! --test staging_migrate_db
//!
//! Shape: seed the exact 29-version staging ledger through a filtered SQLx
//! migrator as a non-superuser member login under SET ROLE, then run the real
//! `staging-migrate apply` with the reviewed `expected_pending` list through
//! the full migrator. The seeded max is 390 while most pending versions sort
//! below it, so a full ledger afterwards proves SQLx applies every unapplied
//! version regardless of the ledger max. Plan runs as a separate read-only
//! login through its own `TWO_BOT_STAGING_PLAN_DATABASE_URL` binding and
//! `SET ROLE two_bot_migrator_ro`, proving the plan path cannot DDL even
//! when pointed at the same database.

use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Value};
use sqlx::{
    migrate::{Migrate, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    Connection, Executor, PgConnection, PgPool, Row,
};
use two_bot_cutover::staging_migrate::{Chain, LedgerRow};

#[path = "support/two_rank_web_views.rs"]
mod two_rank_web_views;
#[path = "support/warning_history_recovery.rs"]
mod warning_history_recovery;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// Exact staging ledger versions at the base SHA (29 rows, max 390).
const SEED_VERSIONS: [i64; 29] = [
    1, 2, 120, 121, 122, 123, 140, 141, 150, 160, 170, 180, 190, 200, 210, 300, 310, 311, 320, 330,
    331, 332, 333, 334, 340, 350, 351, 360, 390,
];

fn url_allowed(url: &str, github_actions: bool) -> bool {
    url == "postgres://agent_test@agent-testdb:5432/agent_test"
        || (github_actions
            && matches!(
                url,
                "postgres://agent_test@127.0.0.1:5432/agent_test"
                    | "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci"
            ))
}

#[cfg(test)]
mod url_guard_tests {
    use super::url_allowed;

    #[test]
    fn accepts_ci_coverage_database() {
        assert!(url_allowed(
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
            true
        ));
        assert!(!url_allowed(
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
            false
        ));
        assert!(!url_allowed(
            "postgres://agent_test@other-host:5432/two_bot_test_ci",
            true
        ));
    }
}

fn admin_options(host: &str, database: &str) -> PgConnectOptions {
    PgConnectOptions::new_without_pgpass()
        .host(host)
        .port(5432)
        .username("agent_test")
        .password("")
        .database(database)
        .ssl_mode(PgSslMode::Disable)
}

/// Process-wide fixture sequence. `SystemTime` nanos can repeat across threads
/// (concurrent callers read the same tick), so parallel fixtures must not rely
/// on the clock alone for unique database/role names: two fixtures sharing one
/// name fail at `CREATE DATABASE` with Postgres 23505. Concurrency is kept;
/// each fixture still gets its own database and roles.
static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Unique tag shared by one fixture's database and roles (and its plan-manifest
/// snapshot): pid plus clock nanos plus a process-wide sequence number.
fn fixture_tag() -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}_{}_{}", std::process::id(), nonce, seq)
}

/// The reviewed expectations a runner invocation binds: the pending lists
/// for both chains and, for apply, the producing plan's binding. Grouped so
/// the `Fixture::run*` helpers stay within the argument limit without a
/// clippy waiver.
#[derive(Default)]
struct RunExpect<'a> {
    expected_pending: Option<&'a str>,
    expected_store_pending: Option<&'a str>,
    plan_binding: Option<(&'a str, &'a str, &'a str, &'a str)>,
}

impl<'a> RunExpect<'a> {
    fn pending(expected_pending: Option<&'a str>, expected_store_pending: Option<&'a str>) -> Self {
        Self {
            expected_pending,
            expected_store_pending,
            plan_binding: None,
        }
    }

    fn bound(
        expected_pending: Option<&'a str>,
        expected_store_pending: Option<&'a str>,
        plan_binding: (&'a str, &'a str, &'a str, &'a str),
    ) -> Self {
        Self {
            expected_pending,
            expected_store_pending,
            plan_binding: Some(plan_binding),
        }
    }
}

struct Fixture {
    admin: PgConnection,
    host: String,
    database: String,
    outsider: String,
    mlogin: String,
    rologin: String,
    /// Holds both groups: connects and `SET ROLE`s to the RO group, but is not RO only.
    bothlogin: String,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let url = std::env::var("TWO_TEST_DATABASE_URL")?;
        let ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
        assert!(url_allowed(&url, ci), "non-test database refused");
        let host = if url.contains("@127.0.0.1:") {
            "127.0.0.1"
        } else {
            "agent-testdb"
        };
        let mut admin = PgConnection::connect_with(&admin_options(host, "agent_test")).await?;
        let tag = fixture_tag();
        let database = format!("two_bot_staging_fx_{tag}");
        let outsider = format!("stg_fx_outsider_{tag}");
        let mlogin = format!("stg_fx_mlogin_{tag}");
        let rologin = format!("stg_fx_rologin_{tag}");
        let bothlogin = format!("stg_fx_bothlogin_{tag}");
        sqlx::query(
            "DO $$ BEGIN CREATE ROLE two_bot_migrator NOLOGIN; \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$",
        )
        .execute(&mut admin)
        .await?;
        sqlx::query(
            "DO $$ BEGIN CREATE ROLE two_bot_migrator_ro NOLOGIN; \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$",
        )
        .execute(&mut admin)
        .await?;
        for sql in [
            format!("CREATE DATABASE {database}"),
            format!("CREATE ROLE {outsider} LOGIN"),
            format!("CREATE ROLE {mlogin} LOGIN"),
            format!("CREATE ROLE {rologin} LOGIN"),
            format!("CREATE ROLE {bothlogin} LOGIN"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&mut admin)
                .await?;
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT CONNECT ON DATABASE {database} TO two_bot_migrator, two_bot_migrator_ro"
        )))
        .execute(&mut admin)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT two_bot_migrator TO {mlogin}"
        )))
        .execute(&mut admin)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT two_bot_migrator_ro TO {rologin}"
        )))
        .execute(&mut admin)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT two_bot_migrator, two_bot_migrator_ro TO {bothlogin}"
        )))
        .execute(&mut admin)
        .await?;
        for role in ["two_bot_migrator_ro_plan", "two_bot_migrator_apply"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DO $$ BEGIN CREATE ROLE {role} NOLOGIN; \
                 EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
            )))
            .execute(&mut admin)
            .await?;
        }
        sqlx::query(
            "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_auth_members am \
             JOIN pg_roles r ON r.oid = am.member \
             JOIN pg_roles m ON m.oid = am.roleid \
             WHERE r.rolname = 'two_bot_migrator_ro_plan' \
             AND m.rolname = 'two_bot_migrator_ro') THEN \
             GRANT two_bot_migrator_ro TO two_bot_migrator_ro_plan; END IF; END $$",
        )
        .execute(&mut admin)
        .await?;
        let mut scratch = PgConnection::connect_with(&admin_options(host, &database)).await?;
        sqlx::query("ALTER SCHEMA public OWNER TO two_bot_migrator")
            .execute(&mut scratch)
            .await?;
        sqlx::query("REVOKE CREATE ON SCHEMA public FROM PUBLIC")
            .execute(&mut scratch)
            .await?;
        sqlx::query("GRANT USAGE ON SCHEMA public TO two_bot_migrator_ro")
            .execute(&mut scratch)
            .await?;
        scratch.close().await?;
        Ok(Self {
            admin,
            host: host.to_owned(),
            database,
            outsider,
            mlogin,
            rologin,
            bothlogin,
        })
    }

    fn url(&self, user: &str, database: &str) -> String {
        format!(
            "postgres://{user}@{}:5432/{database}?sslmode=disable",
            self.host
        )
    }

    async fn run(
        &self,
        mode: &str,
        url: Option<String>,
        host: &str,
        db: &str,
        expect: RunExpect<'_>,
    ) -> (i32, String, String) {
        self.run_with_stray(mode, url, None, host, db, expect).await
    }

    /// Like [`Self::run`], but also sets `stray` as the OTHER mode's binding:
    /// proves a mode never borrows the credential reserved for the other one.
    async fn run_with_stray(
        &self,
        mode: &str,
        url: Option<String>,
        stray: Option<String>,
        host: &str,
        db: &str,
        expect: RunExpect<'_>,
    ) -> (i32, String, String) {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_staging-migrate"));
        cmd.args([
            "--target",
            "staging",
            mode,
            "--source-sha",
            SHA,
            "--staging-host",
            host,
            "--staging-database",
            db,
            "--recovery-evidence-ref",
            "TOG-fixture#recovery",
            "--acl-plan-ref",
            "TOG-fixture#acl",
        ]);
        if let Some(list) = expect.expected_pending {
            cmd.args(["--expected-pending", list]);
        }
        if let Some(list) = expect.expected_store_pending {
            cmd.args(["--expected-store-pending", list]);
        }
        if let Some((hash, store_hash, run_id, manifest_path)) = expect.plan_binding {
            cmd.args([
                "--plan-manifest-sha256",
                hash,
                "--store-plan-manifest-sha256",
                store_hash,
                "--plan-run-id",
                run_id,
                "--plan-manifest-path",
                manifest_path,
            ]);
        }
        let (binding, other) = if mode != "--apply" {
            (
                "TWO_BOT_STAGING_PLAN_DATABASE_URL",
                "TWO_BOT_STAGING_MIGRATOR_DATABASE_URL",
            )
        } else {
            (
                "TWO_BOT_STAGING_MIGRATOR_DATABASE_URL",
                "TWO_BOT_STAGING_PLAN_DATABASE_URL",
            )
        };
        for key in [
            "TWO_BOT_STAGING_PLAN_DATABASE_URL",
            "TWO_BOT_STAGING_MIGRATOR_DATABASE_URL",
            "TWO_BOT_PRODUCTION_PLAN_DATABASE_URL",
            "TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL",
            "PGOPTIONS",
            "PGPASSFILE",
            "PGSERVICE",
        ] {
            cmd.env_remove(key);
        }
        cmd.env("TWO_DATABASE_TLS", "local-only");
        if let Some(url) = url {
            cmd.env(binding, url);
        }
        if let Some(stray) = stray {
            cmd.env(other, stray);
        }
        let out = cmd.output().await.expect("spawn staging-migrate");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    async fn scratch(&self) -> Result<PgConnection, sqlx::Error> {
        PgConnection::connect_with(&admin_options(&self.host, &self.database)).await
    }

    async fn migrator_pool(&self) -> Result<sqlx::PgPool, sqlx::Error> {
        let options = PgConnectOptions::new_without_pgpass()
            .host(&self.host)
            .port(5432)
            .username(&self.mlogin)
            .password("")
            .database(&self.database)
            .ssl_mode(PgSslMode::Disable);
        PgPoolOptions::new()
            .max_connections(1)
            .after_connect(|conn: &mut PgConnection, _meta| {
                Box::pin(async move {
                    conn.execute("SET ROLE two_bot_migrator").await?;
                    Ok::<_, sqlx::Error>(())
                })
            })
            .connect_with(options)
            .await
    }

    /// A session as the read-only plan login with its group assumed, exactly
    /// as the runner's `after_connect` does for `--plan`.
    async fn ro_session(&self) -> Result<PgConnection, sqlx::Error> {
        let options = PgConnectOptions::new_without_pgpass()
            .host(&self.host)
            .port(5432)
            .username(&self.rologin)
            .password("")
            .database(&self.database)
            .ssl_mode(PgSslMode::Disable);
        let mut conn = PgConnection::connect_with(&options).await?;
        conn.execute("SET ROLE two_bot_migrator_ro").await?;
        Ok(conn)
    }

    async fn finish(mut self) -> TestResult {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE {} WITH (FORCE)",
            self.database
        )))
        .execute(&mut self.admin)
        .await?;
        for role in [&self.outsider, &self.mlogin, &self.rologin, &self.bothlogin] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE {role}")))
                .execute(&mut self.admin)
                .await?;
        }
        self.admin.close().await?;
        Ok(())
    }
}

fn manifest(stdout: &str) -> Value {
    serde_json::from_str(stdout).expect("manifest json")
}

/// Snapshot a plan run's stdout to a temp file, mirroring the workflow's
/// `staging-migrate-manifest.json` artifact. The caller passes the path as
/// `--plan-manifest-path` so apply proves the bound hash against the
/// producing plan's manifest. Returns the path; the OS reclaims temp files.
fn snapshot_plan_manifest(stdout: &str) -> String {
    let path = std::env::temp_dir().join(format!("staging-migrate-db-plan-{}.json", fixture_tag()));
    std::fs::write(&path, stdout).expect("plan snapshot must be writable");
    path.to_string_lossy().into_owned()
}

fn pending_list(value: &Value) -> Vec<i64> {
    value
        .as_array()
        .expect("pending list")
        .iter()
        .map(|v| v.as_i64().expect("version"))
        .collect()
}

/// Seed the 29-version staging state through a filtered SQLx migrator, as the
/// non-superuser member login with SET ROLE on the single pooled connection.
async fn seed_staging_state(fx: &Fixture) -> TestResult {
    let pool = fx.migrator_pool().await?;
    let seed: Vec<_> = two_bot_cutover::staging_migrate::MIGRATOR
        .iter()
        .filter(|m| SEED_VERSIONS.contains(&m.version))
        .cloned()
        .collect();
    assert_eq!(
        seed.len(),
        SEED_VERSIONS.len(),
        "seed must cover 29 versions"
    );
    Migrator::with_migrations(seed).run(&pool).await?;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn warning_history_recovers_on_current_schema() -> TestResult {
    warning_history_recovery::exercise(false).await
}

#[tokio::test]
async fn warning_history_recovers_on_retained_schema() -> TestResult {
    warning_history_recovery::exercise(true).await
}

#[tokio::test]
async fn five_rank_website_views_become_two_through_the_runner() -> TestResult {
    two_rank_web_views::upgrade().await
}

#[tokio::test]
async fn a_new_database_without_website_views_still_gets_two_ranks() -> TestResult {
    two_rank_web_views::fresh().await
}

async fn release_apply_observations(
    admin: &mut PgConnection,
) -> Result<(bool, bool, bool, bool), sqlx::Error> {
    sqlx::query_as(
        "SELECT (SELECT is_called FROM fixture_release_order.cutover_read),
                (SELECT is_called FROM fixture_release_order.store_read),
                (SELECT is_called FROM fixture_release_order.ddl_attempt),
                (SELECT is_called FROM fixture_release_order.grant_attempt)",
    )
    .fetch_one(admin)
    .await
}

async fn locked_release_pre_ledger_drift_refuses_before_ddl_and_grants() -> TestResult {
    use two_bot_cutover::staging_migrate::apply_release_schema;

    let fx = Fixture::new().await?;
    let mut admin = fx.scratch().await?;
    let pool = fx.migrator_pool().await?;
    let ReleaseLedgers { pre, .. } = seed_release_pre(&mut admin, &pool).await?;
    let [cutover, store] = [&pre[0][..], &pre[1][..]];
    admin.lock().await?;
    sqlx::raw_sql(include_str!("fixtures/release_apply_order.sql"))
        .execute(&mut admin)
        .await?;
    admin.unlock().await?;
    for (table, approved) in [
        ("public._sqlx_migrations", cutover),
        ("public._two_bot_migrations", store),
    ] {
        let row = approved.last().expect("seeded PRE ledger");
        for (change, changed_version) in [
            ("version = -1", -1),
            ("checksum = decode(repeat('00', 48), 'hex')", row.version),
            ("description = 'changed synthetic PRE row'", row.version),
        ] {
            let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET {change} WHERE version = $1"
            )))
            .bind(row.version)
            .execute(&mut admin)
            .await?;
            assert_eq!(changed.rows_affected(), 1, "{table}: {change}");

            let error = apply_release_schema(&pool, cutover, store, None)
                .await
                .expect_err("changed PRE ledger was applied");
            assert_eq!(
                error.to_string(),
                "refused: release schema baseline changed",
                "{table}: {change}"
            );
            assert_eq!(
                release_apply_observations(&mut admin).await?,
                (true, true, false, false),
                "{table}: {change}"
            );

            let restored = sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET version = $1, checksum = decode($2, 'hex'), description = $3
                 WHERE version = $4"
            )))
            .bind(row.version)
            .bind(&row.checksum_hex)
            .bind(&row.description)
            .bind(changed_version)
            .execute(&mut admin)
            .await?;
            assert_eq!(restored.rows_affected(), 1, "restore {table}: {change}");
            sqlx::query(
                "SELECT setval('fixture_release_order.cutover_read', 1, false),
                        setval('fixture_release_order.store_read', 1, false)",
            )
            .execute(&mut admin)
            .await?;
        }
    }
    apply_release_schema(&pool, cutover, store, None).await?;
    assert_eq!(
        release_apply_observations(&mut admin).await?,
        (true, true, true, true),
        "valid PRE ledgers must reach both DDL and grants after the locked reads"
    );
    pool.close().await;
    admin.close().await?;
    fx.finish().await
}

struct ReleaseLedgers {
    pre: Vec<Vec<LedgerRow>>,
    expanded: Vec<Vec<LedgerRow>>,
}

async fn seed_release_pre(
    admin: &mut PgConnection,
    pool: &PgPool,
) -> Result<ReleaseLedgers, Box<dyn std::error::Error + Send + Sync>> {
    use two_bot_core::database_roles::{plan_for_phase, Phase};

    // SQLx creates the ledgers as the migrator. Set their storage options
    // before seeding so autoanalyze cannot start on the populated ledgers.
    let mut setup = pool.begin().await?;
    for chain in [Chain::Cutover, Chain::Store] {
        setup.ensure_migrations_table(chain.table()).await?;
    }
    sqlx::raw_sql(
        "ALTER TABLE public._sqlx_migrations SET (autovacuum_enabled = false);
         ALTER TABLE public._two_bot_migrations SET (autovacuum_enabled = false);",
    )
    .execute(&mut *setup)
    .await?;
    setup.commit().await?;

    let mut pre = Vec::new();
    let mut expanded = Vec::new();
    for (chain, limit, release_tip) in [(Chain::Cutover, 473, 482), (Chain::Store, 465, 478)] {
        let source = chain.migrator()?;
        expanded.push(
            source
                .iter()
                .filter(|m| m.version <= release_tip)
                .map(|m| LedgerRow {
                    version: m.version,
                    description: m.description.to_string(),
                    success: true,
                    checksum_hex: hex::encode(&m.checksum),
                })
                .collect::<Vec<_>>(),
        );
        let mut seed = Migrator::with_migrations(
            source
                .iter()
                .filter(|migration| migration.version <= limit)
                .cloned()
                .collect(),
        );
        seed.dangerous_set_table_name(chain.table());
        seed.run(pool).await?;
        pre.push(
            seed.iter()
                .map(|m| LedgerRow {
                    version: m.version,
                    description: m.description.to_string(),
                    success: true,
                    checksum_hex: hex::encode(&m.checksum),
                })
                .collect::<Vec<_>>(),
        );
    }
    sqlx::raw_sql(
        "ALTER TABLE public.web_contract_meta SET (autovacuum_enabled = false);
         ALTER TABLE public.event_instance_windows SET (autovacuum_enabled = false);
         ALTER TABLE public.internal_action_log SET (autovacuum_enabled = false);",
    )
    .execute(&mut *admin)
    .await?;
    let (contract, _) = include_str!("../../../sql/web_v1.sql")
        .split_once("-- Voice heat contract 1.1:")
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(contract))
        .execute(&mut *admin)
        .await?;
    for group in ["two_bot_runtime", "two_web_reader"] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DO $$ BEGIN CREATE ROLE {group} NOLOGIN;
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
        )))
        .execute(&mut *admin)
        .await?;
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(plan_for_phase(Phase::Bootstrap)))
        .execute(&mut *admin)
        .await?;
    Ok(ReleaseLedgers { pre, expanded })
}

#[tokio::test]
async fn post_0482_expansion_reverts_both_chains_when_role_readback_fails() -> TestResult {
    use two_bot_cutover::staging_migrate::{
        apply_expansion, apply_release_schema, expansion_migrator, expansion_verification_sql,
    };

    let fx = Fixture::new().await?;
    let mut admin = fx.scratch().await?;
    let pool = fx.migrator_pool().await?;
    let ReleaseLedgers { pre, .. } = seed_release_pre(&mut admin, &pool).await?;
    let baseline = apply_release_schema(&pool, &pre[0], &pre[1], None).await?;
    let cutover = expansion_migrator(Chain::Cutover)?;
    let store = expansion_migrator(Chain::Store)?;
    let findings = || async {
        let mut tx = pool.begin().await?;
        sqlx::raw_sql("SET TRANSACTION READ ONLY; SET LOCAL search_path = pg_catalog, pg_temp;")
            .execute(&mut *tx)
            .await?;
        let rows: Vec<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(expansion_verification_sql()))
                .fetch_all(&mut *tx)
                .await?;
        tx.rollback().await?;
        Ok::<_, sqlx::Error>(json!(rows))
    };
    let approved = findings().await?;
    let mut altered: Vec<_> = cutover.iter().cloned().collect();
    altered
        .iter_mut()
        .find(|migration| migration.version == 483)
        .unwrap()
        .no_tx = true;
    let nontransactional = Migrator::with_migrations(altered);
    for (source, audit, expected) in [
        (
            &cutover,
            &json!([]),
            "refused: release role baseline changed",
        ),
        (
            &nontransactional,
            &approved,
            "refused: release requires transactional up migrations",
        ),
    ] {
        let error = apply_expansion(
            &pool,
            (source, &store),
            (&baseline.cutover, &baseline.store),
            audit,
        )
        .await
        .expect_err("unapproved expansion must be refused");
        assert_eq!(error.to_string(), expected);
    }

    admin
        .execute("GRANT SELECT ON public.event_store TO two_web_reader")
        .await?;
    let error = apply_expansion(
        &pool,
        (&cutover, &store),
        (&baseline.cutover, &baseline.store),
        &findings().await?,
    )
    .await
    .expect_err("role drift after expansion must roll back both ledgers");
    assert_eq!(
        error.to_string(),
        "failed: release schema or role readback refused"
    );
    let restored: (i64, i64, String, bool) = sqlx::query_as(
        "SELECT (SELECT max(version) FROM public._sqlx_migrations),
                (SELECT max(version) FROM public._two_bot_migrations),
                (SELECT contract_version FROM public.web_contract_meta WHERE singleton),
                to_regclass('web_v1.guild_game_activity') IS NULL",
    )
    .fetch_one(&mut admin)
    .await?;
    assert_eq!(restored, (482, 478, "1.1".to_owned(), true));

    admin
        .execute("REVOKE SELECT ON public.event_store FROM two_web_reader")
        .await?;
    let (cutover_after, store_after) = apply_expansion(
        &pool,
        (&cutover, &store),
        (&baseline.cutover, &baseline.store),
        &findings().await?,
    )
    .await?;
    assert_eq!(cutover_after.last().map(|row| row.version), Some(502));
    assert_eq!(store_after.last().map(|row| row.version), Some(490));
    assert_eq!(findings().await?, json!([]));
    let newer_function_absent: bool =
        sqlx::query_scalar("SELECT to_regprocedure('public.gateway_apply_funnel()') IS NULL")
            .fetch_one(&mut admin)
            .await?;
    assert!(newer_function_absent);
    let replay = apply_expansion(
        &pool,
        (&cutover, &store),
        (&baseline.cutover, &baseline.store),
        &approved,
    )
    .await
    .expect_err("committed expansion must reject its original baseline");
    assert_eq!(
        replay.to_string(),
        "refused: release schema baseline changed"
    );
    pool.close().await;
    admin.close().await?;
    fx.finish().await
}

async fn release_schema_is_atomic_across_migrations_contract_and_grants() -> TestResult {
    use two_bot_cutover::staging_migrate::{
        apply_release_schema, classify_interrupted_release, confirm_release_pre,
        recover_release_schema, undo_release_schema,
    };

    let fx = Fixture::new().await?;
    let mut admin = fx.scratch().await?;
    let pool = fx.migrator_pool().await?;
    let ReleaseLedgers {
        pre: mut expected,
        expanded,
    } = seed_release_pre(&mut admin, &pool).await?;
    let confirm_pre = || confirm_release_pre(&pool, &expected[0], &expected[1]);
    let classify = || classify_interrupted_release(&pool, &expanded[0], &expanded[1], None);
    confirm_pre().await?;
    assert_eq!(json!(classify().await?), json!({"state": "pre"}));

    sqlx::raw_sql("BEGIN; LOCK TABLE public.web_contract_meta IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut admin)
        .await?;
    let busy = apply_release_schema(&pool, &expected[0], &expected[1], None).await;
    let classified = classify().await;
    admin.execute("ROLLBACK").await?;
    assert_eq!(
        busy.unwrap_err().to_string(),
        "failed: release schema tables busy or unavailable"
    );
    assert_eq!(
        classified.unwrap_err().to_string(),
        "failed: release inverse ledgers busy or unavailable"
    );

    admin
        .execute("GRANT CREATE ON SCHEMA public TO two_bot_runtime")
        .await?;
    let error = apply_release_schema(&pool, &expected[0], &expected[1], None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        two_bot_cutover::staging_migrate::RunError::Failed(message, _)
            if message == "release schema or role readback refused"
    ));
    assert!(confirm_pre().await.is_err());
    let pre: (i64, i64, String, bool) = sqlx::query_as(
        "SELECT (SELECT max(version) FROM _sqlx_migrations),
                (SELECT max(version) FROM _two_bot_migrations),
                (SELECT contract_version FROM web_contract_meta WHERE singleton),
                to_regclass('public.voice_heat_hours') IS NULL
                  AND to_regclass('web_v1.voice_heat') IS NULL
                  AND to_regclass('public.live_sequence_watermarks') IS NULL",
    )
    .fetch_one(&mut admin)
    .await?;
    assert_eq!(pre, (473, 465, "1.0".to_owned(), true));
    admin
        .execute("REVOKE CREATE ON SCHEMA public FROM two_bot_runtime")
        .await?;
    let applied = apply_release_schema(&pool, &expected[0], &expected[1], None).await?;
    let (cutover, store) = (applied.cutover, applied.store);
    // The inverse locks these new tables too. Set the options while the
    // tables are still empty, before exercising the watermark guard.
    sqlx::raw_sql(
        "ALTER TABLE public.voice_heat_hours SET (autovacuum_enabled = false);
         ALTER TABLE public.event_attendance_windows SET (autovacuum_enabled = false);
         ALTER TABLE public.event_voice_sessions SET (autovacuum_enabled = false);
         ALTER TABLE public.live_sequence_watermarks SET (autovacuum_enabled = false);",
    )
    .execute(&mut admin)
    .await?;
    assert_eq!(cutover.len(), expected[0].len() + 5);
    assert_eq!(store.len(), expected[1].len() + 1);
    let installed: bool = sqlx::query_scalar(
        "SELECT (SELECT contract_version = '1.1' FROM web_contract_meta WHERE singleton)
            AND to_regclass('web_v1.voice_heat') IS NOT NULL
            AND has_table_privilege('two_web_reader', 'web_v1.voice_heat', 'SELECT')
            AND has_table_privilege('two_bot_runtime', 'public.live_sequence_watermarks', 'UPDATE')
            AND NOT has_table_privilege('two_bot_runtime', 'public.live_sequence_watermarks', 'DELETE')",
    )
    .fetch_one(&mut admin)
    .await?;
    assert!(installed);
    assert!(
        apply_release_schema(&pool, &expected[0], &expected[1], None)
            .await
            .is_err()
    );
    assert_eq!(
        undo_release_schema(&pool, &cutover, &expected[1])
            .await
            .unwrap_err()
            .to_string(),
        "refused: release inverse post-apply evidence changed"
    );
    let mut reader = admin.begin().await?;
    reader
        .execute("LOCK TABLE public._sqlx_migrations IN ACCESS SHARE MODE")
        .await?;
    let busy = undo_release_schema(&pool, &cutover, &store).await;
    reader.rollback().await?;
    assert_eq!(
        busy.unwrap_err().to_string(),
        "failed: guarded release inverse refused or failed"
    );
    admin
        .execute("INSERT INTO live_sequence_watermarks (guild_id, seq) VALUES ('1', 1)")
        .await?;
    assert_eq!(
        undo_release_schema(&pool, &cutover, &store)
            .await
            .unwrap_err()
            .to_string(),
        "failed: guarded release inverse refused or failed"
    );
    let preserved: i64 = sqlx::query_scalar("SELECT count(*) FROM live_sequence_watermarks")
        .fetch_one(&mut admin)
        .await?;
    assert_eq!(preserved, 1);
    admin
        .execute("DELETE FROM live_sequence_watermarks WHERE guild_id = '1'")
        .await?;
    let expected_fence: String = sqlx::query_scalar(
        "SELECT encode(sha256(timestamptz_send(installed_on)), 'hex') FROM _sqlx_migrations WHERE version = 475",
    )
    .fetch_one(&mut admin)
    .await?;
    assert_eq!(applied.attendance_fence_sha256, expected_fence);
    assert_eq!(
        json!(classify().await?),
        json!({"state": "post", "attendance_fence_sha256": expected_fence})
    );
    let receipt: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint
         WHERE conrelid = 'public.internal_action_log'::regclass AND conname = 'internal_action_log_receipt_check'",
    )
    .fetch_one(&mut admin)
    .await?;
    let unenforced = format!("{} NOT ENFORCED", receipt.trim_end_matches(" NOT VALID"));
    for definition in ["CHECK (true) NOT VALID", &unenforced, &receipt] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE public.internal_action_log DROP CONSTRAINT internal_action_log_receipt_check,
             ADD CONSTRAINT internal_action_log_receipt_check {definition}"
        )))
        .execute(&mut admin)
        .await?;
        if definition != receipt {
            assert!(classify().await.is_err());
        }
    }
    assert!(
        recover_release_schema(&pool, &cutover, &store, Some(&"0".repeat(64)))
            .await
            .is_err()
    );
    admin.execute("ALTER TABLE public.event_instance_windows ALTER COLUMN attendance_recovered_at DROP DEFAULT").await?;
    assert!(classify().await.is_err());
    let refused = recover_release_schema(&pool, &cutover, &store, Some(&expected_fence)).await;
    assert_eq!(
        refused.unwrap_err().to_string(),
        "failed: release inverse readback refused"
    );
    admin
        .execute("SELECT 1 FROM public.live_sequence_watermarks LIMIT 0")
        .await?;
    admin.execute("ALTER TABLE public.event_instance_windows ALTER COLUMN attendance_recovered_at SET DEFAULT CURRENT_TIMESTAMP").await?;
    let (restored_cutover, restored_store) = recover_release_schema(
        &pool,
        &cutover,
        &store,
        Some(&applied.attendance_fence_sha256),
    )
    .await?;
    assert!(confirm_pre().await.is_err());
    assert!(classify().await.is_err());
    assert_eq!(
        recover_release_schema(&pool, &cutover, &store, Some(&expected_fence)).await?,
        (restored_cutover.clone(), restored_store.clone())
    );
    admin
        .execute("UPDATE public.web_contract_meta SET contract_version = '1.1' WHERE singleton")
        .await?;
    assert_eq!(
        recover_release_schema(&pool, &cutover, &store, Some(&expected_fence))
            .await
            .unwrap_err()
            .to_string(),
        "failed: release restored state refused"
    );
    admin
        .execute("UPDATE public.web_contract_meta SET contract_version = '1.0' WHERE singleton")
        .await?;
    admin
        .execute("ALTER TABLE public.event_instance_windows ALTER COLUMN attendance_recovered_at DROP DEFAULT")
        .await?;
    assert_eq!(
        recover_release_schema(&pool, &cutover, &store, Some(&expected_fence))
            .await
            .unwrap_err()
            .to_string(),
        "failed: release restored state refused"
    );
    expected[0].push(cutover.into_iter().find(|row| row.version == 475).unwrap());
    assert_eq!(restored_cutover, expected[0]);
    assert_eq!(restored_store, expected[1]);
    let prior_contract: bool = sqlx::query_scalar(
        "SELECT (SELECT contract_version = '1.0' FROM web_contract_meta WHERE singleton)
            AND to_regclass('web_v1.voice_heat') IS NULL
            AND to_regclass('public.event_voice_sessions_id_seq') IS NULL
            AND to_regclass('public.live_sequence_watermarks') IS NULL",
    )
    .fetch_one(&mut admin)
    .await?;
    assert!(prior_contract);
    let retained = Some(expected_fence.as_str());
    let apply_retained =
        |fence| apply_release_schema(&pool, &restored_cutover, &restored_store, fence);
    assert!(apply_retained(retained).await.is_err());
    admin
        .execute("ALTER TABLE public.event_instance_windows ALTER COLUMN attendance_recovered_at SET DEFAULT CURRENT_TIMESTAMP")
        .await?;
    let ro = Some(fx.url(&fx.rologin, &fx.database));
    let (code, plan, stderr) = fx
        .run("--plan", ro, &fx.host, &fx.database, Default::default())
        .await;
    assert_eq!(code, 0, "{stderr}");
    let plan: Value = serde_json::from_str(&plan)?;
    let expected_pending: Vec<_> = [479, 480, 481, 482]
        .into_iter()
        .chain(
            two_bot_cutover::staging_migrate::MIGRATOR
                .iter()
                .filter(|m| m.version > 482)
                .map(|m| m.version),
        )
        .collect();
    assert_eq!(plan["pending_before"], json!(expected_pending));
    if expected_pending.len() == 4 {
        assert_eq!(plan["attendance_fence_sha256"], expected_fence);
    } else {
        assert!(
            plan.get("attendance_fence_sha256").is_none(),
            "a later pending migration must not join the protected recovery bundle"
        );
    }
    let classify_retained =
        |fence| classify_interrupted_release(&pool, &expanded[0], &expanded[1], fence);
    let wrong = "0".repeat(64);
    assert!(apply_retained(Some(&wrong)).await.is_err());
    let reapplied = apply_retained(retained).await?;
    assert_eq!(reapplied.cutover.len() - restored_cutover.len(), 4);
    assert_eq!(reapplied.attendance_fence_sha256, expected_fence);
    assert_eq!(
        json!(classify_retained(retained).await?),
        json!({"state": "post", "attendance_fence_sha256": expected_fence})
    );
    assert!(classify_retained(Some(&wrong)).await.is_err());
    assert_eq!(
        recover_release_schema(&pool, &reapplied.cutover, &reapplied.store, retained).await?,
        (restored_cutover, restored_store),
    );
    assert_eq!(
        json!(classify_retained(retained).await?),
        json!({"state": "retained", "attendance_fence_sha256": expected_fence})
    );
    pool.close().await;
    admin.close().await?;
    fx.finish().await
}

fn attendance_psql(fx: &Fixture, login: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("psql");
    command.env_clear().kill_on_drop(true).args([
        "-XqAtw",
        "--dbname",
        &format!("{}&connect_timeout=5", fx.url(login, &fx.database)),
    ]);
    command
}

async fn attendance_readback(
    fx: &Fixture,
    login: &str,
    database: &str,
    role: &str,
    phase: &str,
    legacy: &str,
    fence: &str,
) -> (bool, String) {
    let out = attendance_psql(fx, login)
        .args([
            "--file",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../sql/attendance_0475_readback.sql"
            ),
            "--set",
            &format!("expected_database={database}"),
            "--set",
            &format!("expected_role={role}"),
            "--set",
            &format!("phase={phase}"),
            "--set",
            &format!("expected_legacy={legacy}"),
            "--set",
            &format!("expected_fence={fence}"),
        ])
        .output()
        .await
        .expect("run readback with the CI PostgreSQL client");
    (out.status.success(), String::from_utf8(out.stdout).unwrap())
}

async fn previous_attendance_reader(fx: &Fixture) -> Vec<u8> {
    let out = attendance_psql(fx, &fx.outsider)
        .args([
            "--command",
            "SELECT instance_starts_at, starts_at, ends_at,
                    NOT identity_ambiguous AND revoked_at IS NULL
                    AND status IN ('scheduled', 'active')
             FROM event_instance_windows WHERE event_id = 'fixture-event' AND is_current",
        ])
        .output()
        .await
        .expect("run previous event-voice reader");
    assert!(out.status.success());
    assert_eq!(out.stdout.iter().filter(|&&byte| byte == b'\n').count(), 1);
    assert!(out.stdout.ends_with(b"|t\n"));
    out.stdout
}

async fn applies_missing_0475_after_0481_and_reads_back_both_ledgers() -> TestResult {
    use two_bot_cutover::staging_migrate::MIGRATOR;

    let fx = Fixture::new().await?;
    let pool = fx.migrator_pool().await?;
    let seed = MIGRATOR
        .iter()
        .filter(|m| m.version != 475)
        .cloned()
        .collect();
    Migrator::with_migrations(seed).run(&pool).await?;
    two_bot_store::migrate(&pool).await?;
    pool.close().await;
    let mut conn = fx.scratch().await?;
    conn.execute(
        "GRANT SELECT ON public._sqlx_migrations, public._two_bot_migrations TO two_bot_migrator_ro",
    )
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "GRANT SELECT ON public.event_instance_windows TO {}",
        fx.outsider
    )))
    .execute(&mut conn)
    .await?;
    let db = &fx.database;
    let reader = &fx.outsider;
    let (ok, empty_baseline) =
        attendance_readback(&fx, reader, db, reader, "capture", "", "").await;
    assert!(ok, "unexpected empty capture result {empty_baseline:?}");
    let empty_fields: Vec<_> = empty_baseline.split_whitespace().collect();
    let ["empty", "0", empty_legacy, "0", _] = empty_fields.as_slice() else {
        panic!("unexpected empty capture summary {empty_baseline:?}");
    };
    conn.execute(
        "INSERT INTO public.event_instance_windows
           (guild_id, event_id, instance_starts_at, starts_at, status, observed_at)
         VALUES ('fixture-guild', 'fixture-event', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                 'active', '2026-01-01T00:00:00.000Z'),
                ('fixture-other', 'fixture-missed', '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z',
                 'missing', '2026-01-02T00:00:00.000Z')",
    )
    .await?;
    let boundary_column = "SELECT data_type, is_nullable FROM information_schema.columns
                           WHERE table_schema = 'public' AND table_name = 'event_instance_windows'
                             AND column_name = 'attendance_recovered_at'";
    let before: Option<(String, String)> = sqlx::query_as(boundary_column)
        .fetch_optional(&mut conn)
        .await?;
    assert!(before.is_none());

    let (host, db) = (&fx.host, &fx.database);
    let legacy_reader_result = previous_attendance_reader(&fx).await;
    let (ok, baseline) = attendance_readback(&fx, reader, db, reader, "capture", "", "").await;
    assert!(ok, "unexpected capture result {baseline:?}");
    let fields: Vec<_> = baseline.split_whitespace().collect();
    let ["ok", "2", legacy, "0", before_fence] = fields.as_slice() else {
        panic!("unexpected capture summary {baseline:?}");
    };
    assert_eq!(legacy.len(), 64);
    assert_eq!(before_fence.len(), 64);
    for (database, role, phase, digest) in [
        ("wrong_database", reader.as_str(), "capture", ""),
        (db.as_str(), fx.rologin.as_str(), "capture", ""),
        (db.as_str(), reader.as_str(), "before", ""),
        (db.as_str(), reader.as_str(), "after", *legacy),
    ] {
        assert_eq!(
            attendance_readback(&fx, reader, database, role, phase, digest, "").await,
            (false, "refused_binding\n".to_owned())
        );
    }
    let wrong_checksum = "0".repeat(64);
    assert_eq!(
        attendance_readback(&fx, reader, db, reader, "after", legacy, &wrong_checksum).await,
        (false, "refused_schema\n".to_owned())
    );
    assert_eq!(
        attendance_readback(&fx, &fx.mlogin, db, &fx.mlogin, "capture", "", "").await,
        (false, "refused_binding\n".to_owned())
    );
    let (ok, no_grant) =
        attendance_readback(&fx, &fx.rologin, db, &fx.rologin, "capture", "", "").await;
    assert!(!ok && no_grant.is_empty());
    let denied = attendance_psql(&fx, reader)
        .args(["--command", "SELECT count(*) FROM public._sqlx_migrations"])
        .output()
        .await?;
    assert!(!denied.status.success() && denied.stdout.is_empty());
    assert_eq!(
        attendance_readback(&fx, reader, db, reader, "before", legacy, "").await,
        (true, baseline.clone())
    );

    let (code, stdout, err) = fx
        .run(
            "--plan",
            Some(fx.url(&fx.rologin, db)),
            host,
            db,
            RunExpect::default(),
        )
        .await;
    assert_eq!(code, 0, "{err}");
    let plan = manifest(&stdout);
    let before = plan["ledger_before"].as_array().unwrap();
    assert!(before
        .iter()
        .any(|row| row["version"] == 481 && row["success"] == true));
    assert_eq!(plan["ledger_before"], plan["ledger_after"]);
    assert_eq!(pending_list(&plan["pending_before"]), [475]);
    assert!(pending_list(&plan["pending_store_before"]).is_empty());
    assert!(!plan["ledger_store_before"].as_array().unwrap().is_empty());

    let artifact = snapshot_plan_manifest(&stdout);
    let (code, stdout, err) = fx
        .run(
            "--apply",
            Some(fx.url(&fx.mlogin, db)),
            host,
            db,
            RunExpect::bound(
                Some("475"),
                Some(""),
                (
                    plan["plan_manifest_sha256"].as_str().unwrap(),
                    plan["store_plan_manifest_sha256"].as_str().unwrap(),
                    "424475",
                    &artifact,
                ),
            ),
        )
        .await;
    std::fs::remove_file(artifact)?;
    assert_eq!(code, 0, "{err}");
    let applied = manifest(&stdout);
    assert_eq!(applied["plan_provenance_verified"], true);
    assert_eq!(applied["applied_count"], 1);
    assert_eq!(applied["applied_store_count"], 0);
    assert_eq!(applied["ledger_before"], plan["ledger_before"]);
    assert_eq!(applied["ledger_store_before"], plan["ledger_store_before"]);
    assert_eq!(applied["ledger_store_after"], plan["ledger_store_before"]);
    let mut after = applied["ledger_after"].as_array().unwrap().clone();
    let boundary = after.iter().position(|row| row["version"] == 475).unwrap();
    let applied_row = after.remove(boundary);
    assert_eq!(
        &after, before,
        "only migration 0475 was added to the ledger"
    );
    let expected = MIGRATOR
        .iter()
        .find(|migration| migration.version == 475)
        .unwrap();
    let (success, sha384): (bool, String) = sqlx::query_as(
        "SELECT success, encode(checksum, 'hex') FROM public._sqlx_migrations WHERE version = 475",
    )
    .fetch_one(&mut conn)
    .await?;
    assert!(success);
    assert_eq!(sha384, hex::encode(&expected.checksum));
    assert_eq!(applied_row["success"], success);
    assert_eq!(applied_row["sha384"], sha384);
    let column: (String, String) = sqlx::query_as(boundary_column).fetch_one(&mut conn).await?;
    assert_eq!(
        column,
        ("timestamp with time zone".to_owned(), "YES".to_owned())
    );
    let mut ledger_reader = fx.ro_session().await?;
    let expected_fence: String = sqlx::query_scalar(
        "SELECT encode(sha256(timestamptz_send(installed_on)), 'hex')
           FROM public._sqlx_migrations WHERE version = 475 AND success",
    )
    .fetch_one(&mut ledger_reader)
    .await?;
    ledger_reader.close().await?;
    let (ok, migrated) =
        attendance_readback(&fx, reader, db, reader, "after", legacy, &expected_fence).await;
    assert!(ok, "unexpected migrated result {migrated:?}");
    let fields: Vec<_> = migrated.split_whitespace().collect();
    let ["ok", "2", after_legacy, "2", after_fence] = fields.as_slice() else {
        panic!("unexpected migrated summary {migrated:?}");
    };
    assert_eq!(after_legacy, legacy);
    assert_ne!(after_fence, before_fence);

    assert_eq!(previous_attendance_reader(&fx).await, legacy_reader_result);
    assert_eq!(
        attendance_readback(&fx, reader, db, reader, "after", legacy, &expected_fence).await,
        (true, migrated)
    );
    assert_eq!(
        attendance_readback(
            &fx,
            reader,
            db,
            reader,
            "after",
            &wrong_checksum,
            &expected_fence
        )
        .await,
        (false, "refused_data\n".to_owned())
    );
    conn.execute(
        "UPDATE public.event_instance_windows
            SET attendance_recovered_at = attendance_recovered_at - interval '1 second'",
    )
    .await?;
    assert_eq!(
        attendance_readback(&fx, reader, db, reader, "after", legacy, &expected_fence).await,
        (false, "refused_data\n".to_owned())
    );
    conn.execute("UPDATE public.event_instance_windows SET attendance_recovered_at = NULL")
        .await?;
    assert_eq!(
        attendance_readback(&fx, reader, db, reader, "after", legacy, &expected_fence).await,
        (false, "refused_data\n".to_owned())
    );
    conn.execute("DELETE FROM public.event_instance_windows")
        .await?;
    assert_eq!(
        attendance_readback(&fx, reader, db, reader, "after", legacy, &expected_fence).await,
        (false, "refused_data\n".to_owned())
    );
    assert_eq!(
        attendance_readback(
            &fx,
            reader,
            db,
            reader,
            "after",
            empty_legacy,
            &expected_fence
        )
        .await,
        (true, empty_baseline.clone())
    );
    conn.execute("ALTER TABLE public.event_instance_windows ALTER COLUMN attendance_recovered_at DROP DEFAULT")
        .await?;
    assert_eq!(
        attendance_readback(&fx, reader, db, reader, "after", legacy, &expected_fence).await,
        (false, "refused_schema\n".to_owned())
    );
    conn.close().await?;
    fx.finish().await
}

/// Everything that a migration leaves in the schema, without the order of columns.
async fn schema(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT line FROM (
             SELECT 'column ' || c.relname || '.' || a.attname || ' ' || format_type(a.atttypid, a.atttypmod)
                    || ' ' || a.attnotnull || ' ' || COALESCE(pg_get_expr(d.adbin, d.adrelid), '') AS line
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE c.relnamespace = 'public'::regnamespace AND c.relkind IN ('r', 'v', 'p')
               AND a.attnum > 0 AND NOT a.attisdropped
             UNION ALL SELECT 'constraint ' || conrelid::regclass || ' ' || conname || ' ' || pg_get_constraintdef(oid)
             FROM pg_constraint WHERE connamespace = 'public'::regnamespace
             UNION ALL SELECT 'view ' || schemaname || '.' || viewname || ' ' || definition
             FROM pg_views WHERE schemaname IN ('public', 'web_v1')
             UNION ALL SELECT 'index ' || indexdef FROM pg_indexes WHERE schemaname = 'public'
             UNION ALL SELECT 'trigger ' || pg_get_triggerdef(t.oid) FROM pg_trigger t
             JOIN pg_class c ON c.oid = t.tgrelid
             WHERE c.relnamespace = 'public'::regnamespace AND NOT t.tgisinternal
             UNION ALL SELECT 'function ' || pg_get_functiondef(oid) || COALESCE(proacl::text, '')
             FROM pg_proc WHERE pronamespace = 'public'::regnamespace AND prokind = 'f'
             UNION ALL SELECT 'version ' || version || ' ' || encode(checksum, 'hex') FROM _sqlx_migrations
         ) AS lines ORDER BY line",
    )
    .fetch_all(conn)
    .await
}

/// Both ledgers and the website views, for which the role may create a schema.
async fn migrate_with_views(fx: &Fixture, cutover: &Migrator) -> TestResult {
    let pool = fx.migrator_pool().await?;
    cutover.run(&pool).await?;
    two_bot_store::migrate(&pool).await?;
    let mut admin = fx.scratch().await?;
    let on = format!("CREATE ON DATABASE {}", fx.database);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "GRANT {on} TO two_bot_migrator"
    )))
    .execute(&mut admin)
    .await?;
    two_bot_store::apply_web_contract(&pool).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "REVOKE {on} FROM two_bot_migrator"
    )))
    .execute(&mut admin)
    .await?;
    admin.close().await?;
    pool.close().await;
    Ok(())
}

#[tokio::test]
async fn applies_0509_after_0513_to_0515() -> TestResult {
    use two_bot_cutover::staging_migrate::MIGRATOR;

    let fx = Fixture::new().await?;
    let seed: Vec<_> = MIGRATOR
        .iter()
        .filter(|m| m.version != 509)
        .cloned()
        .collect();
    let newest: Vec<_> = seed
        .iter()
        .map(|m| m.version)
        .filter(|v| *v > 508)
        .collect();
    assert_eq!(
        newest,
        [511, 513, 514, 515, 516, 517, 518, 519, 520, 521, 522]
    );
    migrate_with_views(&fx, &Migrator::with_migrations(seed)).await?;
    let mut conn = fx.scratch().await?;
    conn.execute(
        "GRANT SELECT ON public._sqlx_migrations, public._two_bot_migrations TO two_bot_migrator_ro",
    )
    .await?;
    conn.execute(
        "INSERT INTO members (guild_id, member_id, joined_at) VALUES ('1', '2', '2026-12-01T00:00:00.000Z');
         INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at)
         VALUES ('1', 0, 'before', 7, 'wss://made-up.invalid', now());
         INSERT INTO retention_deletion_requests
             (request_id, guild_id, user_id, status, requested_at, completed_at, receipt_id)
         VALUES ('r', '1', '3', 'completed', now() - interval '1 day', now(), 'done')",
    )
    .await?;
    let rows = "SELECT (SELECT jsonb_agg(to_jsonb(m) - 'stay_proven') FROM members m)
                    || (SELECT jsonb_agg(to_jsonb(g) - 'verified_checkpoint') FROM gateway_sessions g)
                    || (SELECT jsonb_agg(to_jsonb(r)) FROM retention_deletion_requests r)";
    let before: Value = sqlx::query_scalar(rows).fetch_one(&mut conn).await?;
    assert_eq!(before.as_array().unwrap().len(), 3);

    let (host, db) = (&fx.host, &fx.database);
    let plan = || {
        fx.run(
            "--plan",
            Some(fx.url(&fx.rologin, db)),
            host,
            db,
            RunExpect::default(),
        )
    };
    let (code, planned, err) = plan().await;
    assert_eq!(code, 0, "{err}");
    let value = manifest(&planned);
    assert_eq!(pending_list(&value["pending_before"]), [509]);
    assert!(pending_list(&value["pending_store_before"]).is_empty());
    let artifact = snapshot_plan_manifest(&planned);
    let binding = (
        value["plan_manifest_sha256"].as_str().unwrap(),
        value["store_plan_manifest_sha256"].as_str().unwrap(),
        "123456789",
        artifact.as_str(),
    );
    let expect = RunExpect::bound(Some("509"), Some(""), binding);
    let (code, applied, err) = fx
        .run("--apply", Some(fx.url(&fx.mlogin, db)), host, db, expect)
        .await;
    assert_eq!(code, 0, "{err}");
    let applied = manifest(&applied);
    assert_eq!(applied["applied_count"], 1);
    assert_eq!(applied["applied_store_count"], 0);
    let mut ledger = applied["ledger_after"].as_array().unwrap().clone();
    let late = ledger.iter().position(|row| row["version"] == 509).unwrap();
    assert_eq!(ledger.remove(late)["success"], true);
    assert_eq!(
        json!(ledger),
        value["ledger_before"],
        "only 0509 was added to the ledger"
    );
    let (code, planned, err) = plan().await;
    assert_eq!(code, 0, "{err}");
    assert!(pending_list(&manifest(&planned)["pending_before"]).is_empty());

    let after: Value = sqlx::query_scalar(rows).fetch_one(&mut conn).await?;
    assert_eq!(after, before, "no row changed");
    let nothing_proven: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM members WHERE stay_proven IS NOT NULL)
            AND NOT EXISTS (SELECT FROM gateway_sessions
                            WHERE verified_checkpoint IS NOT NULL)",
    )
    .fetch_one(&mut conn)
    .await?;
    assert!(nothing_proven, "no backfill");

    let in_order = Fixture::new().await?;
    migrate_with_views(&in_order, &MIGRATOR).await?;
    let mut other = in_order.scratch().await?;
    let (late, in_order_schema) = (schema(&mut conn).await?, schema(&mut other).await?);
    assert!(late
        .iter()
        .any(|line| line.contains("gateway_sessions.verified_checkpoint")));
    assert_eq!(late, in_order_schema);
    let order: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version > 508 ORDER BY installed_on",
    )
    .fetch_all(&mut conn)
    .await?;
    assert_eq!(
        order,
        [511, 513, 514, 515, 516, 517, 518, 519, 520, 521, 522, 509]
    );
    conn.close().await?;
    other.close().await?;
    in_order.finish().await?;
    fx.finish().await
}

async fn recovery_inventory(
    reader: &mut PgConnection,
    query: &str,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(query.to_owned()))
        .fetch_all(reader)
        .await?;
    let [report] = rows.as_slice() else {
        return Err("fixture inventory must return one report".into());
    };
    Ok(report.try_get(0)?)
}

async fn recovery_inventory_distinguishes_absent_and_wrong_kind_objects() -> TestResult {
    let fx = Fixture::new().await?;
    let mut conn = fx.scratch().await?;
    sqlx::raw_sql(
        "CREATE TABLE public._sqlx_migrations (
            version bigint PRIMARY KEY, description text, success boolean, checksum bytea,
            installed_on timestamptz DEFAULT now(), execution_time bigint DEFAULT 0);
         CREATE TABLE public._two_bot_migrations (LIKE public._sqlx_migrations INCLUDING ALL);
         GRANT SELECT ON public._sqlx_migrations, public._two_bot_migrations TO two_bot_migrator_ro;
         INSERT INTO public._sqlx_migrations (version, description, success) VALUES (481, 'fixture', true);
         INSERT INTO public._two_bot_migrations (version, description, success) VALUES (478, 'fixture', true);",
    )
    .execute(&mut conn)
    .await?;
    let (begin, query) = include_str!("../../../scripts/staging_recovery_inventory.sql")
        .split_once("\n\\gset\n")
        .ok_or("fixture inventory is missing the psql guard boundary")?;
    let query = query.replace(
        "-- @matrix",
        include_str!("../../../sql/database_role_matrix.sql"),
    );
    let mut reader = fx.ro_session().await?;
    sqlx::raw_sql(begin).execute(&mut reader).await?;
    sqlx::raw_sql(
        "CREATE INDEX live_sequence_watermarks ON public._sqlx_migrations (success);
         CREATE PROCEDURE public.event_store_check_opt_out() LANGUAGE plpgsql
         AS $$ BEGIN NULL; END; $$;",
    )
    .execute(&mut conn)
    .await?;
    let assert_absence = |report: &Value, expected_absence| {
        let missing = report["missing_expected"]
            .as_array()
            .expect("missing objects");
        let absent = report["absent_expected"]
            .as_array()
            .expect("absent objects");
        for name in [
            "public.live_sequence_watermarks",
            "public.event_store_check_opt_out()",
        ] {
            let name = Value::from(name);
            assert!(missing.contains(&name), "{name} must be missing");
            assert_eq!(absent.contains(&name), expected_absence, "{name}");
        }
    };
    let report = recovery_inventory(&mut reader, &query).await?;
    assert_absence(&report, true);
    assert_eq!(report["cutover_ledger"][0]["version"], 481);

    sqlx::raw_sql(begin).execute(&mut reader).await?;
    assert_absence(&recovery_inventory(&mut reader, &query).await?, false);

    sqlx::raw_sql(
        "DROP INDEX public.live_sequence_watermarks;
         DROP PROCEDURE public.event_store_check_opt_out();
         INSERT INTO public._sqlx_migrations (version, description, success) VALUES (482, 'fixture', false);",
    )
    .execute(&mut conn)
    .await?;
    sqlx::raw_sql(begin).execute(&mut reader).await?;
    let report = recovery_inventory(&mut reader, &query).await?;
    assert_absence(&report, true);
    assert_eq!(report["cutover_ledger"][1]["version"], 482);
    assert_eq!(report["cutover_ledger"][1]["success"], false);

    reader.close().await?;
    conn.close().await?;
    fx.finish().await
}

#[tokio::test]
async fn real_sqlx_runner_cases() -> TestResult {
    let fx = Fixture::new().await?;
    let migrator = fx.url("agent_test", &fx.database);
    let member = fx.url(&fx.mlogin, &fx.database);
    let ro = fx.url(&fx.rologin, &fx.database);
    let both = fx.url(&fx.bothlogin, &fx.database);
    let (host, db) = (fx.host.clone(), fx.database.clone());
    let total = two_bot_cutover::staging_migrate::MIGRATOR.iter().count() as u64;

    let mut c = fx.scratch().await?;
    let superuser: bool = sqlx::query_scalar("SELECT rolsuper FROM pg_roles WHERE rolname = $1")
        .bind(&fx.mlogin)
        .fetch_one(&mut c)
        .await?;
    assert!(!superuser, "member login must not be a superuser");
    let is_member: bool =
        sqlx::query_scalar("SELECT pg_has_role($1, 'two_bot_migrator', 'MEMBER')")
            .bind(&fx.mlogin)
            .fetch_one(&mut c)
            .await?;
    assert!(is_member, "member login must hold the migrator group");

    let (code, _, err) = fx
        .run(
            "--apply",
            None,
            &host,
            &db,
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    let (code, _, _) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            &host,
            "two_bot_staging_other",
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2);
    let (code, _, _) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            "other-host",
            &db,
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2);
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            "ep-prod-fixture.us-east-2.aws.neon.tech",
            &db,
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            "ep-test-pooler.us-east-2.aws.neon.tech",
            &db,
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    let (code, _, _) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            "",
            &db,
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2);
    let (code, _, _) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            &host,
            "",
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2);
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            &host,
            &db,
            RunExpect::default(),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("expected_pending"));
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(migrator.clone()),
            &host,
            &db,
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("plan_manifest_sha256"));
    let outsider = fx.url(&fx.outsider, &fx.database);
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(outsider),
            &host,
            &db,
            RunExpect::pending(Some(""), Some("")),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    for (label, url, login) in [
        ("both groups", both.clone(), fx.bothlogin.clone()),
        ("superuser", migrator.clone(), "agent_test".to_owned()),
    ] {
        let (code, out, err) = fx
            .run(
                "--plan",
                Some(url.clone()),
                &host,
                &db,
                RunExpect::default(),
            )
            .await;
        assert_eq!(code, 2, "{label}: {err}");
        assert!(err.contains("two_bot_migrator group"), "{label}: {err}");
        assert!(err.contains("two_bot_migrator_ro"), "{label}: {err}");
        assert!(
            !err.contains(&url),
            "{label}: refusal must not echo the URL"
        );
        assert!(
            !err.contains(&format!("{login}@")),
            "{label}: refusal must not echo the login"
        );
        assert!(out.is_empty(), "{label}: refusal must not emit a manifest");
    }
    let ledger: bool =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut c)
            .await?;
    assert!(!ledger, "refusals must not create the ledger");

    seed_staging_state(&fx).await?;
    let (rows, max, failed): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), coalesce(max(version), 0), \
         count(*) FILTER (WHERE NOT success) FROM public._sqlx_migrations",
    )
    .fetch_one(&mut c)
    .await?;
    assert_eq!((rows, max, failed), (29, 390, 0));
    let owner: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(relowner)::text FROM pg_class \
         WHERE oid = to_regclass('public._sqlx_migrations')",
    )
    .fetch_one(&mut c)
    .await?;
    assert_eq!(owner, "two_bot_migrator");

    sqlx::query("GRANT SELECT ON public._sqlx_migrations TO two_bot_migrator_ro")
        .execute(&mut c)
        .await?;

    let mut ro_conn = fx.ro_session().await?;
    let readable: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut ro_conn)
        .await?;
    assert_eq!(readable, 29, "RO group must read the ledger");
    for denied in [
        "CREATE TABLE public.ro_probe (id int)",
        "ALTER TABLE public._sqlx_migrations ADD COLUMN ro_probe int",
        "DROP TABLE public._sqlx_migrations",
        "DELETE FROM public._sqlx_migrations",
        "INSERT INTO public._sqlx_migrations \
         (version, description, success, checksum, execution_time) \
         VALUES (999999, 'ro probe', true, '\\x00', 0)",
    ] {
        assert!(
            sqlx::query(denied).execute(&mut ro_conn).await.is_err(),
            "RO role must be refused: {denied}"
        );
    }
    ro_conn.close().await?;
    let ledger: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(ledger, 29, "RO probes must not change the ledger");

    let (code, out, err) = fx
        .run_with_stray(
            "--plan",
            None,
            Some(migrator.clone()),
            &host,
            &db,
            RunExpect::default(),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("TWO_BOT_STAGING_PLAN_DATABASE_URL"), "{err}");
    assert!(out.is_empty(), "refusal must not emit a manifest");
    let (code, _, err) = fx
        .run(
            "--plan",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::default(),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("SET ROLE two_bot_migrator_ro"), "{err}");
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(ro.clone()),
            &host,
            &db,
            RunExpect::bound(
                Some(""),
                Some(""),
                (
                    &"a".repeat(64),
                    &"a".repeat(64),
                    "424240",
                    "producing-plan/staging-migrate-manifest.json",
                ),
            ),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("SET ROLE two_bot_migrator"), "{err}");
    let ledger: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(
        ledger, 29,
        "cross-credential refusals must not change the ledger"
    );

    let (code, out, err) = fx
        .run("--plan", Some(ro.clone()), &host, &db, RunExpect::default())
        .await;
    assert_eq!(code, 0, "{err}");
    let m = manifest(&out);
    assert_eq!(m["role"], "two_bot_migrator_ro");
    assert!(m["role_verified_connections"].as_u64().unwrap() >= 1);
    assert_eq!(m["applied_count"], 0);
    let plan_hash = m["plan_manifest_sha256"]
        .as_str()
        .expect("plan hash")
        .to_owned();
    assert_eq!(
        plan_hash.len(),
        64,
        "plan hash must be a SHA-256 hex digest"
    );
    let store_hash = m["store_plan_manifest_sha256"]
        .as_str()
        .expect("store plan hash")
        .to_owned();
    assert_eq!(
        store_hash.len(),
        64,
        "store plan hash must be a SHA-256 hex digest"
    );
    assert_ne!(store_hash, plan_hash, "each chain binds its own hash");
    assert_eq!(m["applied_store_count"], 0);
    assert_eq!(
        m["ledger_store_before"], m["ledger_store_after"],
        "plan must not change the store ledger"
    );
    assert!(
        m["ledger_store_before"].as_array().unwrap().is_empty(),
        "fixture never applied the store chain"
    );
    let plan_artifact = snapshot_plan_manifest(&out);
    let seed_set: HashSet<i64> = SEED_VERSIONS.into_iter().collect();
    let expected: Vec<i64> = two_bot_cutover::staging_migrate::MIGRATOR
        .iter()
        .filter(|mm| !seed_set.contains(&mm.version))
        .map(|mm| mm.version)
        .collect();
    assert_eq!(pending_list(&m["pending_before"]), expected);
    assert_eq!(m["ledger_before"].as_array().unwrap().len(), 29);
    let audit = &m["audit"];
    assert!(
        audit["error"].is_null(),
        "readout failed: {}",
        audit["error"]
    );
    assert!(audit["ledger_owner"].as_str().is_some());
    assert_eq!(audit["ledger_counts"]["successful_rows"], 29);
    assert_eq!(audit["ledger_counts"]["failed_rows"], 0);
    let entries = audit["memberships"].as_array().unwrap();
    assert_eq!(entries.len(), 4);
    let entry = |login: &str| entries.iter().find(|e| e["login"] == login).unwrap();
    let plan_entry = entry("two_bot_migrator_ro_plan");
    assert!(plan_entry["exists"].as_bool().unwrap());
    let plan_groups = plan_entry["member_of"].as_array().unwrap();
    assert!(plan_groups.iter().any(|m| m == "two_bot_migrator_ro"));
    assert!(plan_entry["member_of_ro"].as_bool().unwrap());
    assert!(!plan_entry["member_of_migrator"].as_bool().unwrap());
    let apply_entry = entry("two_bot_migrator_apply");
    assert!(apply_entry["exists"].as_bool().unwrap());
    assert!(apply_entry["member_of"].as_array().unwrap().is_empty());
    assert!(!apply_entry["member_of_ro"].as_bool().unwrap());
    assert!(!apply_entry["member_of_migrator"].as_bool().unwrap());
    assert!(entry("two_bot_migrator")["exists"].as_bool().unwrap());
    assert!(entry("two_bot_migrator_ro")["exists"].as_bool().unwrap());
    assert!(audit["verify_findings"].is_array());
    assert_eq!(audit["matrix_sha256"].as_str().map(str::len), Some(64));
    assert_eq!(audit["verify_sha256"].as_str().map(str::len), Some(64));
    let usage = &audit["connection_usage"];
    let used = usage["used"].as_i64().expect("connection used");
    let max = usage["max_connections"].as_i64().expect("max connections");
    let reserved = usage["reserved_connections"]
        .as_i64()
        .expect("reserved connections");
    let effective = usage["effective_max_connections"]
        .as_i64()
        .expect("effective ceiling");
    assert!(used >= 0, "connection usage must be present");
    assert!(max > 0, "max_connections must be positive");
    assert_eq!(
        effective,
        max - reserved,
        "login ceiling is max minus reserved"
    );
    let pct = usage["pct_full"].as_f64().expect("pct_full");
    let expected_pct = used as f64 / effective.max(1) as f64 * 100.0;
    assert!(
        (pct - expected_pct).abs() < 1e-9,
        "pct_full is against the login ceiling"
    );
    assert!(expected.contains(&201), "below-max gap must be pending");
    assert!(expected.contains(&410), "above-max version must be pending");
    let expected_csv = expected
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let store_expected = pending_list(&m["pending_store_before"]);
    assert!(
        !store_expected.is_empty(),
        "store chain must be pending on a fresh fixture"
    );
    let store_csv = store_expected
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let ledger: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(ledger, 29, "plan must not change the ledger");

    let (code, _, err) = fx
        .run(
            "--apply",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::pending(Some("201"), None),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    let ledger: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(ledger, 29, "plan-bound refusal must not change the ledger");

    let mut bad_hash = plan_hash.clone();
    bad_hash.replace_range(..2, if &plan_hash[..2] == "00" { "ff" } else { "00" });
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::bound(
                Some(&expected_csv),
                Some(&store_csv),
                (&bad_hash, &store_hash, "424242", &plan_artifact),
            ),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("plan_manifest_sha256"));
    let ledger: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(ledger, 29, "hash refusal must not change the ledger");

    let (code, _, err) = fx
        .run(
            "--apply",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::bound(
                Some(&expected_csv),
                Some(&store_csv),
                (
                    &plan_hash,
                    &store_hash,
                    "424242",
                    "/tmp/staging-migrate-db-no-such-manifest.json",
                ),
            ),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("plan_run_id"), "{err}");
    let ledger: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(ledger, 29, "provenance refusal must not change the ledger");

    let (code, out, err) = fx
        .run(
            "--apply",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::bound(
                Some(&expected_csv),
                Some(&store_csv),
                (&plan_hash, &store_hash, "424242", &plan_artifact),
            ),
        )
        .await;
    assert_eq!(code, 0, "{err}");
    let m = manifest(&out);
    assert_eq!(m["applied_count"], expected.len() as u64);
    assert_eq!(
        m["applied_store_count"],
        store_expected.len() as u64,
        "apply must run the store chain too"
    );
    assert_eq!(
        m["ledger_store_after"].as_array().unwrap().len(),
        store_expected.len()
    );
    assert_eq!(
        m["pending_store_before"],
        serde_json::json!(store_expected),
        "store pending must be the reviewed list"
    );
    assert_eq!(m["role"], "two_bot_migrator", "apply path is unchanged");
    assert_eq!(m["plan_provenance_verified"], true);
    assert!(m["audit"].is_null(), "apply emits no plan readout");
    assert!(m["role_verified_connections"].as_u64().unwrap() >= 1);
    assert_eq!(m["ledger_after"].as_array().unwrap().len() as u64, total);
    assert!(!out.contains("postgres://"), "manifest must not echo URLs");
    let (rows, failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE NOT success) \
         FROM public._sqlx_migrations",
    )
    .fetch_one(&mut c)
    .await?;
    assert_eq!((rows, failed), (total as i64, 0));
    for version in [201, 228, 312, 321, 352, 370, 410, 411] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM public._sqlx_migrations WHERE version = $1 AND success)",
        )
        .bind(version)
        .fetch_one(&mut c)
        .await?;
        assert!(present, "version {version} must be applied");
    }
    let owner: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(relowner)::text FROM pg_class \
         WHERE oid = to_regclass('public._sqlx_migrations')",
    )
    .fetch_one(&mut c)
    .await?;
    assert_eq!(owner, "two_bot_migrator");
    let (store_rows, store_failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE NOT success) \
         FROM public._two_bot_migrations",
    )
    .fetch_one(&mut c)
    .await?;
    assert_eq!(
        (store_rows, store_failed),
        (store_expected.len() as i64, 0),
        "store ledger must hold every store version"
    );
    let store_owner: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(relowner)::text FROM pg_class \
         WHERE oid = to_regclass('public._two_bot_migrations')",
    )
    .fetch_one(&mut c)
    .await?;
    assert_eq!(store_owner, "two_bot_migrator");
    sqlx::query("GRANT SELECT ON public._two_bot_migrations TO two_bot_migrator_ro")
        .execute(&mut c)
        .await?;
    let mut ro_conn = fx.ro_session().await?;
    let store_readable: i64 = sqlx::query_scalar("SELECT count(*) FROM public._two_bot_migrations")
        .fetch_one(&mut ro_conn)
        .await?;
    assert_eq!(
        store_readable,
        store_expected.len() as i64,
        "RO group must read the store ledger"
    );
    ro_conn.close().await?;
    let foreign: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind IN ('r','S') \
         AND pg_get_userbyid(c.relowner) <> 'two_bot_migrator'",
    )
    .fetch_one(&mut c)
    .await?;
    assert_eq!(foreign, 0, "every DDL connection ran as the migrator");

    let (code, _, _) = fx
        .run(
            "--apply",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::bound(
                Some(&expected_csv),
                Some(&store_csv),
                (&plan_hash, &store_hash, "424242", &plan_artifact),
            ),
        )
        .await;
    assert_eq!(code, 2);
    let (code, out, err) = fx
        .run("--plan", Some(ro.clone()), &host, &db, RunExpect::default())
        .await;
    assert_eq!(code, 0, "{err}");
    let empty_hash = manifest(&out)["plan_manifest_sha256"]
        .as_str()
        .expect("empty plan hash")
        .to_owned();
    let empty_store_hash = manifest(&out)["store_plan_manifest_sha256"]
        .as_str()
        .expect("empty store plan hash")
        .to_owned();
    assert!(
        manifest(&out)["pending_store_before"]
            .as_array()
            .unwrap()
            .is_empty(),
        "store chain must be fully applied"
    );
    let empty_artifact = snapshot_plan_manifest(&out);
    let (code, out, err) = fx
        .run(
            "--apply",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::bound(
                Some(""),
                Some(""),
                (&empty_hash, &empty_store_hash, "424243", &empty_artifact),
            ),
        )
        .await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(manifest(&out)["applied_count"], 0);
    assert_eq!(manifest(&out)["applied_store_count"], 0);

    sqlx::query("UPDATE public._sqlx_migrations SET checksum = decode(repeat('00', 48), 'hex') WHERE version = (SELECT min(version) FROM public._sqlx_migrations)")
        .execute(&mut c)
        .await?;
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(member.clone()),
            &host,
            &db,
            RunExpect::bound(
                Some(""),
                Some(""),
                (&empty_hash, &empty_store_hash, "424244", &empty_artifact),
            ),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("drift"));
    let (code, _, _) = fx
        .run("--plan", Some(ro.clone()), &host, &db, RunExpect::default())
        .await;
    assert_eq!(code, 2);
    sqlx::query("DELETE FROM public._sqlx_migrations WHERE version = (SELECT max(version) FROM public._sqlx_migrations)")
        .execute(&mut c)
        .await?;
    sqlx::query("UPDATE public._sqlx_migrations SET success = false WHERE version = (SELECT max(version) FROM public._sqlx_migrations)")
        .execute(&mut c)
        .await?;
    for m in two_bot_cutover::staging_migrate::MIGRATOR.iter() {
        sqlx::query("UPDATE public._sqlx_migrations SET checksum = $2 WHERE version = $1")
            .bind(m.version)
            .bind(m.checksum.as_ref())
            .execute(&mut c)
            .await?;
    }
    let (code, _, err) = fx
        .run(
            "--apply",
            Some(member),
            &host,
            &db,
            RunExpect::bound(
                Some(""),
                Some(""),
                (&empty_hash, &empty_store_hash, "424245", &empty_artifact),
            ),
        )
        .await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("incomplete"));

    c.close().await?;
    fx.finish().await?;
    applies_missing_0475_after_0481_and_reads_back_both_ledgers().await?;
    recovery_inventory_distinguishes_absent_and_wrong_kind_objects().await?;
    locked_release_pre_ledger_drift_refuses_before_ddl_and_grants().await?;
    release_schema_is_atomic_across_migrations_contract_and_grants().await
}

/// Marker the runner records when the ledger cannot be read after a run.
const LEDGER_UNKNOWN: &str = "unknown: ledger unreadable";

struct PostRunFault {
    code: i32,
    stdout: String,
    stderr: String,
    present: Vec<i64>,
    pending: Vec<i64>,
}

/// Real apply whose post-run ledger read is denied by a committed migration.
///
/// The first pending migration commits a grant change that revokes table-level
/// SELECT from the migrator, keeping only the columns SQLx itself reads. The
/// runner's read of `description` is then denied after the run. With
/// `fail_second`, the second pending migration fails on its ledger insert, so
/// the run fails while the read is still broken.
async fn apply_with_post_run_read_fault(
    revoke_read: bool,
    fail_second: bool,
) -> Result<PostRunFault, Box<dyn std::error::Error + Send + Sync>> {
    let fx = Fixture::new().await?;
    seed_staging_state(&fx).await?;
    let mut c = fx.scratch().await?;
    sqlx::query("GRANT SELECT ON public._sqlx_migrations TO two_bot_migrator_ro")
        .execute(&mut c)
        .await?;
    c.close().await?;
    let (host, db) = (fx.host.clone(), fx.database.clone());
    let member = fx.url(&fx.mlogin, &fx.database);
    let ro = fx.url(&fx.rologin, &fx.database);

    let (code, out, err) = fx
        .run("--plan", Some(ro), &host, &db, RunExpect::default())
        .await;
    assert_eq!(code, 0, "{err}");
    let plan = manifest(&out);
    let plan_hash = plan["plan_manifest_sha256"]
        .as_str()
        .expect("plan hash")
        .to_owned();
    let store_hash = plan["store_plan_manifest_sha256"]
        .as_str()
        .expect("store plan hash")
        .to_owned();
    let plan_artifact = snapshot_plan_manifest(&out);
    let pending = pending_list(&plan["pending_before"]);
    assert!(pending.len() >= 2, "need two pending migrations to fault");
    let expected_csv = pending
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let store_pending = pending_list(&plan["pending_store_before"]);
    assert!(
        !store_pending.is_empty(),
        "store chain must be pending on a fresh fixture"
    );
    let store_csv = store_pending
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");

    let revoke_at = revoke_read.then_some(pending[0]);
    let raise_at = fail_second.then_some(pending[1]);
    install_post_run_fault(&fx, revoke_at, raise_at).await?;

    let (code, stdout, stderr) = fx
        .run(
            "--apply",
            Some(member),
            &host,
            &db,
            RunExpect::bound(
                Some(&expected_csv),
                Some(&store_csv),
                (&plan_hash, &store_hash, "424242", &plan_artifact),
            ),
        )
        .await;
    let mut c = fx.scratch().await?;
    let present: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM public._sqlx_migrations WHERE success ORDER BY version",
    )
    .fetch_all(&mut c)
    .await?;
    c.close().await?;
    fx.finish().await?;
    Ok(PostRunFault {
        code,
        stdout,
        stderr,
        present,
        pending,
    })
}

async fn install_post_run_fault(
    fx: &Fixture,
    revoke_at: Option<i64>,
    raise_at: Option<i64>,
) -> TestResult {
    let mut body = String::new();
    if let Some(version) = revoke_at {
        body.push_str(&format!(
            "IF NEW.version = {version} THEN \
             REVOKE SELECT ON public._sqlx_migrations FROM two_bot_migrator; \
             GRANT SELECT (version, success, checksum) ON public._sqlx_migrations \
             TO two_bot_migrator; END IF;"
        ));
    }
    if let Some(version) = raise_at {
        body.push_str(&format!(
            "IF NEW.version = {version} THEN \
             RAISE EXCEPTION 'injected migration failure'; END IF;"
        ));
    }
    let mut c = fx.scratch().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION public.stg_fx_post_run_fault() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN {body} RETURN NEW; END $$"
    )))
    .execute(&mut c)
    .await?;
    sqlx::query(
        "CREATE TRIGGER stg_fx_post_run_fault BEFORE INSERT ON public._sqlx_migrations \
         FOR EACH ROW EXECUTE FUNCTION public.stg_fx_post_run_fault()",
    )
    .execute(&mut c)
    .await?;
    c.close().await?;
    Ok(())
}

/// Fault: the post-failure read is denied. The evidence must say unknown, never
/// an empty ledger, and the original migration error must still be returned.
#[tokio::test]
async fn post_failure_unreadable_ledger_is_unknown_not_empty() -> TestResult {
    let run = apply_with_post_run_read_fault(true, true).await?;
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(
        run.stderr.contains("migration execution failed"),
        "{}",
        run.stderr
    );
    let evidence = manifest(&run.stdout);
    assert_eq!(
        evidence["ledger_after_failure"], LEDGER_UNKNOWN,
        "{}",
        run.stdout
    );
    let error = evidence["error"].as_str().expect("original error");
    assert!(error.contains("injected migration failure"), "{error}");
    let mut expected = SEED_VERSIONS.to_vec();
    expected.push(run.pending[0]);
    expected.sort_unstable();
    assert_eq!(run.present, expected);
    Ok(())
}

/// Control: a readable ledger after a failed apply keeps the array output.
#[tokio::test]
async fn post_failure_readable_ledger_keeps_array_output() -> TestResult {
    let run = apply_with_post_run_read_fault(false, true).await?;
    assert_eq!(run.code, 1, "{}", run.stderr);
    let evidence = manifest(&run.stdout);
    let ledger = evidence["ledger_after_failure"]
        .as_array()
        .expect("readable ledger stays an array");
    assert_eq!(ledger.len(), SEED_VERSIONS.len() + 1);
    assert!(ledger.iter().any(|row| row["version"] == run.pending[0]));
    let error = evidence["error"].as_str().expect("original error");
    assert!(error.contains("injected migration failure"), "{error}");
    Ok(())
}

/// Fault after a successful apply: refuse as unreadable, not as an incomplete
/// ledger that reports an empty list.
#[tokio::test]
async fn post_apply_unreadable_ledger_is_unknown_not_empty() -> TestResult {
    let run = apply_with_post_run_read_fault(true, false).await?;
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(
        run.stderr.contains("ledger unreadable after apply"),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("ledger incomplete"), "{}", run.stderr);
    assert_eq!(manifest(&run.stdout)["ledger_after"], LEDGER_UNKNOWN);
    let total = two_bot_cutover::staging_migrate::MIGRATOR.iter().count();
    assert_eq!(run.present.len(), total, "every pending migration applied");
    Ok(())
}

/// Fault: the store chain fails after the cutover chain already committed.
/// A raising trigger on the empty store ledger fails the first store insert,
/// so the apply exits 1 with the store failure key plus the committed
/// cutover evidence. Removing the `with_cutover_evidence` wiring or renaming
/// the store key back fails this test.
#[tokio::test]
async fn store_failure_keeps_committed_cutover_evidence() -> TestResult {
    let fx = Fixture::new().await?;
    seed_staging_state(&fx).await?;
    {
        let options = PgConnectOptions::new_without_pgpass()
            .host(&fx.host)
            .port(5432)
            .username(&fx.mlogin)
            .password("")
            .database(&fx.database)
            .ssl_mode(PgSslMode::Disable);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .after_connect(|conn: &mut PgConnection, _meta| {
                Box::pin(async move {
                    conn.execute("SET ROLE two_bot_migrator").await?;
                    Ok::<_, sqlx::Error>(())
                })
            })
            .connect_with(options)
            .await?;
        let mut empty = Migrator::with_migrations(Vec::new());
        empty.dangerous_set_table_name(two_bot_store::TABLE_NAME);
        empty.run(&pool).await?;
        pool.close().await;
    }
    let mut c = fx.scratch().await?;
    sqlx::query(
        "CREATE FUNCTION public.stg_fx_store_fail() RETURNS trigger LANGUAGE plpgsql \
         AS $$ BEGIN RAISE EXCEPTION 'injected store migration failure'; END $$",
    )
    .execute(&mut c)
    .await?;
    sqlx::query(
        "CREATE TRIGGER stg_fx_store_fail BEFORE INSERT ON public._two_bot_migrations \
         FOR EACH ROW EXECUTE FUNCTION public.stg_fx_store_fail()",
    )
    .execute(&mut c)
    .await?;
    sqlx::query("GRANT SELECT ON public._sqlx_migrations TO two_bot_migrator_ro")
        .execute(&mut c)
        .await?;
    sqlx::query("GRANT SELECT ON public._two_bot_migrations TO two_bot_migrator_ro")
        .execute(&mut c)
        .await?;
    c.close().await?;
    let (host, db) = (fx.host.clone(), fx.database.clone());
    let member = fx.url(&fx.mlogin, &fx.database);
    let ro = fx.url(&fx.rologin, &fx.database);

    let (code, out, err) = fx
        .run("--plan", Some(ro), &host, &db, RunExpect::default())
        .await;
    assert_eq!(code, 0, "{err}");
    let plan = manifest(&out);
    let plan_hash = plan["plan_manifest_sha256"]
        .as_str()
        .expect("plan hash")
        .to_owned();
    let store_hash = plan["store_plan_manifest_sha256"]
        .as_str()
        .expect("store plan hash")
        .to_owned();
    let plan_artifact = snapshot_plan_manifest(&out);
    let pending = pending_list(&plan["pending_before"]);
    assert!(!pending.is_empty(), "cutover chain must be pending");
    let expected_csv = pending
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let store_pending = pending_list(&plan["pending_store_before"]);
    assert!(!store_pending.is_empty(), "store chain must be pending");
    let store_csv = store_pending
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");

    let (code, stdout, stderr) = fx
        .run(
            "--apply",
            Some(member),
            &host,
            &db,
            RunExpect::bound(
                Some(&expected_csv),
                Some(&store_csv),
                (&plan_hash, &store_hash, "424242", &plan_artifact),
            ),
        )
        .await;
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("migration execution failed"), "{stderr}");
    let evidence = manifest(&stdout);
    assert!(
        evidence["ledger_store_after_failure"].is_array(),
        "store failure key must be an array: {stdout}"
    );
    assert!(
        evidence.get("store_ledger_after_failure").is_none(),
        "old store key must be gone: {stdout}"
    );
    let error = evidence["error"].as_str().expect("original error");
    assert!(
        error.contains("injected store migration failure"),
        "{error}"
    );
    let ledger_after = evidence["ledger_after"].as_array().expect("cutover ledger");
    assert_eq!(
        ledger_after.len(),
        SEED_VERSIONS.len() + pending.len(),
        "ledger_after must hold the committed cutover rows: {stdout}"
    );
    assert!(
        ledger_after.iter().any(|row| row["version"] == pending[0]),
        "newly applied cutover version missing: {stdout}"
    );
    assert_eq!(
        evidence["applied_count"].as_u64().unwrap(),
        pending.len() as u64,
        "applied_count must equal the cutover count: {stdout}"
    );
    let mut c = fx.scratch().await?;
    let total = two_bot_cutover::staging_migrate::MIGRATOR.iter().count() as i64;
    let cutover_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM public._sqlx_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(cutover_rows, total, "cutover must have committed");
    let store_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM public._two_bot_migrations")
        .fetch_one(&mut c)
        .await?;
    assert_eq!(store_rows, 0, "failed store insert must leave no row");
    c.close().await?;
    fx.finish().await?;
    Ok(())
}

/// The connection count must be visible to the unprivileged plan login:
/// `backend_type` is NULL for other roles' sessions without
/// `pg_read_all_stats`, so a filtered `pg_stat_activity` count sees only the
/// reader's own session. Open sessions as another role and read through the
/// plan-style RO login; the count must include them.
#[tokio::test]
async fn connection_count_sees_other_roles_from_plan_login() -> TestResult {
    use two_bot_cutover::staging_migrate::CONNECTION_COUNT_SQL;

    let fx = Fixture::new().await?;
    let result = async {
        let outsider_options = PgConnectOptions::new_without_pgpass()
            .host(&fx.host)
            .port(5432)
            .username(&fx.outsider)
            .password("")
            .database(&fx.database)
            .ssl_mode(PgSslMode::Disable);
        let mut others = Vec::new();
        for _ in 0..3 {
            others.push(PgConnection::connect_with(&outsider_options).await?);
        }
        let mut reader = fx.ro_session().await?;
        let used: i64 = sqlx::query_scalar(CONNECTION_COUNT_SQL)
            .fetch_one(&mut reader)
            .await?;
        assert!(
            used >= 3,
            "plan login must see the 3 other-role sessions, counted {used}"
        );
        for conn in others {
            conn.close().await?;
        }
        reader.close().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    fx.finish().await?;
    result
}

/// One retention run completes 25 requests and logs zero deferrals while 35
/// stay pending. The deletion status must show those 35 with their original
/// age, must never turn missing access or evidence into zero, and must never
/// name a member or server.
#[tokio::test]
async fn deletion_status_reports_the_queues_a_truncated_run_hides() -> TestResult {
    use two_bot_cutover::retention::{run_retention, RetentionMode};

    let fx = Fixture::new().await?;
    let result = async {
        let pool = fx.migrator_pool().await?;
        Migrator::with_migrations(two_bot_cutover::staging_migrate::MIGRATOR.iter().cloned().collect())
            .run(&pool)
            .await?;
        pool.close().await;
        let mut admin = fx.scratch().await?;
        let status = |user: &str| {
            let url = fx.url(user, &fx.database);
            let fx = &fx;
            async move {
                let (code, out, err) = fx
                    .run("--deletion-status", Some(url), &fx.host, &fx.database, RunExpect::default())
                    .await;
                let seen = format!("{out}{err}");
                assert!(!seen.contains("77700") && !seen.contains("pending-"), "{seen}");
                (code, out, err)
            }
        };
        let choices = |out: &str| manifest(out)["level_role_choices"].clone();

        sqlx::raw_sql(
            "INSERT INTO retention_deletion_requests (request_id, guild_id, user_id, requested_at)
             SELECT 'pending-' || lpad(i::text, 3, '0'), '777001', (7770000 + i)::text,
                    clock_timestamp() - make_interval(hours => 10 + i)
             FROM generate_series(1, 60) i;
             INSERT INTO retention_deletion_requests
                 (request_id, guild_id, user_id, requested_at, status, completed_at, receipt_id)
             VALUES ('pending-done', '777001', '7770099', now() - interval '99 hours', 'completed', now(), 'r');",
        )
        .execute(&mut admin)
        .await?;

        // No grant on the queues: a failure, not zero.
        let (code, out, err) = status(&fx.rologin).await;
        assert_eq!((code, out.trim()), (1, "null"), "{err}");
        assert!(err.contains("[cause=42501]"), "{err}");

        admin
            .execute("GRANT SELECT ON ALL TABLES IN SCHEMA public TO two_bot_migrator_ro")
            .await?;
        let workers = PgPoolOptions::new()
            .connect_with(admin_options(&fx.host, &fx.database))
            .await?;
        let run = run_retention(&workers, RetentionMode::Execute).await.expect("retention run");
        workers.close().await;
        assert_eq!(
            (run.deletions_completed, run.deletions_deferred, run.pending_truncated),
            (25, 0, true)
        );
        sqlx::raw_sql(
            "INSERT INTO retention_guild_purge_queue VALUES
                 ('777001', clock_timestamp() - interval '299.5 minutes'), ('777002', DEFAULT)",
        )
        .execute(&mut admin)
        .await?;
        let (code, out, err) = status(&fx.rologin).await;
        assert_eq!(code, 0, "{err}");
        let report = manifest(&out);
        assert_eq!(report["member_deletions"]["pending"], 35);
        // The oldest request was made 70 hours ago; the age rounds up.
        assert_eq!(report["member_deletions"]["oldest_age_minutes"], 70 * 60 + 1);
        assert_eq!(report["guild_purges"], json!({"pending": 2, "oldest_age_minutes": 300}));
        assert_eq!(report["target"], "staging");
        assert_eq!(choices(&out), json!({"state": "pre_migration", "rows": null}));

        // A table without its migration record proves nothing about choices.
        admin
            .execute("CREATE TABLE member_level_role_choices (member_id TEXT PRIMARY KEY, opted_in BOOLEAN)")
            .await?;
        assert_eq!(status(&fx.rologin).await.0, 2);
        // A migrated table the reader cannot see still leaves the queues readable.
        admin
            .execute(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                 VALUES (99999, 'member level role choices', true, '\\x00', 0)",
            )
            .await?;
        let (_, out, _) = status(&fx.rologin).await;
        assert_eq!(choices(&out), json!({"state": "unavailable", "rows": null}));
        assert_eq!(manifest(&out)["member_deletions"]["pending"], 35);
        admin
            .execute("GRANT SELECT ON member_level_role_choices TO two_bot_migrator_ro")
            .await?;
        assert_eq!(
            choices(&status(&fx.rologin).await.1),
            json!({"state": "unknown", "rows": 0})
        );
        // A withdrawal is a choice too. Erasing it must not read as "nobody chose".
        admin
            .execute("INSERT INTO member_level_role_choices VALUES ('7770001', false)")
            .await?;
        assert_eq!(
            choices(&status(&fx.rologin).await.1),
            json!({"state": "precludes_rollback", "rows": 1})
        );
        admin.execute("DELETE FROM member_level_role_choices").await?;
        assert_eq!(choices(&status(&fx.rologin).await.1)["state"], "unknown");

        // Only a login that cannot write may read.
        for login in [&fx.outsider, &fx.bothlogin] {
            assert_eq!(status(login).await.0, 2);
        }
        admin
            .execute(sqlx::AssertSqlSafe(format!(
                "GRANT DELETE ON retention_guild_purge_queue TO {}",
                fx.rologin
            )))
            .await?;
        let (code, _, err) = status(&fx.rologin).await;
        assert_eq!(code, 2);
        assert!(err.contains("can write"), "{err}");
        admin.close().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    fx.finish().await?;
    result
}

/// The first `community_facts` expiry deletes for good, so this count must follow
/// each class's own limit, name nobody, and never read a failure as zero.
#[tokio::test]
async fn community_facts_census_counts_what_the_first_expiry_deletes() -> TestResult {
    use two_bot_cutover::{
        retention::{run_retention_with_cutover, RetentionMode, V12Cutover},
        staging_migrate::{community_facts_census, RunError, Target},
    };

    const FACTS: &str = "
        INSERT INTO community_facts (guild_id, event_type, source_event_id, actor_id, occurred_at,
            source, classifier_version, classification, matched_rule, idempotency_key)
        SELECT '777001', event_type, 'pending-' || n, '7770001', CASE WHEN at IS NULL THEN 'pending-date'
            ELSE to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') END,
            'fixture', 'v1', 'eligible_human', 'fixture', 'pending-' || n
        FROM (SELECT row_number() OVER () AS n, event_type, at FROM (VALUES ";
    const V12: &str = "timestamptz '2026-12-02T10:21:42Z'";
    let ago =
        |age: &str| format!("(now() AT TIME ZONE 'UTC' - interval '{age}') AT TIME ZONE 'UTC'");
    let seed = |rows: Vec<(&str, String)>| {
        let rows: Vec<_> = rows
            .iter()
            .map(|(class, at)| format!("('{class}', {at})"))
            .collect();
        sqlx::AssertSqlSafe(format!(
            "DELETE FROM community_facts; {FACTS}{}) v(event_type, at)) facts",
            rows.join(", ")
        ))
    };
    let counts = |total: u64, eligible: u64, unreadable: u64| json!({"total": total, "eligible": eligible, "unreadable": unreadable});

    let fx = Fixture::new().await?;
    let result = async {
        let pool = fx.migrator_pool().await?;
        Migrator::with_migrations(two_bot_cutover::staging_migrate::MIGRATOR.iter().cloned().collect())
            .run(&pool)
            .await?;
        pool.close().await;
        let mut admin = fx.scratch().await?;
        let census = |user: &str| {
            let url = fx.url(user, &fx.database);
            let fx = &fx;
            async move {
                let (code, out, err) = fx
                    .run("--community-facts", Some(url), &fx.host, &fx.database, RunExpect::default())
                    .await;
                let seen = format!("{out}{err}");
                assert!(!seen.contains("77700") && !seen.contains("pending-"), "{seen}");
                (code, out, err)
            }
        };

        // Staging has no v12 date: 30 days for raw events, 90 for check-ins.
        sqlx::raw_sql(seed(vec![
            ("member_joined", ago("31 days")),
            ("member_joined", ago("29 days")),
            ("member_joined", "NULL".to_owned()),
            ("event_attended", ago("91 days")),
            ("event_attended", ago("89 days")),
        ]))
        .execute(&mut admin)
        .await?;
        let (code, out, err) = census(&fx.rologin).await;
        assert_eq!((code, out.trim()), (1, "null"), "{err}");
        assert!(err.contains("[cause=42501]"), "{err}");
        admin
            .execute("GRANT SELECT ON ALL TABLES IN SCHEMA public TO two_bot_migrator_ro")
            .await?;
        let (code, out, err) = census(&fx.rologin).await;
        assert_eq!(code, 0, "{err}");
        let report = manifest(&out);
        assert_eq!((&report["target"], &report["v12_effective_at"]), (&json!("staging"), &Value::Null));
        assert_eq!(report["provisional"], json!(["event_attended"]));
        assert_eq!(report["classes"], json!({
            "message_created": counts(0, 0, 0), "voice_session_started": counts(0, 0, 0),
            "voice_session_ended": counts(0, 0, 0), "rules_accepted": counts(0, 0, 0),
            "member_joined": counts(3, 1, 1), "event_attended": counts(2, 1, 0),
        }));

        // Production: rows from before v12 keep those limits, later ones get 13 and 25 months.
        sqlx::raw_sql(seed(vec![
            ("message_created", format!("LEAST({V12} - interval '1 second', {})", ago("31 days"))),
            ("message_created", ago("13 months 1 hour")),
            ("message_created", format!("GREATEST({V12}, {} + interval '1 hour')", ago("13 months"))),
            ("event_attended", format!("LEAST({V12} - interval '1 second', {})", ago("91 days"))),
            ("event_attended", ago("25 months 1 hour")),
            ("event_attended", format!("GREATEST({V12}, {} + interval '1 hour')", ago("25 months"))),
            ("event_attended", ago("89 days")),
        ]))
        .execute(&mut admin)
        .await?;
        let login = |user: &str| {
            PgPoolOptions::new().connect_with(
                admin_options(&fx.host, &fx.database).username(user).password(""),
            )
        };
        let reader = login(&fx.rologin).await?;
        let mut report = community_facts_census(&reader, Target::Production, SHA).await?;
        assert_eq!(report["v12_effective_at"], "2026-12-02T10:21:42Z");
        assert_eq!(report["classes"]["message_created"], counts(3, 2, 0));
        assert_eq!(report["classes"]["event_attended"], counts(4, 2, 0));
        // A real run with the same v12 date deletes the counted rows and no others.
        let v12 = V12Cutover::from_setting(report["v12_effective_at"].as_str());
        let writer = login("agent_test").await?;
        let sweep = run_retention_with_cutover(&writer, RetentionMode::Execute, v12, |_| HashSet::new())
            .await
            .map_err(|failure| format!("{failure:?}"))?;
        writer.close().await;
        assert_eq!((sweep.community_facts_expired, sweep.total_deleted()), (4, 4));
        let after = community_facts_census(&reader, Target::Production, SHA).await?;
        assert_eq!(after["classes"]["message_created"], counts(1, 0, 0));
        assert_eq!(after["classes"]["event_attended"], counts(2, 0, 0));
        // deletion-status.yml pads to 1024 bytes. A longer report would show in the public size.
        for class in report["classes"].as_object_mut().expect("classes").values_mut() {
            *class = counts(i64::MAX as u64, i64::MAX as u64, i64::MAX as u64);
        }
        assert!(report.to_string().len() <= 1024, "{report}");

        // A class it does not know is a refusal, not a silent omission.
        admin
            .execute("ALTER TABLE community_facts DROP CONSTRAINT community_facts_event_type_check;
                      UPDATE community_facts SET event_type = 'unlisted' WHERE event_type = 'message_created'")
            .await?;
        assert!(matches!(
            community_facts_census(&reader, Target::Production, SHA).await,
            Err(RunError::Refused(_))
        ));
        reader.close().await;

        // Only a login that cannot write may read.
        for login in [&fx.outsider, &fx.bothlogin] {
            assert_eq!(census(login).await.0, 2);
        }
        admin
            .execute(sqlx::AssertSqlSafe(format!("GRANT DELETE ON community_facts TO {}", fx.rologin)))
            .await?;
        let (code, _, err) = census(&fx.rologin).await;
        assert_eq!(code, 2);
        assert!(err.contains("can write"), "{err}");
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM community_facts").fetch_one(&mut admin).await?;
        assert_eq!(kept, 3);
        admin.close().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    fx.finish().await?;
    result
}

const BOT: &str = "800000000000000001";
const ACTIVE: u64 = 900_000_000_000_000_500;
const GONE: u64 = 900_000_000_000_000_007;
const UNKNOWN_GUILD: (u16, &str) = (404, r#"{"message":"Unknown Guild","code":10004}"#);

/// Discord's answers about the bot's servers: the paged list, and one direct
/// read per server. A server without an override is read as listed.
#[derive(Clone, Default)]
struct Discord {
    listed: Vec<u64>,
    direct: Vec<(u64, (u16, &'static str))>,
    list_fails: bool,
    list_repeats: bool,
    /// Every path asked for.
    asked: Arc<Mutex<Vec<String>>>,
    /// A server leaves once the list is answered (`true`), and is back when it
    /// is asked about itself (`false`).
    moves: Option<Arc<dyn Fn(bool) + Send + Sync>>,
}

impl Discord {
    fn answer(&self, path: &str) -> (u16, String) {
        let server = |id: &u64| json!({"id": id.to_string(), "name": "synthetic"});
        if path.ends_with("/users/@me") {
            return (200, json!({"id": BOT}).to_string());
        }
        if let Some((_, id)) = path.split_once("/guilds/") {
            let id: u64 = id.parse().expect("server id");
            if let Some(moves) = self.moves.as_ref().filter(|_| id == GONE) {
                moves(false);
            }
            if let Some((_, (status, body))) = self.direct.iter().find(|(server, _)| *server == id)
            {
                return (*status, (*body).to_owned());
            }
            return if self.listed.contains(&id) {
                (200, server(&id).to_string())
            } else {
                (UNKNOWN_GUILD.0, UNKNOWN_GUILD.1.to_owned())
            };
        }
        assert!(
            path.contains("/users/@me/guilds?limit=200&after="),
            "{path}"
        );
        if self.list_fails {
            return (503, "{}".to_owned());
        }
        let after: u64 = path
            .rsplit('=')
            .next()
            .and_then(|id| id.parse().ok())
            .expect("after");
        let mut listed = self.listed.clone();
        listed.sort_unstable();
        let page: Vec<Value> = listed
            .iter()
            .filter(|id| self.list_repeats || **id > after)
            .take(200)
            .map(server)
            .collect();
        if let Some(moves) = &self.moves {
            moves(true);
        }
        (200, json!(page).to_string())
    }

    /// The path of one GET, once its headers are complete. `None` when they never are
    /// within 8 KiB, or the client stops sending.
    fn path(stream: &mut std::net::TcpStream) -> Option<String> {
        use std::io::Read;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .ok()?;
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        while !request.windows(4).any(|end| end == b"\r\n\r\n") {
            let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
            request.extend_from_slice(&chunk[..read]);
            if request.len() > 8192 {
                return None;
            }
        }
        let request = String::from_utf8_lossy(&request).into_owned();
        let mut line = request.split(' ');
        assert_eq!(line.next(), Some("GET"), "the check only reads");
        line.next().map(str::to_owned)
    }

    /// Serve until the test process ends.
    fn serve(self) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let Some(path) = Self::path(&mut stream) else {
                    continue;
                };
                self.asked.lock().expect("asked").push(path.clone());
                let (status, body) = self.answer(&path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        base
    }
}

#[test]
fn the_discord_stand_in_waits_for_whole_headers() {
    use std::io::{Read, Write};
    let discord = Discord::default();
    let asked = Arc::clone(&discord.asked);
    let base = discord.serve();
    let send = |parts: &[&[u8]]| {
        let mut stream =
            std::net::TcpStream::connect(base.trim_start_matches("http://")).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        for part in parts {
            // The stand-in may hang up on a request that is too long.
            let _ = stream.write_all(part);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        answer
    };
    let whole = send(&[
        b"GET /api/v10/users/",
        b"@me HTTP/1.1\r\nhost: x\r",
        b"\n\r",
        b"\n",
    ]);
    assert!(whole.contains(BOT), "{whole}");
    let long = [b'a'; 9000];
    assert_eq!(
        send(&[
            b"GET /api/v10/users/@me HTTP/1.1\r\nx: ",
            &long,
            b"\r\n\r\n"
        ]),
        ""
    );
    assert_eq!(*asked.lock().expect("asked"), ["/api/v10/users/@me"]);
}

/// A removal while the bot was down leaves no log line and no queue row. The
/// check must still find the data, must never read doubt as `clear`, and must
/// never name a server, count one or date its removal.
// Not ignored, so CI runs it: it fails when a migration changes a table the check does not know.
#[tokio::test]
async fn absent_servers_are_found_without_a_log_or_queue_row() -> TestResult {
    use two_bot_cutover::retention::{
        cancel_guild_purge, handle_guild_delete, run_retention, RetentionMode,
    };

    let fx = Fixture::new().await?;
    let result = async {
        let pool = fx.migrator_pool().await?;
        Migrator::with_migrations(
            two_bot_cutover::staging_migrate::MIGRATOR
                .iter()
                .cloned()
                .collect(),
        )
        .run(&pool)
        .await?;
        two_bot_store::migrate(&pool).await?;
        pool.close().await;
        let admin = PgPoolOptions::new()
            .connect_with(admin_options(&fx.host, &fx.database))
            .await?;
        // A migration changed a table. Check that a purge still finds every server's
        // rows there, then apply these lines to src/absent_servers_layout.txt.
        let changes =
            two_bot_cutover::staging_migrate::layout_changes(&mut *admin.acquire().await?).await?;
        assert!(changes.is_empty(), "{}", changes.join("\n"));
        sqlx::raw_sql(
            "DO $$ BEGIN CREATE ROLE two_bot_runtime NOLOGIN;
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;
             GRANT USAGE ON SCHEMA public TO two_bot_runtime;
             GRANT SELECT, INSERT, DELETE ON retention_guild_purge_queue TO two_bot_runtime;
             GRANT SELECT ON ALL TABLES IN SCHEMA public TO two_bot_migrator_ro",
        )
        .execute(&admin)
        .await?;
        // The bot's send lane, through a login that can do nothing else.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "GRANT SELECT, INSERT, UPDATE ON discord_send_admission TO {}",
            fx.outsider
        )))
        .execute(&admin)
        .await?;
        let declared: Vec<String> = (1..=200).chain([GONE, ACTIVE]).map(|id: u64| id.to_string()).collect();
        let declared = declared.join(",");
        let run_with = |discord: Discord, application: &'static str, change: &[(&str, &str)]| {
            let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_staging-migrate"));
            command
                .args([
                    "--target",
                    "staging",
                    "--absent-servers",
                    "--source-sha",
                    SHA,
                ])
                .args([
                    "--staging-host",
                    &fx.host,
                    "--staging-database",
                    &fx.database,
                ])
                .args([
                    "--recovery-evidence-ref",
                    "fixture",
                    "--acl-plan-ref",
                    "fixture",
                ])
                .args(["--application-id", application])
                .env("TWO_DATABASE_TLS", "local-only")
                .env(
                    "TWO_BOT_STAGING_PLAN_DATABASE_URL",
                    fx.url(&fx.rologin, &fx.database),
                )
                .env("TWO_DATABASE_URL", fx.url(&fx.outsider, &fx.database))
                .env("STAGING_ABSENCE_SERVERS", &declared)
                .env("DISCORD_TOKEN", "synthetic-token")
                .env("DISCORD_API_BASE", discord.serve())
                .envs(change.iter().copied());
            async move {
                let out = command.output().await.expect("spawn staging-migrate");
                let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
                let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
                for private in ["9000000000", "synthetic"] {
                    assert!(
                        !format!("{stdout}{stderr}").contains(private),
                        "{stdout}{stderr}"
                    );
                }
                (out.status.code(), stdout, stderr)
            }
        };
        let run = |discord: Discord, application: &'static str| run_with(discord, application, &[]);
        let check = |discord: Discord| {
            let reading = run(discord, BOT);
            async move {
                let (code, stdout, stderr) = reading.await;
                assert_eq!(code, Some(0), "{stderr}");
                manifest(&stdout)
            }
        };
        // A read the check may not make gives no verdict at all.
        let refused = |discord: Discord, why: &'static str| {
            let reading = run(discord, BOT);
            async move {
                let (code, stdout, stderr) = reading.await;
                assert_eq!((code, stdout.trim()), (Some(1), "null"), "{stderr}");
                assert!(stderr.contains(why), "{stderr}");
            }
        };
        let grant = |sql: &'static str| sqlx::raw_sql(sql).execute(&admin);
        let verdict =
            |report: &Value| json!([report["state"], report["findings"], report["reasons"]]);
        let joined = Discord {
            listed: vec![ACTIVE],
            ..Discord::default()
        };
        let clear = json!(["clear", [], []]);
        let missed = json!(["open", ["absent_not_queued"], []]);
        let unverified = |reason: &str| json!(["unverified", [], [reason]]);
        let seed = |server: u64, at: &'static str| {
            sqlx::query(
                "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
                 VALUES ($1, '7', 1, 1, now() - $2::interval)",
            )
            .bind(server.to_string())
            .bind(at)
            .execute(&admin)
        };

        // The server the bot is in, listed on the second page, and an action that
        // belongs to no server.
        seed(ACTIVE, "1 hour").await?;
        grant(
            "INSERT INTO internal_idempotency
                 (caller_hash, key_hash, action, payload_hash, state)
             VALUES (repeat('a', 64), repeat('b', 64), 'settings.get', repeat('c', 64), 'in_flight')",
        )
        .await?;
        // Every request went through the lane, one at a time, and gave it back.
        let lane = || {
            sqlx::query_as::<_, (i64, bool)>(
                "SELECT generation, in_flight FROM discord_send_admission",
            )
            .fetch_all(&admin)
        };
        let asked = Arc::clone(&joined.asked);
        assert_eq!(verdict(&check(joined.clone()).await), clear);
        let requests = asked.lock().expect("asked").len() as i64;
        assert_eq!((requests, lane().await?), (3, vec![(3, false)]));

        // Without that lane, on that database and through that login alone, or
        // without the servers it may ask about, it asks nothing at all.
        asked.lock().expect("asked").clear();
        let other_database = fx.url(&fx.outsider, "agent_test");
        let (reader, migrator) = (
            fx.url(&fx.rologin, &fx.database),
            fx.url(&fx.mlogin, &fx.database),
        );
        for (change, why) in [
            (("TWO_DATABASE_URL", ""), "TWO_DATABASE_URL is required"),
            (
                ("TWO_DATABASE_URL", other_database.as_str()),
                "must name the database that is read",
            ),
            (("TWO_DATABASE_URL", reader.as_str()), "send lane only"),
            (("TWO_DATABASE_URL", migrator.as_str()), "send lane only"),
            (("STAGING_ABSENCE_SERVERS", ""), "STAGING_ABSENCE_SERVERS"),
            (("STAGING_ABSENCE_SERVERS", "1,every"), "STAGING_ABSENCE_SERVERS"),
        ] {
            let (code, stdout, stderr) = run_with(joined.clone(), BOT, &[change]).await;
            assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
            assert!(stderr.contains(why), "{stderr}");
        }
        for (grant_more, take_back) in [
            ("GRANT SELECT ON member_levels TO", "REVOKE SELECT ON member_levels FROM"),
            ("GRANT SELECT (member_id) ON member_levels TO", "REVOKE SELECT (member_id) ON member_levels FROM"),
            ("GRANT TRIGGER ON member_levels TO", "REVOKE TRIGGER ON member_levels FROM"),
            ("GRANT REFERENCES (member_id) ON member_levels TO", "REVOKE REFERENCES (member_id) ON member_levels FROM"),
            ("GRANT DELETE ON discord_send_admission TO", "REVOKE DELETE ON discord_send_admission FROM"),
            ("GRANT MAINTAIN ON discord_send_admission TO", "REVOKE MAINTAIN ON discord_send_admission FROM"),
            ("GRANT REFERENCES (token_key) ON discord_send_admission TO", "REVOKE REFERENCES (token_key) ON discord_send_admission FROM"),
            ("REVOKE UPDATE ON discord_send_admission FROM", "GRANT UPDATE ON discord_send_admission TO"),
        ] {
            let change = |sql: &str| sqlx::AssertSqlSafe(format!("{sql} {}", fx.outsider));
            sqlx::raw_sql(change(grant_more)).execute(&admin).await?;
            let (code, stdout, stderr) = run(joined.clone(), BOT).await;
            assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
            assert!(stderr.contains("send lane only"), "{stderr}");
            sqlx::raw_sql(change(take_back)).execute(&admin).await?;
        }
        assert!(asked.lock().expect("asked").is_empty());
        // Production is refused although everything else would let it be read.
        let production = tokio::process::Command::new(env!("CARGO_BIN_EXE_staging-migrate"))
            .args(["--target", "production", "--absent-servers", "--source-sha", SHA])
            .args(["--production-host", &fx.host, "--production-database", &fx.database])
            .args(["--recovery-evidence-ref", "fixture", "--acl-plan-ref", "fixture"])
            .args(["--application-id", BOT])
            .env("TWO_DATABASE_TLS", "local-only")
            .env("TWO_BOT_PRODUCTION_PLAN_DATABASE_URL", fx.url(&fx.rologin, &fx.database))
            .env("TWO_DATABASE_URL", fx.url(&fx.outsider, &fx.database))
            .env("STAGING_ABSENCE_SERVERS", &declared)
            .env("DISCORD_TOKEN", "synthetic-token")
            .env("DISCORD_API_BASE", joined.clone().serve())
            .output()
            .await?;
        let why = String::from_utf8_lossy(&production.stderr).into_owned();
        assert_eq!((production.status.code(), production.stdout.len()), (Some(2), 0), "{why}");
        assert!(why.contains("reads staging only"), "{why}");
        assert!(asked.lock().expect("asked").is_empty());
        // The bot holds the lane, or Discord told it to wait.
        for (hold, release) in [
            ("UPDATE discord_send_admission SET in_flight = true, in_flight_since_ms = extract(epoch FROM now()) * 1000",
             "UPDATE discord_send_admission SET in_flight = false"),
            ("UPDATE discord_send_admission SET hold_until_ms = extract(epoch FROM now()) * 1000 + 600000",
             "UPDATE discord_send_admission SET hold_until_ms = 0"),
        ] {
            grant(hold).await?;
            assert_eq!(
                verdict(&check(joined.clone()).await),
                unverified("membership_unavailable")
            );
            grant(release).await?;
        }
        assert!(asked.lock().expect("asked").is_empty());

        // An undeclared server ends the check before any server is asked about: the
        // bot is in it, or only the database knows it. The first one ends it before
        // the database is read.
        seed(GONE, "1 hour").await?;
        let active = ACTIVE.to_string();
        let gone = fx.url("nobody", &fx.database);
        for (listed, change) in [
            (vec![GONE, ACTIVE], vec![("STAGING_ABSENCE_SERVERS", active.as_str()), ("TWO_BOT_STAGING_PLAN_DATABASE_URL", gone.as_str())]),
            (vec![ACTIVE], vec![("STAGING_ABSENCE_SERVERS", active.as_str())]),
        ] {
            let discord = Discord { listed, ..Discord::default() };
            let asked = Arc::clone(&discord.asked);
            let (code, stdout, stderr) = run_with(discord, BOT, &change).await;
            assert_eq!((code, stdout.as_str()), (Some(3), ""), "{stderr}");
            assert!(asked.lock().expect("asked").iter().all(|path| !path.contains("/guilds/")));
        }
        grant("DELETE FROM member_levels WHERE guild_id = '900000000000000007'").await?;

        let many = Discord {
            listed: (1..=200).chain([ACTIVE]).collect(),
            ..Discord::default()
        };
        let report = check(many).await;
        assert_eq!(verdict(&report), clear);
        assert_eq!(report["kept_after_purge"], "none");
        assert_eq!(report["queue_access"]["runtime_group_now"], true);
        assert!(
            report["queue_access"]["migration_started_at"].is_string(),
            "{report}"
        );

        // A server it left unseen. The age of the rows never becomes a removal date.
        let mut ages = Vec::new();
        for age in ["1 hour", "900 days"] {
            seed(GONE, age).await?;
            let mut report = check(joined.clone()).await;
            assert_eq!(verdict(&report), missed);
            report["as_of"].take();
            ages.push(report);
            sqlx::query("DELETE FROM member_levels WHERE guild_id = $1")
                .bind(GONE.to_string())
                .execute(&admin)
                .await?;
        }
        assert_eq!(ages[0], ages[1]);
        seed(GONE, "1 hour").await?;
        let (_, queues, _) = fx
            .run(
                "--deletion-status",
                Some(fx.url(&fx.rologin, &fx.database)),
                &fx.host,
                &fx.database,
                RunExpect::default(),
            )
            .await;
        assert_eq!(manifest(&queues)["guild_purges"]["pending"], 0);

        // Doubt about membership is never an answer in either direction.
        for (reason, discord) in [
            (
                "membership_unavailable",
                Discord {
                    list_fails: true,
                    ..joined.clone()
                },
            ),
            (
                "partial_membership",
                Discord {
                    listed: (1..=200).collect(),
                    list_repeats: true,
                    ..joined.clone()
                },
            ),
            // An outage, a block page and a body without Discord's own code.
            (
                "membership_unavailable",
                Discord {
                    direct: vec![(GONE, (503, "{}"))],
                    ..joined.clone()
                },
            ),
            (
                "membership_unavailable",
                Discord {
                    direct: vec![(GONE, (403, "blocked"))],
                    ..joined.clone()
                },
            ),
            (
                "membership_unavailable",
                Discord {
                    direct: vec![(GONE, (404, r#"{"code":0}"#))],
                    ..joined.clone()
                },
            ),
            // A short list, and one that still shows a server the bot has left.
            (
                "membership_disagrees",
                Discord {
                    direct: vec![(GONE, (200, r#"{"id":"900000000000000007"}"#))],
                    ..joined.clone()
                },
            ),
            (
                "membership_disagrees",
                Discord {
                    listed: vec![GONE, ACTIVE],
                    direct: vec![(GONE, UNKNOWN_GUILD)],
                    ..joined.clone()
                },
            ),
        ] {
            assert_eq!(verdict(&check(discord).await), unverified(reason));
        }
        // Doubt about one server does not hide another.
        let outage = Discord {
            direct: vec![(ACTIVE, (503, "{}"))],
            ..joined.clone()
        };
        assert_eq!(
            verdict(&check(outage).await),
            json!(["open", ["absent_not_queued"], ["membership_unavailable"]])
        );
        assert_eq!(run(joined.clone(), "800000000000000002").await.0, Some(2));

        // A server that does not apply the read-only start gives no verdict.
        grant(
            "CREATE FUNCTION writable() RETURNS event_trigger LANGUAGE plpgsql AS $$
                 BEGIN PERFORM set_config('default_transaction_read_only', 'off', false); END $$;
             CREATE EVENT TRIGGER writable ON login EXECUTE FUNCTION writable()",
        )
        .await?;
        let (code, stdout, stderr) = run(joined.clone(), BOT).await;
        assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
        assert!(stderr.contains("read-only"), "{stderr}");
        grant("DROP EVENT TRIGGER writable; DROP FUNCTION writable()").await?;

        // Queued, then back while the row is still there, then back for good.
        handle_guild_delete(&admin, &GONE.to_string(), None).await?;
        assert_eq!(
            verdict(&check(joined.clone()).await),
            json!(["open", ["absent_queued"], []])
        );
        let rejoined = Discord {
            listed: vec![GONE, ACTIVE],
            ..Discord::default()
        };
        assert_eq!(
            verdict(&check(rejoined.clone()).await),
            json!(["open", ["member_queued"], []])
        );
        // It leaves after the list is read and is back before it is asked about. The
        // bot queued and cancelled its purge in between, so the reading that fell
        // there shows a purge that no longer waits.
        grant("DELETE FROM retention_guild_purge_queue").await?;
        let handle = tokio::runtime::Handle::current();
        let (queue, seen) = (admin.clone(), Arc::new(Mutex::new(Vec::new())));
        let moves = Arc::clone(&seen);
        let handled = Discord {
            moves: Some(Arc::new(move |left| {
                handle.block_on(async {
                    if left {
                        handle_guild_delete(&queue, &GONE.to_string(), None).await.expect("queue");
                    } else {
                        cancel_guild_purge(&queue, &GONE.to_string(), None).await.expect("cancel");
                    }
                });
                moves.lock().expect("moves").push(left);
            })),
            ..rejoined.clone()
        };
        assert_eq!(
            verdict(&check(handled).await),
            json!(["open", ["member_queued"], []])
        );
        // The bot was down for both, so nothing shows it. `clear` cannot rule it out.
        let moves = Arc::clone(&seen);
        let unseen = Discord {
            moves: Some(Arc::new(move |left| moves.lock().expect("moves").push(left))),
            ..rejoined.clone()
        };
        assert_eq!(verdict(&check(unseen).await), clear);
        assert_eq!(*seen.lock().expect("moves"), [true, false, true, false]);
        handle_guild_delete(&admin, &GONE.to_string(), None).await?;
        // An unreadable queue must not read as an empty one.
        grant("REVOKE SELECT ON retention_guild_purge_queue FROM two_bot_migrator_ro").await?;
        refused(rejoined.clone(), "[cause=42501]").await;
        refused(joined.clone(), "[cause=42501]").await;
        grant("GRANT SELECT ON retention_guild_purge_queue TO two_bot_migrator_ro").await?;
        assert_eq!(
            verdict(&check(rejoined.clone()).await),
            json!(["open", ["member_queued"], []])
        );
        // Nor may a source that is not the table a purge uses: discovery would
        // leave out its rows, or take them from another server's event.
        for (change, restore) in [
            (
                "ALTER TABLE retention_guild_purge_queue RENAME COLUMN guild_id TO prior",
                "ALTER TABLE retention_guild_purge_queue RENAME COLUMN prior TO guild_id",
            ),
            (
                "ALTER TABLE retention_guild_purge_queue RENAME COLUMN guild_id TO prior;
                 ALTER TABLE retention_guild_purge_queue ADD COLUMN guild_id TEXT",
                "ALTER TABLE retention_guild_purge_queue DROP COLUMN guild_id;
                 ALTER TABLE retention_guild_purge_queue RENAME COLUMN prior TO guild_id",
            ),
            // The same type and nullability, so only its place in the table tells.
            (
                "ALTER TABLE retention_guild_purge_queue RENAME COLUMN guild_id TO prior;
                 ALTER TABLE retention_guild_purge_queue
                     ADD COLUMN guild_id TEXT NOT NULL DEFAULT '900000000000000500'",
                "ALTER TABLE retention_guild_purge_queue DROP COLUMN guild_id;
                 ALTER TABLE retention_guild_purge_queue RENAME COLUMN prior TO guild_id",
            ),
            (
                "ALTER TABLE retention_guild_purge_queue RENAME TO prior;
                 CREATE TABLE retention_guild_purge_queue (LIKE prior INCLUDING ALL);
                 GRANT SELECT, INSERT, DELETE ON retention_guild_purge_queue TO two_bot_runtime;
                 GRANT SELECT ON retention_guild_purge_queue TO two_bot_migrator_ro",
                "DROP TABLE retention_guild_purge_queue;
                 ALTER TABLE prior RENAME TO retention_guild_purge_queue",
            ),
            // This key may be empty: some internal actions belong to no server.
            (
                "ALTER TABLE internal_idempotency RENAME COLUMN guild_id TO prior;
                 ALTER TABLE internal_idempotency ADD COLUMN guild_id TEXT",
                "ALTER TABLE internal_idempotency DROP COLUMN guild_id;
                 ALTER TABLE internal_idempotency RENAME COLUMN prior TO guild_id",
            ),
            (
                "ALTER TABLE internal_action_log RENAME COLUMN guild_id TO prior;
                 ALTER TABLE internal_action_log ADD COLUMN guild_id TEXT",
                "ALTER TABLE internal_action_log DROP COLUMN guild_id;
                 ALTER TABLE internal_action_log RENAME COLUMN prior TO guild_id",
            ),
            // Copied out and emptied, with the original key left in place.
            (
                "ALTER TABLE internal_idempotency ADD COLUMN saved TEXT;
                 UPDATE internal_idempotency SET saved = guild_id, guild_id = NULL",
                "UPDATE internal_idempotency SET guild_id = saved;
                 ALTER TABLE internal_idempotency DROP COLUMN saved",
            ),
            (
                "ALTER TABLE internal_action_log ADD COLUMN saved TEXT;
                 UPDATE internal_action_log SET saved = guild_id, guild_id = NULL",
                "UPDATE internal_action_log SET guild_id = saved;
                 ALTER TABLE internal_action_log DROP COLUMN saved",
            ),
            // Two expected columns of one type trade names.
            (
                "ALTER TABLE internal_idempotency RENAME COLUMN guild_id TO swap;
                 ALTER TABLE internal_idempotency RENAME COLUMN target_id TO guild_id;
                 ALTER TABLE internal_idempotency RENAME COLUMN swap TO target_id",
                "ALTER TABLE internal_idempotency RENAME COLUMN guild_id TO swap;
                 ALTER TABLE internal_idempotency RENAME COLUMN target_id TO guild_id;
                 ALTER TABLE internal_idempotency RENAME COLUMN swap TO target_id",
            ),
            // The real queue in another schema, or under another name, no longer an
            // exact copy.
            (
                "CREATE SCHEMA aside;
                 ALTER TABLE retention_guild_purge_queue SET SCHEMA aside;
                 CREATE TABLE retention_guild_purge_queue
                     (LIKE aside.retention_guild_purge_queue INCLUDING ALL);
                 ALTER TABLE aside.retention_guild_purge_queue ADD COLUMN extra INT;
                 GRANT SELECT, INSERT, DELETE ON retention_guild_purge_queue TO two_bot_runtime;
                 GRANT SELECT ON retention_guild_purge_queue TO two_bot_migrator_ro",
                "DROP TABLE retention_guild_purge_queue;
                 ALTER TABLE aside.retention_guild_purge_queue DROP COLUMN extra;
                 ALTER TABLE aside.retention_guild_purge_queue SET SCHEMA public;
                 DROP SCHEMA aside",
            ),
            (
                "ALTER TABLE retention_guild_purge_queue RENAME TO prior;
                 CREATE TABLE retention_guild_purge_queue (LIKE prior INCLUDING ALL);
                 ALTER TABLE prior ADD COLUMN extra INT;
                 GRANT SELECT, INSERT, DELETE ON retention_guild_purge_queue TO two_bot_runtime;
                 GRANT SELECT ON retention_guild_purge_queue TO two_bot_migrator_ro",
                "DROP TABLE retention_guild_purge_queue;
                 ALTER TABLE prior DROP COLUMN extra;
                 ALTER TABLE prior RENAME TO retention_guild_purge_queue",
            ),
            (
                "ALTER TABLE retention_guild_purge_queue RENAME TO prior;
                 CREATE VIEW retention_guild_purge_queue AS SELECT * FROM prior;
                 GRANT SELECT, INSERT, DELETE ON retention_guild_purge_queue TO two_bot_runtime;
                 GRANT SELECT ON retention_guild_purge_queue TO two_bot_migrator_ro",
                "DROP VIEW retention_guild_purge_queue;
                 ALTER TABLE prior RENAME TO retention_guild_purge_queue",
            ),
            (
                "ALTER TABLE member_levels RENAME TO prior;
                 CREATE VIEW member_levels AS SELECT * FROM prior;
                 GRANT SELECT ON member_levels TO two_bot_migrator_ro",
                "DROP VIEW member_levels; ALTER TABLE prior RENAME TO member_levels",
            ),
            // A copy nobody gave the login a grant on.
            (
                "CREATE TABLE copied AS TABLE member_levels",
                "DROP TABLE copied",
            ),
            (
                "ALTER TABLE scheduled_events RENAME COLUMN event_id TO prior",
                "ALTER TABLE scheduled_events RENAME COLUMN prior TO event_id",
            ),
            (
                "ALTER TABLE scheduled_events RENAME COLUMN event_id TO prior;
                 ALTER TABLE scheduled_events ADD COLUMN event_id TEXT NOT NULL DEFAULT 'x'",
                "ALTER TABLE scheduled_events DROP COLUMN event_id;
                 ALTER TABLE scheduled_events RENAME COLUMN prior TO event_id",
            ),
        ] {
            grant(change).await?;
            refused(rejoined.clone(), "database shape unsupported").await;
            grant(restore).await?;
        }
        assert_eq!(
            verdict(&check(rejoined.clone()).await),
            json!(["open", ["member_queued"], []])
        );
        cancel_guild_purge(&admin, &GONE.to_string(), None).await?;
        assert_eq!(verdict(&check(rejoined.clone()).await), clear);
        // Discord knows the server but cannot serve it: not proof the bot is in it.
        let unavailable = Discord {
            direct: vec![(
                ACTIVE,
                (200, r#"{"id":"900000000000000500","unavailable":true}"#),
            )],
            ..rejoined
        };
        assert_eq!(
            verdict(&check(unavailable).await),
            unverified("membership_unavailable")
        );

        // Reading one column of a table is enough to find its servers.
        grant(
            "REVOKE SELECT ON member_levels FROM two_bot_migrator_ro;
             GRANT SELECT (guild_id) ON member_levels TO two_bot_migrator_ro",
        )
        .await?;
        assert_eq!(verdict(&check(joined.clone()).await), missed);
        grant("GRANT SELECT ON member_levels TO two_bot_migrator_ro").await?;

        // A purge spares a released fence, also while it has other rows to delete.
        assert_eq!(check(joined.clone()).await["kept_after_purge"], "none");
        sqlx::query(
            "INSERT INTO moderation_idempotency
                 (guild_id, idempotency_key, action, request_hash, state, outcome, claimed_at)
             VALUES ($1, 'key', 'ban', 'hash', 'done', 'operator_released', now())",
        )
        .bind(GONE.to_string())
        .execute(&admin)
        .await?;
        assert_eq!(check(joined.clone()).await["kept_after_purge"], "present");
        grant("DELETE FROM moderation_idempotency").await?;

        // A real purge settles it, and what a purge leaves behind is still reported.
        sqlx::query("INSERT INTO guild_counters (guild_id) VALUES ($1)")
            .bind(GONE.to_string())
            .execute(&admin)
            .await?;
        handle_guild_delete(&admin, &GONE.to_string(), None).await?;
        run_retention(&admin, RetentionMode::Execute)
            .await
            .expect("retention run");
        let report = check(joined.clone()).await;
        assert_eq!(verdict(&report), clear);
        assert_eq!(report["kept_after_purge"], "present");

        // A table it cannot read may name an undeclared server, also one that no
        // purge touches. So no server is asked about.
        grant("REVOKE SELECT ON guild_counters FROM two_bot_migrator_ro").await?;
        asked.lock().expect("asked").clear();
        refused(joined.clone(), "[cause=42501]").await;
        assert!(asked.lock().expect("asked").iter().all(|path| !path.contains("/guilds/")));
        grant("GRANT SELECT ON guild_counters TO two_bot_migrator_ro").await?;

        // Queue access the bot lacks now, then a table the check cannot read.
        grant("REVOKE INSERT ON retention_guild_purge_queue FROM two_bot_runtime").await?;
        assert_eq!(
            verdict(&check(joined.clone()).await),
            unverified("queue_not_writable")
        );
        grant(
            "REVOKE SELECT ON member_levels FROM two_bot_migrator_ro;
             REVOKE SELECT (guild_id) ON member_levels FROM two_bot_migrator_ro",
        )
        .await?;
        refused(joined, "[cause=42501]").await;
        admin.close().await;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    fx.finish().await?;
    result
}
