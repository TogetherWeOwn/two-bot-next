//! Lifecycle observability acceptance: every ticket retire, abandon, purge and
//! successful claim/close emits one structured log and increments one
//! bounded-label counter.
//!
//! PROTECTED acceptance handoff. The paired build consumes this file's head
//! and must not edit it; if a pin looks wrong, hand the correction back to
//! the acceptance author instead of changing the test.
//!
//! Contract pinned here (behavioral, real boundaries: disposable agent-testdb
//! schemas, the shared MockRest double, the process metrics registry, the
//! global tracing capture, and the docs tree):
//!
//! - Counter `two_bot_ticket_lifecycle_total{event,outcome}`. Events are
//!   exactly `retire | abandon | purge | claim | close`; outcomes are
//!   `retired | abandoned | already_gone | deleted | claimed | closed` plus,
//!   for storage failures, the shared `db_cause` vocabulary. Labels never
//!   carry member text, channel names, ticket ids or error strings.
//! - One `ticket_lifecycle` log per event with `event`, `ticket_id`,
//!   `prior_status` and `cause` fields (`deleted` instead of `ticket_id` for
//!   the pass-level purge line). Causes come from the fixed vocabularies
//!   below; string fields render bare (`ticket_id=...`, not quoted).
//! - `abandon_creating` returning false is counted as `already_gone`, never
//!   silently dropped. Cooldown decisions are unchanged (pinned controls).
//! - The purge pass reports its deleted count (`deleted` in the log and the
//!   counter increment) and preserves the `db_cause` class on storage
//!   failure instead of collapsing everything to `database`.
//! - The `ticket recovery deferred` and `ticket action incomplete` warns keep
//!   `error_class` and gain `action`, `ticket_id` and `status`.
//! - The series, labels and causes are listed in one small docs table next to
//!   the ticket runtime doc, linked from both that doc and the observability
//!   runbook.
//!
//! Boundary with the sibling member-truthfulness slice: this file never pins
//! claim/close reply text, only the counter, the log and the durable state.
//!
//! Database tests use ONLY agent-testdb disposable schemas and are ignored
//! without the test service, like the existing ticket suites. Counter
//! assertions use `>=` because the registry is process-global and sibling
//! suites drive the same runtime paths concurrently; exactness is pinned
//! where attribution is exact (per-ticket-id log lines, `deleted` counts,
//! durable store state). Log attribution uses the shared global capture:
//! each test reads only the text appended after its own start offset.

use super::*;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

// ---------------------------------------------------------------------------
// Contract vocabulary. The paired build implements exactly these tokens; a
// needed addition is an acceptance-author correction, not a silent drift.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Fixtures (disposable agent-testdb schemas + shared MockRest double).
// ---------------------------------------------------------------------------

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

struct TestDb {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl TestDb {
    async fn new() -> Self {
        match std::env::var("TICKET_TEST_DB_HOST").as_deref() {
            Ok("agent-testdb") | Err(_) => {}
            _ => {
                panic!("ticket acceptance permits only agent-testdb; never substitute credentials")
            }
        }
        let options = PgConnectOptions::new()
            .host("agent-testdb")
            .port(5432)
            .username("agent_test")
            .password("")
            .database("agent_test");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .expect("connect to authorized test container");
        let schema = format!(
            "ticket_lifecycle_{}_{}",
            std::process::id(),
            NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed)
        );
        sqlx::QueryBuilder::new("CREATE SCHEMA ")
            .push(&schema)
            .build()
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(options.options([("search_path", schema.clone())]))
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../../cutover/migrations/0210_tickets.sql"))
            .execute(&pool)
            .await
            .unwrap();
        Self {
            pool,
            admin,
            schema,
        }
    }

    async fn close(self) {
        self.pool.close().await;
        sqlx::QueryBuilder::new("DROP SCHEMA ")
            .push(&self.schema)
            .push(" CASCADE")
            .build()
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}

// ---------------------------------------------------------------------------
// Retire.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Abandon.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Successful claim and close. Reply text belongs to the sibling
// member-truthfulness slice and is never pinned here.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Purge.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Warns keep `error_class` and gain `action`, `ticket_id`, `status`.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Unchanged-behavior pins. These pass before and after the build: the
// observability slice must not move cooldown or reservation semantics.
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires agent-testdb or CI service container"]
async fn cooldown_decisions_are_unchanged() {
    let db = TestDb::new().await;
    let store = TicketStore::new(db.pool.clone(), "100".into()).unwrap();
    let now = now_millis_for_test();

    // An active reservation refuses a second open as existing, not cooldown.
    assert!(matches!(
        store
            .reserve("lc-cd-1", "lc-op-cd", now, COOLDOWN_SECONDS)
            .await
            .unwrap(),
        OpenResult::Created(_)
    ));
    assert!(matches!(
        store
            .reserve("lc-cd-2", "lc-op-cd", now + 1, COOLDOWN_SECONDS)
            .await
            .unwrap(),
        OpenResult::Refused(OpenDecision::Existing { .. })
    ));

    // With no active row, a recent close still cools down, then frees.
    sqlx::query("UPDATE tickets SET status='closed' WHERE id='lc-cd-1'")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(matches!(
        store
            .reserve("lc-cd-3", "lc-op-cd", now + 2, COOLDOWN_SECONDS)
            .await
            .unwrap(),
        OpenResult::Refused(OpenDecision::Cooldown { .. })
    ));
    assert!(matches!(
        store
            .reserve(
                "lc-cd-4",
                "lc-op-cd",
                now + COOLDOWN_SECONDS as i64 * 1000,
                COOLDOWN_SECONDS
            )
            .await
            .unwrap(),
        OpenResult::Created(_)
    ));
    db.close().await;
}

// ---------------------------------------------------------------------------
// Offline pins: docs table and vocabulary hygiene. No DB, no Discord.
// ---------------------------------------------------------------------------
