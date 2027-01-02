//! Scheduled-message store integration tests (TOG-10081).
//!
//! Exercises `two-bot-core`'s `scheduled_store` and `two-bot-discord`'s `repost`
//! (sqlx) against `TWO_TEST_DATABASE_URL`: a pre-provisioned scratch database on agent-testdb
//! or the CI Postgres service container, never staging or production. Each
//! test owns a schema-only pool, so concurrent suites can reuse fixture ids.
//! Teardown is awaited before propagating scenario panics or query failures.
//!
//! Local runs without an explicit URL skip DB tests. CI requires the URL.
//! Once configured, all URL, connection, migration and cleanup errors fail
//! the suite — an unavailable database is never reported as a passing skip.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, QueryBuilder};

use two_bot_core::{
    begin_scheduled_delivery, claim_due, complete_run, delete_scheduled, format_iso_ms,
    get_scheduled, list_scheduled, put_scheduled, resolve_scheduled_id_store, ScheduledWrite,
};
use two_bot_discord::repost::{hold_scheduled, retry_scheduled, NotPosted};
use two_bot_discord::ActionExecutor;

/// A real proof for `claim_token`: the executor refuses this channel id before sending.
async fn refused_post(claim_token: &str) -> NotPosted {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let nowhere = Some("http://127.0.0.1:9".to_owned());
    let nonce = UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    ActionExecutor::with_proxy("fixture-token".to_owned(), nowhere)
        .unwrap()
        .post_sticky("not-a-channel", "text", nonce, claim_token)
        .await
        .unwrap_err()
        .not_posted
        .unwrap()
}

static SCHEMA_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TestDb {
    admin: PgPool,
    pool: PgPool,
    schema: String,
}

impl TestDb {
    async fn finish(self) {
        self.pool.close().await;
        QueryBuilder::<Postgres>::new("DROP SCHEMA ")
            .push(&self.schema)
            .push(" CASCADE")
            .build()
            .execute(&self.admin)
            .await
            .expect("scheduled test schema cleanup failed");
        let remains: bool = sqlx::query_scalar("SELECT to_regnamespace($1) IS NOT NULL")
            .bind(&self.schema)
            .fetch_one(&self.admin)
            .await
            .unwrap();
        assert!(!remains, "scheduled test schema survived teardown");
        self.admin.close().await;
    }
}

/// Fixed clock: 2026-01-01T00:00:00.000Z, so every timestamp is exact.
const T0: u64 = 1_767_225_600_000;
const NOW: u64 = T0 + 600_000;
const LEASE: u64 = NOW + 60_000;

fn validate_test_db_url(url: &str, ci: bool) -> Result<(), &'static str> {
    let options = two_bot_core::database_tls::connect_options(
        url,
        two_bot_core::database_tls::TlsPolicy::LocalOnly,
    )
    .map_err(|_| "invalid TWO_TEST_DATABASE_URL")?;
    let test_host = options.get_host() == "agent-testdb"
        || (ci && matches!(options.get_host(), "localhost" | "127.0.0.1"));
    if !test_host
        || options.get_username() != "agent_test"
        || !options
            .get_database()
            .is_some_and(|db| db.starts_with("two_bot_test_"))
    {
        return Err("refusing non-test database; use agent-testdb or the CI service container");
    }
    Ok(())
}

fn iso(ms: u64) -> String {
    format_iso_ms(ms)
}

fn write(guild: &str, id: &str, next_run_at: &str, interval: Option<i64>) -> ScheduledWrite {
    ScheduledWrite {
        id: id.to_owned(),
        guild_id: guild.to_owned(),
        channel_id: "chan9".to_owned(),
        body: "hello".to_owned(),
        next_run_at: next_run_at.to_owned(),
        interval_seconds: interval,
        enabled: true,
        created_by: "admin1".to_owned(),
        created_at: iso(T0),
        updated_by: "admin1".to_owned(),
        updated_at: iso(T0),
    }
}

async fn setup() -> Option<TestDb> {
    let ci = std::env::var("CI").is_ok_and(|value| value == "true");
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(std::env::VarError::NotPresent) if !ci => return None,
        Err(_) => panic!("TWO_TEST_DATABASE_URL must be configured for CI"),
    };
    validate_test_db_url(&url, ci).expect("unsafe or invalid test database configuration");
    let options = two_bot_core::database_tls::connect_options(
        &url,
        two_bot_core::database_tls::TlsPolicy::LocalOnly,
    )
    .unwrap();
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options.clone())
        .await
        .expect("test database connection failed");
    let schema = format!(
        "sched_test_{}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        SCHEMA_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    QueryBuilder::<Postgres>::new("CREATE SCHEMA ")
        .push(&schema)
        .build()
        .execute(&admin)
        .await
        .expect("test schema creation failed");
    let path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_lazy_with(options);
    Some(TestDb {
        admin,
        pool,
        schema,
    })
}

