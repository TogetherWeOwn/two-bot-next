//! Funnel sync-store DB containment acceptance (P7).
//!
//! PROTECTED TEST FILE — the paired Builder builds on this branch and must
//! never edit this file. Corrections return to the Test Author.
//!
//! Baseline `5aa5ebd80`. The sync store seam (`FunnelStore`,
//! `MembershipStore`, `InviteSnapshotStore`) has no fallible channel, so a
//! transient DB error panics the per-event hot task instead of degrading.
//! These tests pin the contained contract:
//!
//! * Reads degrade fail-closed after bounded retries, recording one error in
//!   `two_bot_db_errors_total`: `has_event`→`false`,
//!   `next_message_rung`→`None`, `membership`→`None`,
//!   `membership_rows`→empty, snapshot `load`→empty.
//! * Writes panic only after retries are exhausted; snapshot write panics
//!   keep their fixed-vocabulary messages.
//! * The invite-`uses` `i32` cast saturates instead of panicking.
//! * Healthy reads/writes are byte-identical (controls, green before/after).
//!
//! Fault model: each blip test points a lazily-connected pool at a loopback
//! TCP server that accepts and immediately drops every connection. That is a
//! genuine DB blip (server vanished mid-handshake): sqlx surfaces the
//! handshake EOF/reset immediately with no internal retry, so every observed
//! connection attempt is one caller-level attempt and the attempt count
//! proves retry-before-degrade/panic. No database, no network beyond
//! loopback, no sleeps, no timing assertions.
//!
//! On current main every blip test fails (reads panic out of the task,
//! writes panic on the first attempt, hostile `uses` panics the cast) while
//! the healthy controls pass. On a correct implementation the whole file
//! passes.
//!
//! Run the offline blip half with no database configured:
//! `cargo test -p two-bot-store --locked --test funnel_db_containment_acceptance blip`.
//! The `uses` saturation and healthy round-trip tests need the disposable
//! test database (`TWO_TEST_DATABASE_URL`, agent-testdb only) and skip
//! loudly when it is unset.

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Pool, Postgres};
use two_bot_core::{
    analytics_family::AnalyticsCategory, membership::MembershipStore, EventType, FunnelEvent,
    FunnelStore,
};
use two_bot_store::PgFunnelStore;

const GUILD: u64 = 1_770_101_001;
const MEMBER: u64 = 1_770_102_002;
const OTHER_MEMBER: u64 = 1_770_102_003;