async fn migrate(pool: &PgPool) {
    for migration in [
        include_str!("../migrations/0140_scheduled_messages.sql"),
        include_str!("../migrations/0141_scheduled_messages_legacy_upgrade.sql"),
        include_str!("../migrations/0142_scheduled_delivery_uncertainty.sql"),
        include_str!("../migrations/0518_scheduled_slot.sql"),
        include_str!("../migrations/0150_sticky_messages.sql"),
    ] {
        sqlx::raw_sql(migration)
            .execute(pool)
            .await
            .expect("scheduled test migration failed");
    }
}

async fn with_db<F, Fut>(scenario: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(db) = setup().await else {
        eprintln!("SKIP scheduled store scenario: no test database configured");
        return;
    };
    let pool = db.pool.clone();
    let result = tokio::spawn(async move {
        migrate(&pool).await;
        scenario(pool).await;
    })
    .await;
    db.finish().await;
    if let Err(error) = result {
        std::panic::resume_unwind(error.into_panic());
    }
}

#[tokio::test]
async fn legacy_queue_upgrade_preserves_rows_and_decodes_store_shape() {
    with_db(|pool| async move {
        let pool = &pool;
        for has_claim_columns in [false, true] {
            let mut tx = pool.begin().await.unwrap();
            sqlx::raw_sql(
                "DROP TABLE scheduled_messages; DROP TABLE automation_audit_log;",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::raw_sql(include_str!("fixtures/scheduled_messages_legacy.sql"))
                .execute(&mut *tx)
                .await
                .unwrap();
            if has_claim_columns {
                sqlx::raw_sql(
                    "ALTER TABLE scheduled_messages ADD COLUMN claim_token TEXT, ADD COLUMN claimed_at TEXT;
                     UPDATE scheduled_messages SET claim_token = 'claim-before-upgrade',
                         claimed_at = '2026-01-01T00:00:00.000Z' WHERE id = 'legacy-hourly';",
                )
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            let before: Vec<(String,)> = sqlx::query_as(
                "SELECT (to_jsonb(s) - 'claim_token' - 'claimed_at' - 'occurrence_nonce' - 'delivery_uncertain')::TEXT
                 FROM scheduled_messages s ORDER BY id",
            )
            .fetch_all(&mut *tx)
            .await
            .unwrap();
            for _ in 0..2 {
                sqlx::raw_sql(include_str!("../migrations/0140_scheduled_messages.sql"))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::raw_sql(include_str!(
                    "../migrations/0141_scheduled_messages_legacy_upgrade.sql"
                ))
                .execute(&mut *tx)
                .await
                .unwrap();
                sqlx::raw_sql(include_str!(
                    "../migrations/0142_scheduled_delivery_uncertainty.sql"
                ))
                .execute(&mut *tx)
                .await
                .unwrap();
            }
            let after: Vec<(String,)> = sqlx::query_as(
                "SELECT (to_jsonb(s) - 'claim_token' - 'claimed_at' - 'occurrence_nonce' - 'delivery_uncertain')::TEXT
                 FROM scheduled_messages s ORDER BY id",
            )
            .fetch_all(&mut *tx)
            .await
            .unwrap();
            assert_eq!(before, after, "all legacy definition and run facts survive");
            let rows: Vec<two_bot_core::ScheduledMessageRow> =
                sqlx::query_as("SELECT * FROM scheduled_messages ORDER BY id")
                    .fetch_all(&mut *tx)
                    .await
                    .expect("legacy rows must decode into the sqlx store shape");
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].interval_seconds, Some(3600));
            assert_eq!(rows[1].interval_seconds, None);
            assert!(rows.iter().all(|row| row.occurrence_nonce.is_none()));
            assert_eq!(
                rows[0].claim_token.as_deref(),
                has_claim_columns.then_some("claim-before-upgrade")
            );
            assert_eq!(
                rows[0].claimed_at.as_deref(),
                has_claim_columns.then_some("2026-01-01T00:00:00.000Z")
            );
            assert_eq!(
                rows[0].delivery_uncertain, has_claim_columns,
                "a pre-upgrade claim backfills fenced"
            );
            assert!(
                !rows[1].delivery_uncertain,
                "an idle legacy row stays unfenced"
            );
            for invalid in [
                "UPDATE scheduled_messages SET interval_seconds = 59 WHERE id = 'legacy-hourly'",
                "UPDATE scheduled_messages SET interval_seconds = 31536001 WHERE id = 'legacy-hourly'",
                "UPDATE scheduled_messages SET body = '' WHERE id = 'legacy-hourly'",
            ] {
                sqlx::query("SAVEPOINT invalid_legacy_write")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                let error = sqlx::query(invalid)
                .execute(&mut *tx)
                .await
                .expect_err("legacy CHECK constraints must remain enforced");
                assert_eq!(
                    error.as_database_error().unwrap().code().as_deref(),
                    Some("23514")
                );
                sqlx::query("ROLLBACK TO SAVEPOINT invalid_legacy_write")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            tx.rollback().await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn put_get_list_round_trip_in_ticker_order() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-list";

        assert!(
            put_scheduled(pool, &write(guild, "late", &iso(T0 + 3_600_000), None))
                .await
                .unwrap()
        );
        assert!(put_scheduled(pool, &write(guild, "early", &iso(T0), None))
            .await
            .unwrap());

        let row = get_scheduled(pool, guild, "early").await.unwrap().unwrap();
        assert_eq!(row.body, "hello");
        assert_eq!(row.next_run_at, iso(T0));
        assert!(row.enabled);
        assert!(row.claim_token.is_none());

        let rows = list_scheduled(pool, guild).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "early");
        assert_eq!(rows[1].id, "late");

        assert_eq!(
            resolve_scheduled_id_store(pool, guild, "ear")
                .await
                .unwrap(),
            Some("early".to_owned())
        );
        assert_eq!(
            resolve_scheduled_id_store(pool, guild, "nope")
                .await
                .unwrap(),
            None
        );
        assert!(put_scheduled(pool, &write(guild, "early2", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            resolve_scheduled_id_store(pool, guild, "ear")
                .await
                .unwrap(),
            None,
            "ambiguous prefix refuses"
        );

        assert!(delete_scheduled(pool, guild, "early").await.unwrap());
        assert!(!delete_scheduled(pool, guild, "early").await.unwrap());
        assert!(get_scheduled(pool, guild, "early").await.unwrap().is_none());
    })
    .await;
}

#[tokio::test]
async fn prefixes_treat_like_metacharacters_literally() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-literal-prefix";
        assert!(put_scheduled(pool, &write(guild, "abc123", &iso(T0), None))
            .await
            .unwrap());
        for prefix in ["%", "_", "a_c", "a%", "abc\\", "ABC"] {
            assert_eq!(
                resolve_scheduled_id_store(pool, guild, prefix)
                    .await
                    .unwrap(),
                None
            );
        }

        let ids = ["abc123", "%literal", "_literal", "\\literal", "éclair"];
        for id in &ids[1..] {
            assert!(put_scheduled(pool, &write(guild, id, &iso(T0), None))
                .await
                .unwrap());
        }
        for prefix in ["%", "_", "\\", "é", "", "abc123"] {
            let expected = match two_bot_core::resolve_scheduled_id(ids.iter().copied(), prefix) {
                two_bot_core::IdResolution::Unique(id) => Some(id.to_owned()),
                _ => None,
            };
            assert_eq!(
                resolve_scheduled_id_store(pool, guild, prefix)
                    .await
                    .unwrap(),
                expected
            );
        }
        assert!(
            put_scheduled(pool, &write(guild, "%longer", &iso(T0), None))
                .await
                .unwrap()
        );
        assert_eq!(
            resolve_scheduled_id_store(pool, guild, "%").await.unwrap(),
            None
        );
    })
    .await;
}

#[tokio::test]
async fn two_due_messages_claim_independently_and_retry_keeps_nonce() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-two-due";
        for (id, body) in [("due-a", "first body"), ("due-b", "second body")] {
            let mut row = write(guild, id, &iso(T0), None);
            row.body = body.to_owned();
            assert!(put_scheduled(pool, &row).await.unwrap());
        }

        let now = iso(NOW);
        let lease = iso(LEASE);
        let (first, second) = tokio::join!(
            claim_due(pool, guild, &now, "claim-a", &lease, "nonce-a"),
            claim_due(pool, guild, &now, "claim-b", &lease, "nonce-b"),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_ne!(first[0].id, second[0].id);
        assert_eq!(first[0].channel_id, second[0].channel_id);
        assert_ne!(first[0].body, second[0].body);
        assert_eq!(first[0].occurrence_nonce.as_deref(), Some("nonce-a"));
        assert_eq!(second[0].occurrence_nonce.as_deref(), Some("nonce-b"));
        assert!(
            claim_due(pool, guild, &iso(NOW), "claim-c", &iso(LEASE), "nonce-c")
                .await
                .unwrap()
                .is_empty()
        );

        let restarted = claim_due(
            pool,
            guild,
            &iso(LEASE),
            "claim-restart",
            &iso(LEASE + 60_000),
            "nonce-new",
        )
        .await
        .unwrap();
        assert_eq!(restarted.len(), 1);
        let previous = [&first[0], &second[0]]
            .into_iter()
            .find(|row| row.id == restarted[0].id)
            .unwrap();
        assert_eq!(restarted[0].occurrence_nonce, previous.occurrence_nonce);
    })
    .await;
}