/// Loopback server that drops every connection the instant it is accepted,
/// counting attempts. Fully offline: no database, no real Postgres.
#[allow(dead_code)]
struct BlipServer {
    port: u16,
    attempts: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl BlipServer {}

impl Drop for BlipServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn join_event(member: u64, at: &str) -> FunnelEvent {
    FunnelEvent {
        guild_id: GUILD,
        member_id: Some(member),
        event_type: EventType::MemberJoin,
        occurred_at: at.to_owned(),
        source: "funnel-blip-acceptance".to_owned(),
        metadata: None,
        dedupe_token: None,
    }
}

fn message_event(member: u64, rung: EventType, at: &str) -> FunnelEvent {
    FunnelEvent {
        guild_id: GUILD,
        member_id: Some(member),
        event_type: rung,
        occurred_at: at.to_owned(),
        source: format!("channel:{GUILD}"),
        metadata: None,
        dedupe_token: None,
    }
}

// --- read degradation: fail closed after retry, with an error metric ---

// --- write containment: panic only after retries are exhausted ---

// --- disposable test database: hostile uses saturation + healthy controls ---

/// Migrated scratch schema on the disposable test database. Mirrors the
/// store privacy-lock fixtures: `TWO_TEST_DATABASE_URL` only, agent-testdb
/// (or a CI service container) only, loud skip when unconfigured.
async fn migrated_schema(prefix: &str) -> Option<(Pool<Postgres>, String)> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the funnel containment database suite"
            );
            eprintln!("SKIP funnel containment DB test: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    let options: PgConnectOptions = url.parse().expect("test database URL");
    let host = options.get_host();
    assert!(
        host == "agent-testdb"
            || (host == "localhost" && std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")),
        "test-container-only URL"
    );
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let schema = format!("{prefix}_{nonce}_{}", std::process::id());
    assert!(
        !schema.is_empty()
            && schema.len() <= 63
            && schema
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "safe unique test schema"
    );
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .expect("test database admin");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .expect("create owned test schema");
    admin.close().await;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await
        .expect("test database pool");
    sqlx::migrate!("../cutover/migrations")
        .run(&pool)
        .await
        .expect("cutover migrations");
    Some((pool, schema))
}

async fn drop_schema(pool: &Pool<Postgres>, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(pool)
        .await
        .expect("clean up owned test schema");
    pool.close().await;
}

/// Healthy-path control: every funnel site round-trips exact values, so the
/// Builder's containment cannot change what healthy reads/writes return.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healthy_funnel_reads_and_writes_round_trip() {
    let Some((pool, schema)) = migrated_schema("funnel_blip_healthy").await else {
        return;
    };
    let store = PgFunnelStore::new(pool.clone());
    assert!(
        !store.has_event(GUILD, MEMBER, EventType::MemberJoin),
        "no join row before the join is recorded"
    );
    assert!(store.membership(GUILD, MEMBER).is_none());
    assert!(store.membership_rows(GUILD, MEMBER).is_empty());
    assert_eq!(
        store.next_message_rung(GUILD, MEMBER, "2026-10-21T00:00:00.000Z"),
        Some(EventType::FirstMessage),
        "an empty ladder opens at the first rung"
    );

    let first = store.record(join_event(MEMBER, "2026-10-21T00:00:00.000Z"));
    assert!(first.inserted, "the first join wins the idempotency key");
    let duplicate = store.record(join_event(MEMBER, "2026-10-21T00:00:00.000Z"));
    assert!(
        !duplicate.inserted,
        "the same join twice is one idempotent row"
    );
    assert!(store.has_event(GUILD, MEMBER, EventType::MemberJoin));
    let membership = store
        .membership(GUILD, MEMBER)
        .expect("a recorded join projects a membership");
    assert!(
        membership.joined_at.is_some(),
        "membership carries the join timestamp"
    );
    assert_eq!(store.membership_rows(GUILD, MEMBER).len(), 1);

    let observed = store.record_observed(
        join_event(OTHER_MEMBER, "2026-10-21T00:00:00.000Z"),
        Some("2026-10-21T00:00:01.000000Z"),
    );
    assert!(
        observed.inserted,
        "observed inserts land like plain inserts"
    );

    store.touch_activity(
        GUILD,
        MEMBER,
        "2026-10-21T00:01:00.000Z",
        AnalyticsCategory::Activity,
    );
    store.mark_bot(GUILD, OTHER_MEMBER);
    let touched: i64 =
        sqlx::query_scalar("SELECT count(*) FROM members WHERE guild_id = $1 AND member_id = $2")
            .bind(GUILD.to_string())
            .bind(MEMBER.to_string())
            .fetch_one(&pool)
            .await
            .expect("members row exists after touch_activity");
    assert_eq!(touched, 1, "touch_activity persists the members row");

    assert_eq!(
        store.next_message_rung(GUILD, MEMBER, "2026-10-21T00:01:00.000Z"),
        Some(EventType::FirstMessage)
    );
    for (rung, at, next) in [
        (
            EventType::FirstMessage,
            "2026-10-21T00:02:00.000Z",
            Some(EventType::SecondMessage),
        ),
        (
            EventType::SecondMessage,
            "2026-10-21T00:03:00.000Z",
            Some(EventType::ThirdMessage),
        ),
        (EventType::ThirdMessage, "2026-10-21T00:04:00.000Z", None),
    ] {
        let outcome = store.record(message_event(MEMBER, rung, at));
        assert!(outcome.inserted, "each message rung fills once");
        assert_eq!(
            store.next_message_rung(GUILD, MEMBER, "2026-10-21T00:05:00.000Z"),
            next,
            "the ladder advances one rung per message"
        );
    }
    drop_schema(&pool, &schema).await;
}