#[tokio::test]
async fn single_due_row_has_exactly_one_winner_under_contention() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-claim-race";

        assert!(
            claim_due(
                pool,
                "sched-claim-race-empty",
                &iso(NOW),
                "claim-empty",
                &iso(LEASE),
                "nonce-empty"
            )
            .await
            .unwrap()
            .is_empty(),
            "empty queue returns none"
        );

        assert!(put_scheduled(pool, &write(guild, "race", &iso(T0), None))
            .await
            .unwrap());
        assert!(
            put_scheduled(pool, &write(guild, "later", &iso(NOW + 3_600_000), None))
                .await
                .unwrap()
        );

        let now = iso(NOW);
        let lease = iso(LEASE);
        let (first, second) = tokio::join!(
            claim_due(pool, guild, &now, "claim-race-a", &lease, "nonce-race-a"),
            claim_due(pool, guild, &now, "claim-race-b", &lease, "nonce-race-b"),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(
            first.len() + second.len(),
            1,
            "single due row claimed exactly once under contention"
        );
        let winner = first.first().or(second.first()).unwrap();
        assert_eq!(winner.id, "race", "earliest-due row wins the race");
        assert_eq!(
            winner.next_run_at, lease,
            "claim parks the row at the lease"
        );
        let (token, nonce) = if first.len() == 1 {
            ("claim-race-a", "nonce-race-a")
        } else {
            ("claim-race-b", "nonce-race-b")
        };
        assert_eq!(winner.claim_token.as_deref(), Some(token));
        assert_eq!(winner.occurrence_nonce.as_deref(), Some(nonce));

        assert!(
            claim_due(
                pool,
                guild,
                &iso(NOW),
                "claim-race-c",
                &iso(LEASE),
                "nonce-race-c"
            )
            .await
            .unwrap()
            .is_empty(),
            "claimed row must not be re-claimed"
        );
        let later = get_scheduled(pool, guild, "later").await.unwrap().unwrap();
        assert!(later.claim_token.is_none(), "later-due row stays unclaimed");
    })
    .await;
}

#[tokio::test]
async fn claim_happens_once_then_one_shot_disables() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-claim-once";

        assert!(put_scheduled(pool, &write(guild, "once", &iso(T0), None))
            .await
            .unwrap());
        assert!(
            put_scheduled(pool, &write(guild, "future", &iso(NOW + 3_600_000), None))
                .await
                .unwrap()
        );

        let claimed = claim_due(pool, guild, &iso(NOW), "claim-1", &iso(LEASE), "nonce-1")
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, "once");
        assert_eq!(claimed[0].claim_token.as_deref(), Some("claim-1"));
        assert_eq!(claimed[0].occurrence_nonce.as_deref(), Some("nonce-1"));
        assert_eq!(claimed[0].next_run_at, iso(LEASE));

        let reclaimed = claim_due(pool, guild, &iso(NOW), "claim-2", &iso(LEASE), "nonce-2")
            .await
            .unwrap();
        assert!(reclaimed.is_empty(), "claimed row must not be re-claimed");

        let done = complete_run(pool, guild, "once", &iso(NOW), Some("msg-1"), "claim-1")
            .await
            .unwrap()
            .unwrap();
        assert!(!done.enabled);
        assert_eq!(done.last_run_at.as_deref(), Some(iso(NOW).as_str()));
        assert_eq!(done.last_message_id.as_deref(), Some("msg-1"));
        assert!(done.claim_token.is_none());

        let again = claim_due(
            pool,
            guild,
            &iso(NOW + 3_600_000),
            "claim-3",
            &iso(LEASE),
            "n",
        )
        .await
        .unwrap();
        assert!(again.iter().all(|r| r.id != "once"));
    })
    .await;
}

#[tokio::test]
async fn stale_completion_loses_and_recurring_advances() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-stale-recur";

        assert!(put_scheduled(pool, &write(guild, "edited", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            claim_due(
                pool,
                guild,
                &iso(NOW),
                "claim-old",
                &iso(LEASE),
                "nonce-old"
            )
            .await
            .unwrap()
            .len(),
            1
        );
        let mut replaced = write(guild, "edited", &iso(T0 + 5_000), None);
        replaced.created_by = "admin1".to_owned();
        replaced.created_at = iso(T0);
        assert!(put_scheduled(pool, &replaced).await.unwrap());
        assert!(
            complete_run(pool, guild, "edited", &iso(NOW), Some("msg-x"), "claim-old")
                .await
                .unwrap()
                .is_none(),
            "completion with a cleared claim must lose"
        );

        assert!(
            put_scheduled(pool, &write(guild, "hourly", &iso(T0), Some(3600)))
                .await
                .unwrap()
        );
        let claimed = claim_due(pool, guild, &iso(NOW), "claim-h", &iso(LEASE), "nonce-h")
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, "hourly");
        let done = complete_run(pool, guild, "hourly", &iso(NOW), Some("msg-h"), "claim-h")
            .await
            .unwrap()
            .unwrap();
        assert!(done.enabled, "recurring rows stay enabled");
        assert_eq!(
            done.next_run_at,
            iso(T0 + 3_600_000),
            "10 minutes late does not move the next hour"
        );
        assert!(done.claim_token.is_none());
        assert!(done.occurrence_nonce.is_none());
    })
    .await;
}

/// Claim and complete one occurrence at `now`; returns the new due time.
async fn run_at(pool: &PgPool, guild: &str, id: &str, now: u64) -> String {
    let claimed = claim_due(pool, guild, &iso(now), "run", &iso(now + 60_000), "n")
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1, "due at {}", iso(now));
    complete_run(pool, guild, id, &iso(now), Some("msg"), "run")
        .await
        .unwrap()
        .expect("the run is recorded")
        .next_run_at
}

/// #3543. Every way a run can be late: the poll, a refused send, a process that
/// died holding the claim, and an outage.
#[tokio::test]
async fn daily_post_keeps_its_time_of_day_however_late_it_runs() {
    const DAY: u64 = 86_400_000;
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-daily";
        assert!(
            put_scheduled(pool, &write(guild, "daily", &iso(T0), Some(86_400)))
                .await
                .unwrap()
        );
        for day in 0..3 {
            let next = run_at(pool, guild, "daily", T0 + day * DAY + 10_000).await;
            assert_eq!(next, iso(T0 + (day + 1) * DAY), "10 s late on day {day}");
        }

        let due = T0 + 3 * DAY;
        assert_eq!(claim_at(pool, guild, due).await, 1);
        let refused = refused_post("held").await;
        assert!(
            retry_scheduled(pool, guild, "daily", &iso(due + 30_000), refused)
                .await
                .unwrap()
        );
        assert_eq!(claim_at(pool, guild, due + 30_000).await, 1, "tried again");
        assert_eq!(claim_at(pool, guild, due + 60_000).await, 0, "leased");
        let next = run_at(pool, guild, "daily", due + 90_000).await;
        assert_eq!(next, iso(due + DAY), "a retry and a lost lease");

        let back = due + 4 * DAY - 120_000;
        let next = run_at(pool, guild, "daily", back).await;
        assert_eq!(
            next,
            iso(due + 5 * DAY),
            "back 2 minutes before a scheduled time: one post, not two"
        );
    })
    .await;
}

async fn claim_at(pool: &PgPool, guild: &str, now: u64) -> usize {
    claim_due(pool, guild, &iso(now), "held", &iso(now + 60_000), "n")
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn replacing_a_claimed_schedule_forgets_its_old_time() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-replace-slot";
        for due in [T0, T0 + 1_234_000] {
            assert!(
                put_scheduled(pool, &write(guild, "hourly", &iso(due), Some(3_600)))
                    .await
                    .unwrap()
            );
            assert_eq!(claim_at(pool, guild, due).await, 1);
        }
        let next = run_at(pool, guild, "hourly", T0 + 1_234_000 + 60_000).await;
        assert_eq!(next, iso(T0 + 1_234_000 + 3_600_000));
    })
    .await;
}

/// #3543. A release from before `slot_at` neither reads nor clears it, so a
/// rollback can leave the time of a definition that no longer exists.
#[tokio::test]
async fn slot_left_by_an_older_release_counts_only_for_its_own_definition() {
    async fn older_release_requeues(pool: &PgPool, guild: &str, next: u64, updated: u64) {
        let written = sqlx::query(
            "UPDATE scheduled_messages
                SET next_run_at = $2, updated_at = $3, claim_token = NULL, claimed_at = NULL,
                    occurrence_nonce = NULL, delivery_uncertain = FALSE
              WHERE guild_id = $1 AND slot_at IS NOT NULL",
        )
        .bind(guild)
        .bind(iso(next))
        .bind(iso(updated))
        .execute(pool)
        .await
        .unwrap();
        assert_eq!(written.rows_affected(), 1, "the slot is still there");
    }

    const HOUR: u64 = 3_600_000;
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-rollback-slot";
        assert!(
            put_scheduled(pool, &write(guild, "hourly", &iso(T0), Some(3_600)))
                .await
                .unwrap()
        );
        assert_eq!(claim_at(pool, guild, T0).await, 1, "left unfinished");
        let finished = T0 + 90_000;
        sqlx::query(
            "UPDATE scheduled_messages SET next_run_at = $2, last_run_at = $3,
                    claim_token = NULL, claimed_at = NULL, occurrence_nonce = NULL,
                    delivery_uncertain = FALSE WHERE guild_id = $1",
        )
        .bind(guild)
        .bind(iso(finished + HOUR))
        .bind(iso(finished))
        .execute(pool)
        .await
        .unwrap();
        let next = run_at(pool, guild, "hourly", finished + HOUR).await;
        assert_eq!(
            next,
            iso(T0 + 2 * HOUR),
            "same definition: its time returns"
        );

        let mut slot = T0 + 2 * HOUR;
        for updated in [T0, T0 - 1, T0 + 10 * HOUR] {
            assert_eq!(claim_at(pool, guild, slot).await, 1, "unfinished");
            let due = slot + 1_534_000;
            older_release_requeues(pool, guild, due, updated).await;
            assert_eq!(claim_at(pool, guild, due).await, 1, "lost again");
            let next = run_at(pool, guild, "hourly", due + 60_000).await;
            slot = due + HOUR;
            assert_eq!(next, iso(slot), "replacement clock {updated}");
        }
    })
    .await;
}

#[tokio::test]
async fn retry_requeues_keeping_nonce() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-retry";

        assert!(
            put_scheduled(pool, &write(guild, "flaky", &iso(T0), Some(3600)))
                .await
                .unwrap()
        );
        let claimed = claim_due(pool, guild, &iso(NOW), "claim-f", &iso(LEASE), "nonce-f")
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);

        let retry_at = iso(NOW + 30_000);
        assert!(hold_scheduled(pool, guild, "flaky", "claim-f", &retry_at)
            .await
            .unwrap());
        let row = get_scheduled(pool, guild, "flaky").await.unwrap().unwrap();
        assert_eq!(row.next_run_at, retry_at);
        assert!(row.claim_token.is_none());
        assert_eq!(row.occurrence_nonce.as_deref(), Some("nonce-f"));

        assert!(
            !hold_scheduled(pool, guild, "flaky", "claim-wrong", &iso(NOW))
                .await
                .unwrap()
        );
        let claimed = claim_due(
            pool,
            guild,
            &iso(NOW + 60_000),
            "claim-f2",
            &iso(LEASE),
            "n2",
        )
        .await
        .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(
            claimed[0].occurrence_nonce.as_deref(),
            Some("nonce-f"),
            "existing nonce survives a fresh claim"
        );
        assert!(retry_scheduled(
            pool,
            guild,
            "flaky",
            &iso(NOW + 60_000),
            refused_post("claim-f2").await
        )
        .await
        .unwrap());
        let row = get_scheduled(pool, guild, "flaky").await.unwrap().unwrap();
        assert!(row.occurrence_nonce.is_none());
    })
    .await;
}

#[tokio::test]
async fn schedule_ids_are_guild_scoped() {
    with_db(|pool| async move {
        let pool = &pool;
        let (a, b) = ("sched-scope-a", "sched-scope-b");

        assert!(put_scheduled(pool, &write(a, "shared", &iso(T0), None))
            .await
            .unwrap());
        assert!(!put_scheduled(pool, &write(b, "shared", &iso(T0), None))
            .await
            .unwrap());
        assert!(get_scheduled(pool, b, "shared").await.unwrap().is_none());
        assert!(!delete_scheduled(pool, b, "shared").await.unwrap());
        assert!(get_scheduled(pool, a, "shared").await.unwrap().is_some());
        assert!(delete_scheduled(pool, a, "shared").await.unwrap());
    })
    .await;
}

#[tokio::test]
async fn fresh_definitions_start_unfenced() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-fence-fresh";

        assert!(put_scheduled(pool, &write(guild, "fresh", &iso(T0), None))
            .await
            .unwrap());
        let row = get_scheduled(pool, guild, "fresh").await.unwrap().unwrap();
        assert!(
            !row.delivery_uncertain,
            "new definitions are sendable until the pre-wire fence arms"
        );
        let rows = list_scheduled(pool, guild).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].delivery_uncertain);
    })
    .await;
}

#[tokio::test]
async fn legacy_pending_occurrences_backfill_fenced() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-fence-backfill";

        sqlx::raw_sql("ALTER TABLE scheduled_messages DROP COLUMN delivery_uncertain;")
            .execute(pool)
            .await
            .unwrap();
        for (id, nonce, claim, enabled) in [
            ("pending-nonce", Some("nonce-1"), None, true),
            ("pending-claim", None, Some("claim-1"), true),
            ("pending-both", Some("nonce-2"), Some("claim-2"), true),
            ("idle", None, None, true),
            ("disabled-pending", Some("nonce-3"), None, false),
        ] {
            sqlx::query(
                "INSERT INTO scheduled_messages
                   (id, guild_id, channel_id, body, next_run_at, interval_seconds, enabled,
                    created_by, created_at, updated_by, updated_at,
                    claim_token, claimed_at, occurrence_nonce)
                 VALUES ($1, $2, 'chan9', 'hello', $3, NULL, $4,
                         'admin1', $5, 'admin1', $5, $6, $7, $8)",
            )
            .bind(id)
            .bind(guild)
            .bind(iso(T0))
            .bind(enabled)
            .bind(iso(T0))
            .bind(claim)
            .bind(claim.map(|_| iso(T0)))
            .bind(nonce)
            .execute(pool)
            .await
            .unwrap();
        }
        sqlx::raw_sql(include_str!(
            "../migrations/0142_scheduled_delivery_uncertainty.sql"
        ))
        .execute(pool)
        .await
        .unwrap();

        for (id, fenced) in [
            ("pending-nonce", true),
            ("pending-claim", true),
            ("pending-both", true),
            ("idle", false),
            ("disabled-pending", true),
        ] {
            let row = get_scheduled(pool, guild, id).await.unwrap().unwrap();
            assert_eq!(
                row.delivery_uncertain, fenced,
                "{id}: nonce-or-claim backfills fenced, idle stays open"
            );
            assert_eq!(row.body, "hello", "{id}: definition facts survive");
            assert_eq!(row.next_run_at, iso(T0));
        }

        assert!(put_scheduled(pool, &write(guild, "after", &iso(T0), None))
            .await
            .unwrap());
        let after = get_scheduled(pool, guild, "after").await.unwrap().unwrap();
        assert!(!after.delivery_uncertain);
    })
    .await;
}

#[tokio::test]
async fn null_fence_reads_fail_closed() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-fence-null";

        assert!(put_scheduled(pool, &write(guild, "nullf", &iso(T0), None))
            .await
            .unwrap());
        sqlx::query("UPDATE scheduled_messages SET delivery_uncertain = NULL WHERE guild_id = $1 AND id = $2")
            .bind(guild)
            .bind("nullf")
            .execute(pool)
            .await
            .unwrap();

        let row = get_scheduled(pool, guild, "nullf").await.unwrap().unwrap();
        assert!(
            row.delivery_uncertain,
            "an unreadable fence must read fenced"
        );
        let rows = list_scheduled(pool, guild).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].delivery_uncertain);
        let claimed = claim_due(pool, guild, &iso(NOW), "claim-null", &iso(LEASE), "nonce-null")
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert!(
            claimed[0].delivery_uncertain,
            "claim must also fail closed on NULL"
        );
    })
    .await;
}

#[tokio::test]
async fn restart_reclaim_preserves_fence_and_nonce() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-fence-reclaim";

        assert!(
            put_scheduled(pool, &write(guild, "reclaim", &iso(T0), None))
                .await
                .unwrap()
        );
        let claimed = claim_due(pool, guild, &iso(NOW), "claim-1", &iso(LEASE), "nonce-1")
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert!(!claimed[0].delivery_uncertain);
        assert!(
            begin_scheduled_delivery(pool, guild, "reclaim", "claim-1")
                .await
                .unwrap(),
            "the live claim arms the fence"
        );
        let armed = get_scheduled(pool, guild, "reclaim")
            .await
            .unwrap()
            .unwrap();
        assert!(armed.delivery_uncertain);
        assert_eq!(armed.occurrence_nonce.as_deref(), Some("nonce-1"));

        let restarted = claim_due(
            pool,
            guild,
            &iso(LEASE),
            "claim-2",
            &iso(LEASE + 60_000),
            "nonce-2",
        )
        .await
        .unwrap();
        assert_eq!(restarted.len(), 1);
        assert_eq!(
            restarted[0].occurrence_nonce.as_deref(),
            Some("nonce-1"),
            "expiry never mints a new identity for fenced work"
        );
        assert!(
            restarted[0].delivery_uncertain,
            "expiry never clears the fence"
        );
        assert_eq!(restarted[0].claim_token.as_deref(), Some("claim-2"));
    })
    .await;
}

#[tokio::test]
async fn begin_fences_only_the_matching_live_claim() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-fence-begin";

        assert!(put_scheduled(pool, &write(guild, "begin", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            claim_due(pool, guild, &iso(NOW), "claim-1", &iso(LEASE), "nonce-1")
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            !begin_scheduled_delivery(pool, guild, "begin", "claim-wrong")
                .await
                .unwrap(),
            "a wrong claim arms nothing"
        );
        assert!(
            begin_scheduled_delivery(pool, guild, "begin", "claim-1")
                .await
                .unwrap(),
            "the matching live claim arms"
        );
        assert!(
            !begin_scheduled_delivery(pool, guild, "begin", "claim-1")
                .await
                .unwrap(),
            "an armed occurrence never re-arms"
        );

        let mut replaced = write(guild, "begin", &iso(T0 + 5_000), None);
        replaced.created_by = "admin1".to_owned();
        replaced.created_at = iso(T0);
        assert!(put_scheduled(pool, &replaced).await.unwrap());
        let fresh = get_scheduled(pool, guild, "begin").await.unwrap().unwrap();
        assert!(fresh.claim_token.is_none());
        assert!(fresh.occurrence_nonce.is_none());
        assert!(!fresh.delivery_uncertain);
        assert!(
            !begin_scheduled_delivery(pool, guild, "begin", "claim-1")
                .await
                .unwrap(),
            "a replaced claim authorizes no send"
        );

        assert_eq!(
            claim_due(
                pool,
                guild,
                &iso(NOW + 60_000),
                "claim-2",
                &iso(LEASE + 60_000),
                "nonce-2"
            )
            .await
            .unwrap()
            .len(),
            1
        );
        sqlx::query(
            "UPDATE scheduled_messages SET enabled = FALSE WHERE guild_id = $1 AND id = $2",
        )
        .bind(guild)
        .bind("begin")
        .execute(pool)
        .await
        .unwrap();
        assert!(
            !begin_scheduled_delivery(pool, guild, "begin", "claim-2")
                .await
                .unwrap(),
            "a disabled row arms nothing"
        );
        sqlx::query(
            "UPDATE scheduled_messages SET enabled = TRUE, occurrence_nonce = NULL
              WHERE guild_id = $1 AND id = $2",
        )
        .bind(guild)
        .bind("begin")
        .execute(pool)
        .await
        .unwrap();
        assert!(
            !begin_scheduled_delivery(pool, guild, "begin", "claim-2")
                .await
                .unwrap(),
            "a nonce-less claim arms nothing"
        );
    })
    .await;
}

#[tokio::test]
async fn reset_clears_fence_only_after_proven_no_effect_or_completion() {
    with_db(|pool| async move {
        let pool = &pool;
        let guild = "sched-fence-reset";

        assert!(put_scheduled(pool, &write(guild, "retain", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            claim_due(pool, guild, &iso(NOW), "claim-r", &iso(LEASE), "nonce-r")
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(begin_scheduled_delivery(pool, guild, "retain", "claim-r")
            .await
            .unwrap());
        assert!(
            hold_scheduled(pool, guild, "retain", "claim-r", &iso(NOW + 30_000))
                .await
                .unwrap()
        );
        let retained = get_scheduled(pool, guild, "retain").await.unwrap().unwrap();
        assert!(retained.delivery_uncertain);
        assert_eq!(retained.occurrence_nonce.as_deref(), Some("nonce-r"));
        assert!(retained.claim_token.is_none());

        assert!(put_scheduled(pool, &write(guild, "reset", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            claim_due(pool, guild, &iso(NOW), "claim-s", &iso(LEASE), "nonce-s")
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(begin_scheduled_delivery(pool, guild, "reset", "claim-s")
            .await
            .unwrap());
        assert!(retry_scheduled(
            pool,
            guild,
            "reset",
            &iso(NOW + 30_000),
            refused_post("claim-s").await
        )
        .await
        .unwrap());
        let cleared = get_scheduled(pool, guild, "reset").await.unwrap().unwrap();
        assert!(!cleared.delivery_uncertain);
        assert!(cleared.occurrence_nonce.is_none());

        assert!(put_scheduled(pool, &write(guild, "done", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            claim_due(pool, guild, &iso(NOW), "claim-d", &iso(LEASE), "nonce-d")
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(begin_scheduled_delivery(pool, guild, "done", "claim-d")
            .await
            .unwrap());
        let completed = complete_run(pool, guild, "done", &iso(NOW), Some("msg-1"), "claim-d")
            .await
            .unwrap()
            .unwrap();
        assert!(!completed.delivery_uncertain);
        assert!(completed.occurrence_nonce.is_none());

        assert!(put_scheduled(pool, &write(guild, "repl", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            claim_due(pool, guild, &iso(NOW), "claim-p", &iso(LEASE), "nonce-p")
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(begin_scheduled_delivery(pool, guild, "repl", "claim-p")
            .await
            .unwrap());
        let mut replaced = write(guild, "repl", &iso(T0 + 5_000), None);
        replaced.created_by = "admin1".to_owned();
        replaced.created_at = iso(T0);
        assert!(put_scheduled(pool, &replaced).await.unwrap());
        let next = get_scheduled(pool, guild, "repl").await.unwrap().unwrap();
        assert!(!next.delivery_uncertain);
        assert!(next.occurrence_nonce.is_none());
        assert!(next.claim_token.is_none());

        assert!(put_scheduled(pool, &write(guild, "open", &iso(T0), None))
            .await
            .unwrap());
        assert_eq!(
            claim_due(pool, guild, &iso(NOW), "claim-o", &iso(LEASE), "nonce-o")
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            hold_scheduled(pool, guild, "open", "claim-o", &iso(NOW + 30_000))
                .await
                .unwrap()
        );
        let open = get_scheduled(pool, guild, "open").await.unwrap().unwrap();
        assert!(!open.delivery_uncertain);
        assert_eq!(open.occurrence_nonce.as_deref(), Some("nonce-o"));
    })
    .await;
}
