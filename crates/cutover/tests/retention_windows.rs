//! Retention rolling-window acceptance (failing first, tests only).
//!
//! Parent acceptance under test (exact thresholds, do not weaken):
//! 1. Raw presence/voice rows roll off at <= 30 days while aggregates
//!    (counts, streaks) remain long-term; audit-log cache entries expire at
//!    <= 45 days.
//! 2. An actual guild removal enqueues a guild-data purge; an outage/unavailable
//!    payload does NOT.
//! 3. User deletion requests complete in under 72 hours and produce a receipt.
//! 4. The retention job reports per-class metrics and supports a dry run that
//!    changes nothing.
//!
//! These tests are RED on the current head: there is no `retention` module yet
//! (repo grep shows no retention job, no rolling-window DELETE, no guild-purge
//! job beyond the in-memory voice-room `remove_guild`, and no deletion receipt).
//! The Builder sibling implements production code only and must NOT edit this
//! file; these tests pass unmodified once the contract below exists.
//!
//! ## Builder contract (implement exactly this surface in `two-bot-cutover`)
//!
//! ```rust,ignore
//! pub enum RetentionMode { DryRun, Execute }
//! pub struct RetentionReport {
//!     pub presence_raw_deleted: u64,
//!     pub voice_raw_deleted: u64,
//!     pub audit_cache_deleted: u64,
//!     pub guild_rows_purged: u64,
//!     pub deletions_completed: u64,
//!     pub duration_ms: u64,
//! }
//! impl RetentionReport { pub fn total_deleted(&self) -> u64 }
//! pub struct DeletionReceipt {
//!     pub request_id: String,
//!     pub receipt_id: String,
//!     pub requested_at_unix: i64,
//!     pub completed_at_unix: i64,
//! }
//! pub async fn run_retention(pool: &PgPool, mode: RetentionMode)
//!     -> Result<RetentionReport, impl std::error::Error>;
//! pub async fn handle_guild_delete(pool: &PgPool, guild_id: &str, unavailable: Option<bool>)
//!     -> Result<bool, impl std::error::Error>; // true = purge enqueued
//! pub async fn request_user_deletion(pool: &PgPool, guild_id: &str, user_id: &str)
//!     -> Result<String, impl std::error::Error>; // returns request id
//! pub async fn fulfill_user_deletion(pool: &PgPool, request_id: &str)
//!     -> Result<DeletionReceipt, impl std::error::Error>;
//! ```
//!
//! Table mapping on the current schema (latest migration tree under
//! `crates/cutover/migrations`):
//! * Presence raw = `presence_probe` rows (`observed_at` is ISO-8601 TEXT;
//!   lexicographic comparison is chronological for that format).
//! * Voice raw = `events` rows with a voice-session `event_type`
//!   (`voice_session_started` / `voice_session_ended`), keyed by `occurred_at`.
//! * Long-term aggregates = `member_levels` (counts) and `member_ranks`
//!   (streaks/ladders): never time-purged, however old.
//! * Audit-log cache = `operational_audit_log` rows keyed by `occurred_at`.
//!   The v12 regression tests below also cover age expiry of moderation records.
//! * `run_retention(Execute)` also drains the guild-purge queue filled by
//!   `handle_guild_delete` and completes pending user-deletion requests.
//!
//! ## Reuse boundary (adjacent consent-driven work, not re-implemented here)
//!
//! Per-member suppression/purge semantics belong to the `member_erasure`
//! predicate set; these tests reuse its row-identity intuition (two guilds x
//! two members, survivors must be byte-identical) but assert only removal,
//! timing, and receipts. Guild analytics toggles are out of scope.
//!
//! ## Pinned coverage limits (do not silently claim more)
//!
//! * The cited data-growth analysis report is absent from this environment, so
//!   no threshold here is derived from it; every day-count below comes from the
//!   parent acceptance text. The public audit-log reference is
//!   <https://docs.discord.com/developers/resources/audit-log> (re-verify its
//!   current text before quoting service-side day counts anywhere).
//! * No append-only gateway event-store tables exist on the current schema, so
//!   voice-raw coverage is pinned to `events` as seeded here.
//! * Producer paths are NOT covered: gateway ingestion cadence, backfill/replay
//!   writes, the live-voice in-memory `remove_guild` handoff, and the gateway
//!   call site that must invoke `handle_guild_delete` on real dispatches. The
//!   Builder wires the call site; live-gateway proof is follow-up work.
//! * Fixed fake snowflakes only. Disposable test databases via
//!   `two-bot-testsupport`; never staging or production bindings, never real
//!   user data, no secrets in code or comments.

use sqlx::PgPool;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};
use two_bot_cutover::retention::{
    cancel_guild_purge, fulfill_user_deletion, handle_guild_delete,
    moderation_retention_schema_violations, request_user_deletion, run_moderation_retention,
    run_moderation_retention_at, run_retention, DeletionReceipt, ModerationSweep, RetentionMode,
    RetentionReport, V12Cutover,
};
use two_bot_testsupport::TestDatabase;

const GUILD_A: &str = "111111111111111111";
const GUILD_B: &str = "222222222222222222";
const GONE_GUILD: &str = "333333333333333333";
const MEMBER: &str = "444444444444444444";
const OTHER_MEMBER: &str = "555555555555555555";

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the retention database suite"
            );
            eprintln!("SKIP retention integration: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn guild_delete_names_the_bad_snowflake_and_accepts_the_valid_range() {
    let pool = PgPool::connect_lazy("postgres://unused@localhost/unused").unwrap();
    for (bad, expected) in [
        (
            "not-a-snowflake",
            r#"invalid snowflake "not-a-snowflake": need 17 to 20 digits, no leading zero, maximum 18446744073709551615"#,
        ),
        (
            "1234567890123456",
            r#"invalid snowflake "1234567890123456": need 17 to 20 digits, no leading zero, maximum 18446744073709551615"#,
        ),
        (
            "0123456789012345678",
            r#"invalid snowflake "0123456789012345678": need 17 to 20 digits, no leading zero, maximum 18446744073709551615"#,
        ),
        (
            "18446744073709551616",
            r#"invalid snowflake "18446744073709551616": need 17 to 20 digits, no leading zero, maximum 18446744073709551615"#,
        ),
    ] {
        match handle_guild_delete(&pool, bad, Some(true)).await {
            Err(sqlx::Error::InvalidArgument(message)) => assert_eq!(message, expected),
            other => panic!("{bad} must be refused, got {other:?}"),
        }
    }
    for valid in [
        "10000000000000000",
        "9999999999999999999",
        "18446744073709551615",
    ] {
        assert!(!handle_guild_delete(&pool, valid, Some(true)).await.unwrap());
    }
}

/// Presence raw rows older than 30 days roll off; rows inside the window stay.
#[tokio::test]
async fn presence_raw_older_than_30d_purges_while_fresh_rows_survive() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count, bot_floor)
         VALUES
           ($1, to_char(now() - interval '31 days', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), 10, NULL),
           ($1, to_char(now() - interval '1 day', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), 12, NULL)",
    )
    .bind(GUILD_A)
    .execute(pool)
    .await
    .unwrap();

    let report: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(
        report.presence_raw_deleted, 1,
        "exactly the 31-day presence row must go"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM presence_probe WHERE observed_at >
             to_char(now() - interval '30 days', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')"
        )
        .await,
        1,
        "the 1-day presence row must survive"
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM presence_probe").await,
        1,
        "no other presence row may be touched"
    );
    db.close().await.unwrap();
}

/// Long-term aggregates (counts, streaks) survive the raw purge however old.
#[tokio::test]
async fn long_term_aggregates_survive_the_raw_purge() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
         VALUES ($1, $2, 150, 150, now() - interval '60 days')",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO member_ranks (guild_id, member_id, updated_at)
         VALUES ($1, $2, now() - interval '60 days')",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();

    let report: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(report.presence_raw_deleted, 0);
    assert_eq!(report.voice_raw_deleted, 0);
    let (xp, message_xp): (i64, i64) = sqlx::query_as(
        "SELECT xp, message_xp FROM member_levels WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        (xp, message_xp),
        (150, 150),
        "aggregate counts must be kept"
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM member_ranks").await,
        1,
        "rank/streak rows must be kept"
    );
    db.close().await.unwrap();
}

/// A real guild removal enqueues a purge (drained by the next run); an
/// outage/unavailable payload must NOT enqueue anything.
#[tokio::test]
async fn real_guild_delete_enqueues_purge_but_outage_payload_does_not() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for guild in [GONE_GUILD, GUILD_B] {
        sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
            .bind(guild)
            .bind(MEMBER)
            .execute(pool)
            .await
            .unwrap();
    }

    assert!(
        handle_guild_delete(pool, GONE_GUILD, None).await.unwrap(),
        "a remove without an unavailable flag is a real removal"
    );
    assert!(
        handle_guild_delete(pool, GONE_GUILD, Some(false))
            .await
            .unwrap(),
        "an explicit available flag is a real removal"
    );
    assert!(
        !handle_guild_delete(pool, GUILD_B, Some(true))
            .await
            .unwrap(),
        "an unavailable/outage payload must not enqueue a purge"
    );

    let report: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert!(
        report.guild_rows_purged > 0,
        "the enqueued guild purge must delete rows, got {report:?}"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM members WHERE guild_id = '333333333333333333'"
        )
        .await,
        0,
        "the removed guild's rows must be purged"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM members WHERE guild_id = '222222222222222222'"
        )
        .await,
        1,
        "the outage-flagged guild's rows must survive"
    );
    db.close().await.unwrap();
}

/// A rejoin cancels the queued purge: the guild's new and long-term rows survive
/// the next run.
#[tokio::test]
async fn cancelled_guild_purge_keeps_guild_rows() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
        .bind(GONE_GUILD)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
         VALUES ($1, $2, 150, 150, now())",
    )
    .bind(GONE_GUILD)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();

    assert!(
        handle_guild_delete(pool, GONE_GUILD, None).await.unwrap(),
        "a real removal enqueues a purge"
    );
    assert!(
        cancel_guild_purge(pool, GONE_GUILD, None).await.unwrap(),
        "a rejoin cancels the queued purge"
    );
    assert!(
        !cancel_guild_purge(pool, GONE_GUILD, None).await.unwrap(),
        "a second cancel removes nothing"
    );

    let report: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(
        report.guild_rows_purged, 0,
        "a cancelled purge must delete nothing, got {report:?}"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM members WHERE guild_id = '333333333333333333'"
        )
        .await,
        1,
        "the rejoined guild's rows must survive"
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM member_levels").await,
        1,
        "the rejoined guild's aggregates must survive"
    );
    db.close().await.unwrap();
}

/// A user deletion request completes in under 72 hours and yields a receipt.
#[tokio::test]
async fn user_deletion_request_completes_within_72h_and_yields_receipt() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for (guild, member) in [
        (GUILD_A, MEMBER),
        (GUILD_A, OTHER_MEMBER),
        (GUILD_B, MEMBER),
    ] {
        sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
            .bind(guild)
            .bind(member)
            .execute(pool)
            .await
            .unwrap();
    }
    for (guild, member, xp) in [
        (GUILD_A, MEMBER, 150),
        (GUILD_A, OTHER_MEMBER, 250),
        (GUILD_B, MEMBER, 350),
    ] {
        sqlx::query(
            "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
             VALUES ($1, $2, $3, $3, now())",
        )
        .bind(guild)
        .bind(member)
        .bind(xp)
        .execute(pool)
        .await
        .unwrap();
    }
    for (guild, member, key) in [
        (GUILD_A, MEMBER, "ret-del-own"),
        (GUILD_A, OTHER_MEMBER, "ret-del-other"),
        (GUILD_B, MEMBER, "ret-del-elsewhere"),
    ] {
        sqlx::query(
            "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
             VALUES ('voice_session_started', $2, $1, now(), 'fixture', '{}', $3)",
        )
        .bind(guild)
        .bind(member)
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    }

    let request_id: String = request_user_deletion(pool, GUILD_A, MEMBER).await.unwrap();
    assert!(!request_id.is_empty(), "the request must have an id");
    let receipt: DeletionReceipt = fulfill_user_deletion(pool, &request_id).await.unwrap();
    assert_eq!(receipt.request_id, request_id);
    assert!(
        !receipt.receipt_id.is_empty(),
        "fulfilment must produce a receipt artifact id"
    );
    assert!(
        receipt.completed_at_unix >= receipt.requested_at_unix,
        "completion cannot precede the request"
    );
    assert!(
        receipt.completed_at_unix - receipt.requested_at_unix < 72 * 3600,
        "the deletion SLA is under 72 hours"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM members WHERE guild_id = '111111111111111111'"
        )
        .await,
        1,
        "only the requesting member's row goes; the other member survives"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM members WHERE guild_id = '222222222222222222'"
        )
        .await,
        1,
        "the other guild's rows survive"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '111111111111111111' AND member_id = '444444444444444444'"
        )
        .await,
        0,
        "the requesting user's aggregate counts must go with the receipt"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '111111111111111111' AND member_id = '555555555555555555'"
        )
        .await,
        1,
        "the other member's aggregates survive"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM events WHERE guild_id = '111111111111111111' AND member_id = '444444444444444444'"
        )
        .await,
        0,
        "the requesting user's events must go with the receipt"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM events WHERE guild_id = '111111111111111111' AND member_id = '555555555555555555'"
        )
        .await,
        1,
        "the other member's events survive"
    );
    db.close().await.unwrap();
}

/// A user deletion with an unresolved replay guard stays pending with no
/// receipt: the rows and the request survive until the guard settles.
#[tokio::test]
async fn user_deletion_with_unresolved_guard_stays_pending_without_receipt() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    for (guild, member) in [(GUILD_A, MEMBER), (GUILD_A, OTHER_MEMBER)] {
        sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
            .bind(guild)
            .bind(member)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
             VALUES ($1, $2, 150, 150, now())",
        )
        .bind(guild)
        .bind(member)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
             VALUES ('voice_session_started', $2, $1, now(), 'fixture', '{}', $3)",
        )
        .bind(guild)
        .bind(member)
        .bind(format!("ret-guard-{member}"))
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO internal_idempotency
           (caller_hash, key_hash, action, payload_hash, state, guild_id, actor_id, target_id)
         VALUES (repeat('a', 64), repeat('b', 64), 'role.assign', repeat('c', 64), 'unknown', $1, $2, $2)",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO containment_events
           (audit_entry_id, guild_id, executor_id, action, target_id, weight, occurred_at, state, reason, created_at)
         VALUES ('ret-guard-evt-1', $1, $2, 'ban', $2, 1, '2026-10-01T00:00:00Z', 'contain', 'fixture', '2026-10-01T00:00:00Z')",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO containment_incidents
           (id, guild_id, executor_id, trigger_audit_entry_id, heat, state, result_json, started_at)
         VALUES ('ret-guard-inc-1', $1, $2, 'ret-guard-evt-1', 3, 'containing', '{}', '2026-10-01T00:00:00Z')",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();

    let request_id = request_user_deletion(pool, GUILD_A, MEMBER).await.unwrap();
    let err = fulfill_user_deletion(pool, &request_id).await.unwrap_err();
    assert!(
        format!("{err}").contains("unresolved erasure replay guard")
            || format!("{err:?}").contains("unresolved erasure replay guard"),
        "fulfilment must refuse on the guard, got {err:?}"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '111111111111111111' AND member_id = '444444444444444444'"
        )
        .await,
        1,
        "the guarded user's rows must survive the refusal"
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM internal_idempotency").await,
        1,
        "the in-flight fence must survive"
    );
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retention_deletion_requests WHERE request_id = $1 AND status = 'pending'",
    )
    .bind(&request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(pending, 1, "the refused request must stay pending");
    let receipted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retention_deletion_requests WHERE request_id = $1 AND status = 'completed'",
    )
    .bind(&request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(receipted, 0, "no receipt may be issued while guarded");

    let report: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(
        report.deletions_completed, 0,
        "a guarded request must not count as completed, got {report:?}"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '111111111111111111' AND member_id = '444444444444444444'"
        )
        .await,
        1,
        "the guarded user's rows must survive the scheduled run"
    );

    sqlx::query(
        "UPDATE internal_idempotency SET state = 'completed', response_code = 'success',
         http_status = 200, resource_id = actor_id, affected = 1 WHERE guild_id = $1 AND actor_id = $2",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE containment_incidents SET state = 'contained', completed_at = '2026-10-01T00:00:01Z'
         WHERE guild_id = $1 AND executor_id = $2",
    )
    .bind(GUILD_A)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    let receipt: DeletionReceipt = fulfill_user_deletion(pool, &request_id).await.unwrap();
    assert_eq!(receipt.request_id, request_id);
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '111111111111111111' AND member_id = '444444444444444444'"
        )
        .await,
        0,
        "the settled user's rows must go with the receipt"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '111111111111111111' AND member_id = '555555555555555555'"
        )
        .await,
        1,
        "the other member's rows must survive"
    );
    db.close().await.unwrap();
}

/// A departed guild's purge covers every plan table (including `event_store`)
/// while the other guild is untouched, and a pending deletion for the
/// departed guild completes with a receipt instead of vanishing.
#[tokio::test]
async fn guild_purge_covers_every_plan_table_and_preserves_receipts() {
    fn guild_source(table: &str) -> &str {
        match table {
            "music_playlist_items" => {
                "music_playlist_items JOIN music_playlists ON playlist_id = id"
            }
            _ => table,
        }
    }
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(include_str!("fixtures/member_erasure.sql"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM retention_deletion_requests")
        .execute(pool)
        .await
        .unwrap();
    const FIX_GONE: &str = "1545644954272137297";
    const FIX_OTHER: &str = "1545644954272137298";
    const FIX_USER: &str = "123456789012345678";
    const FIX_USER_2: &str = "123456789012345679";
    for guild in [FIX_GONE, FIX_OTHER] {
        sqlx::query(
            "INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count, bot_floor)
             VALUES ($1, to_char(now() - interval '1 day', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), 10, NULL)",
        )
        .bind(guild)
        .execute(pool)
        .await
        .unwrap();
    }
    let plan = two_bot_cutover::member_erasure::plan();
    let mut other_before: Vec<(String, i64)> = Vec::new();
    for entry in &plan.tables {
        let guild_count: i64 = if entry.table == "lfg_signups" || entry.table == "lfg_roles" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {} WHERE lfg_id IN (SELECT id FROM lfg_posts WHERE guild_id = $1)",
                entry.table
            )))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "feed_deliveries" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM feed_deliveries WHERE feed_id IN (SELECT id FROM feed_relays WHERE guild_id = $1)".to_owned(),
            ))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "self_role_exchanges" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM self_role_exchanges WHERE event_id IN (SELECT event_id FROM self_role_audit WHERE guild_id = $1)".to_owned(),
            ))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "starboard_starrers" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM starboard_starrers WHERE guild_id = $1::bigint".to_owned(),
            ))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "event_voice_presence" {
            sqlx::query_scalar(
                "SELECT count(*) FROM event_voice_presence WHERE event_id IN ($1, $2)",
            )
            .bind(format!("ev-{FIX_OTHER}:{FIX_USER}"))
            .bind(format!("ev-{FIX_OTHER}:{FIX_USER_2}"))
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "retention_deletion_requests" {
            0
        } else {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {} WHERE guild_id = $1",
                guild_source(&entry.table)
            )))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        };
        other_before.push((entry.table.clone(), guild_count));
    }

    let request_id = request_user_deletion(pool, FIX_GONE, FIX_USER)
        .await
        .unwrap();
    assert!(
        handle_guild_delete(pool, FIX_GONE, None).await.unwrap(),
        "a real removal enqueues a purge"
    );
    let report: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(
        report.deletions_completed, 1,
        "the departed guild's pending deletion must complete, not vanish, got {report:?}"
    );
    assert!(
        report.guild_rows_purged > 0,
        "the purge must delete rows, got {report:?}"
    );
    let receipted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retention_deletion_requests WHERE request_id = $1 AND status = 'completed'",
    )
    .bind(&request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        receipted, 1,
        "the pending request for the departed guild must have a receipt"
    );
    for entry in &plan.tables {
        if entry.table == "retention_deletion_requests" {
            continue;
        }
        let gone_count: i64 = if entry.table == "lfg_signups" || entry.table == "lfg_roles" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {} WHERE lfg_id IN (SELECT id FROM lfg_posts WHERE guild_id = $1)",
                entry.table
            )))
            .bind(FIX_GONE)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "feed_deliveries" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM feed_deliveries WHERE feed_id IN (SELECT id FROM feed_relays WHERE guild_id = $1)".to_owned(),
            ))
            .bind(FIX_GONE)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "self_role_exchanges" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM self_role_exchanges WHERE event_id IN (SELECT event_id FROM self_role_audit WHERE guild_id = $1)".to_owned(),
            ))
            .bind(FIX_GONE)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "starboard_starrers" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM starboard_starrers WHERE guild_id = $1::bigint".to_owned(),
            ))
            .bind(FIX_GONE)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if entry.table == "event_voice_presence" {
            sqlx::query_scalar(
                "SELECT count(*) FROM event_voice_presence WHERE event_id IN ($1, $2)",
            )
            .bind(format!("ev-{FIX_GONE}:{FIX_USER}"))
            .bind(format!("ev-{FIX_GONE}:{FIX_USER_2}"))
            .fetch_one(pool)
            .await
            .unwrap()
        } else {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {} WHERE guild_id = $1",
                guild_source(&entry.table)
            )))
            .bind(FIX_GONE)
            .fetch_one(pool)
            .await
            .unwrap()
        };
        assert_eq!(
            gone_count, 0,
            "purged guild must leave zero rows in {}",
            entry.table
        );
    }
    let event_store_gone: i64 =
        sqlx::query_scalar("SELECT count(*) FROM event_store WHERE guild_id = $1")
            .bind(FIX_GONE)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        event_store_gone, 0,
        "the purged guild's event_store rows must go"
    );
    let event_store_other: i64 =
        sqlx::query_scalar("SELECT count(*) FROM event_store WHERE guild_id = $1")
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        event_store_other, 10,
        "the surviving guild's event_store rows must stay (2 members x 5 rows: 1 presence + 3 S8 + 1 S7 invite)"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM presence_probe WHERE guild_id = '1545644954272137297'"
        )
        .await,
        0,
        "the purged guild's probe rows must go"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM presence_probe WHERE guild_id = '1545644954272137298'"
        )
        .await,
        1,
        "the surviving guild's probe rows must stay"
    );
    for (table, before) in &other_before {
        if table == "retention_deletion_requests" {
            continue;
        }
        let after: i64 = if table == "lfg_signups" || table == "lfg_roles" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE lfg_id IN (SELECT id FROM lfg_posts WHERE guild_id = $1)"
            )))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if table == "feed_deliveries" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM feed_deliveries WHERE feed_id IN (SELECT id FROM feed_relays WHERE guild_id = $1)".to_owned(),
            ))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if table == "self_role_exchanges" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM self_role_exchanges WHERE event_id IN (SELECT event_id FROM self_role_audit WHERE guild_id = $1)".to_owned(),
            ))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if table == "starboard_starrers" {
            sqlx::query_scalar(sqlx::AssertSqlSafe(
                "SELECT count(*) FROM starboard_starrers WHERE guild_id = $1::bigint".to_owned(),
            ))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        } else if table == "event_voice_presence" {
            sqlx::query_scalar(
                "SELECT count(*) FROM event_voice_presence WHERE event_id IN ($1, $2)",
            )
            .bind(format!("ev-{FIX_OTHER}:{FIX_USER}"))
            .bind(format!("ev-{FIX_OTHER}:{FIX_USER_2}"))
            .fetch_one(pool)
            .await
            .unwrap()
        } else {
            let table = guild_source(table);
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE guild_id = $1"
            )))
            .bind(FIX_OTHER)
            .fetch_one(pool)
            .await
            .unwrap()
        };
        assert_eq!(
            after, *before,
            "surviving guild's {table} must be untouched"
        );
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn moderation_records_expire_after_three_years_with_live_fences_preserved() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(include_str!("fixtures/retention_safety.sql"))
        .execute(pool)
        .await
        .unwrap();
    for setting in [None, Some("invalid"), Some("9999-12-31T00:00:00Z")] {
        let cutover = V12Cutover::from_setting(setting);
        assert_eq!(
            run_moderation_retention(pool, RetentionMode::Execute, cutover)
                .await
                .unwrap(),
            ModerationSweep::default(),
            "moderation expiry must stay inactive for {setting:?}"
        );
    }
    let active = V12Cutover::from_setting(Some("2020-01-01T00:00:00Z"));
    assert!(
        run_moderation_retention(pool, RetentionMode::DryRun, active)
            .await
            .unwrap()
            .expired
            > 0
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM containment_events").await,
        3
    );
    run_moderation_retention(pool, RetentionMode::Execute, active)
        .await
        .unwrap();
    for table in [
        "join_risk_flags",
        "containment_events",
        "containment_incidents",
        "moderation_idempotency",
        "moderation_audit",
        "moderation_warnings",
        "moderation_scheduled_unbans",
        "moderation_member_bans",
        "automod_delivery_claims",
        "automod_processed_messages",
        "automod_violations",
        "voice_vote_kick_audit",
    ] {
        let query = sqlx::AssertSqlSafe(format!("SELECT guild_id FROM {table} ORDER BY guild_id"));
        let survivors: Vec<String> = sqlx::query_scalar(query).fetch_all(pool).await.unwrap();
        let expected: &[&str] = match table {
            "moderation_idempotency" => &["expired", "guarded", "retained"],
            "join_risk_flags" | "moderation_warnings" | "voice_vote_kick_audit" => &["retained"],
            _ => &["guarded", "retained"],
        };
        assert_eq!(survivors, expected, "{table}");
    }
    db.close().await.unwrap();
}

/// Age counts from the later of creation and completion, and a timestamp that
/// cannot be parsed is counted and skipped without rolling back other expiry.
#[tokio::test]
async fn moderation_expiry_ages_from_completion_and_skips_unparsable_timestamps() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::raw_sql(
        "INSERT INTO containment_events (audit_entry_id, guild_id, action, weight, occurred_at, state, reason, created_at)
         SELECT id, 'g', 'fixture', 1, now()::text, 'observe', 'test', now()::text
         FROM unnest(ARRAY['recent', 'old', 'bad-cooldown', 'bad-start']) AS id;
         INSERT INTO containment_incidents (id, guild_id, executor_id, trigger_audit_entry_id, heat, state, started_at, completed_at, cooldown_until)
         VALUES
          ('recent', 'g', '1', 'recent', 1, 'contained', (now() - interval '40 months')::text, (now() - interval '1 month')::text, NULL),
          ('old', 'g', '1', 'old', 1, 'contained', (now() - interval '40 months')::text, (now() - interval '38 months')::text, NULL),
          ('bad-cooldown', 'g', '1', 'bad-cooldown', 1, 'contained', (now() - interval '40 months')::text, NULL, 'not-a-time'),
          ('bad-start', 'g', '1', 'bad-start', 1, 'contained', 'garbage', NULL, NULL);
         INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at, reason, state, created_at, completed_at)
         VALUES
          ('job-recent', 'g', '1', now(), 'test', 'done', now() - interval '40 months', now() - interval '1 month'),
          ('job-old', 'g', '2', now(), 'test', 'done', now() - interval '40 months', now() - interval '38 months'),
          ('job-open', 'g', '3', now(), 'test', 'cancelled', now() - interval '40 months', NULL);
         INSERT INTO moderation_member_bans (request_id, guild_id, user_id, state, created_at, completed_at)
         VALUES
          ('ban-recent', 'g', '1', 'accepted', now() - interval '40 months', now() - interval '1 month'),
          ('ban-old', 'g', '2', 'accepted', now() - interval '40 months', now() - interval '38 months');
         INSERT INTO automod_delivery_claims (guild_id, message_id, delivery_kind, dry_run, request_hash, claimed_at, completed_at, result_json)
         VALUES
          ('g', 'claim-recent', 'create', FALSE, 'h', now() - interval '40 months', now() - interval '1 month', '{}'),
          ('g', 'claim-old', 'create', FALSE, 'h', now() - interval '40 months', now() - interval '38 months', '{}');
         INSERT INTO automod_processed_messages (guild_id, message_id, user_id, processed_at)
         VALUES
          ('g', 'old', '1', (now() - interval '40 months')::text),
          ('g', 'bad', '1', 'garbage'),
          ('g', 'recent', '1', now()::text);",
    )
    .execute(pool)
    .await
    .unwrap();
    let active = V12Cutover::from_setting(Some("2020-01-01T00:00:00Z"));
    let expected = ModerationSweep {
        expired: 6,
        unparsable: 3,
    };
    assert_eq!(
        run_moderation_retention(pool, RetentionMode::DryRun, active)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM containment_incidents").await,
        4
    );
    assert_eq!(
        run_moderation_retention(pool, RetentionMode::Execute, active)
            .await
            .unwrap(),
        expected
    );
    for (sql, survivors) in [
        (
            "SELECT id FROM containment_incidents ORDER BY id",
            vec!["bad-cooldown", "bad-start", "recent"],
        ),
        (
            "SELECT request_id FROM moderation_scheduled_unbans ORDER BY request_id",
            vec!["job-recent"],
        ),
        (
            "SELECT request_id FROM moderation_member_bans ORDER BY request_id",
            vec!["ban-recent"],
        ),
        (
            "SELECT message_id FROM automod_delivery_claims ORDER BY message_id",
            vec!["claim-recent"],
        ),
        (
            "SELECT message_id FROM automod_processed_messages ORDER BY message_id",
            vec!["bad", "recent"],
        ),
    ] {
        let rows: Vec<String> = sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        assert_eq!(rows, survivors, "{sql}");
    }
    assert_eq!(
        run_moderation_retention(pool, RetentionMode::Execute, active)
            .await
            .unwrap(),
        ModerationSweep {
            expired: 0,
            unparsable: 3,
        }
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn moderation_retention_anchors_match_live_postgres_catalog() {
    let Some(db) = database().await else { return };
    let pool = db.pool();

    let violations = moderation_retention_schema_violations(pool).await.unwrap();
    assert!(
        violations.is_empty(),
        "live schema violations:\n{}",
        violations.join("\n")
    );

    sqlx::query("ALTER TABLE moderation_warnings ADD COLUMN completed_at timestamptz")
        .execute(pool)
        .await
        .unwrap();
    let violations = moderation_retention_schema_violations(pool).await.unwrap();
    assert!(
        violations.iter().any(|msg| {
            msg.contains("moderation_warnings.completed_at")
                && msg.contains("AgeAnchor::CreatedOrCompleted")
        }),
        "{violations:?}"
    );
    db.close().await.unwrap();
}

#[tokio::test]
async fn moderation_expiry_enforces_exact_boundary_equality_and_old_record_deletion() {
    let Some(db) = database().await else { return };
    let pool = db.pool();

    let at = OffsetDateTime::parse("2029-12-25T12:00:00Z", &Rfc3339).unwrap();
    let active = V12Cutover::from_setting(Some("2020-01-01T00:00:00Z"));
    let future_cutover = V12Cutover::from_setting(Some("2029-12-25T12:00:01Z"));

    sqlx::raw_sql(
        "INSERT INTO containment_events (audit_entry_id, guild_id, action, weight, occurred_at, state, reason, created_at)
         SELECT id, '111111111111111111', 'fixture', 1, '2029-12-25T12:00:00Z', 'observe', 'test', '2029-12-25T12:00:00Z'
         FROM unnest(ARRAY['inc-boundary', 'inc-just-old', 'inc-cooldown-future', 'inc-null-old']) AS id;

         INSERT INTO containment_incidents
           (id, guild_id, executor_id, trigger_audit_entry_id, heat, state, started_at, completed_at, cooldown_until)
         VALUES
           ('inc-boundary', '111111111111111111', '1', 'inc-boundary', 1, 'contained',
            '2026-08-25T12:00:00Z', '2026-12-25T12:00:00Z', '2026-12-25T12:00:00Z'),
           ('inc-just-old', '111111111111111111', '1', 'inc-just-old', 1, 'contained',
            '2026-08-25T12:00:00Z', '2026-12-25T11:59:59.999999Z', '2029-12-25T12:00:00Z'),
           ('inc-cooldown-future', '111111111111111111', '1', 'inc-cooldown-future', 1, 'contained',
            '2026-08-25T12:00:00Z', '2026-10-25T12:00:00Z', '2029-12-25T12:00:00.000001Z'),
           ('inc-null-old', '111111111111111111', '1', 'inc-null-old', 1, 'contained',
            '2026-08-25T12:00:00Z', NULL, NULL);

         INSERT INTO moderation_scheduled_unbans
           (request_id, guild_id, user_id, execute_at, reason, state, created_at, completed_at)
         VALUES
           ('unban-boundary', '111111111111111111', '101', '2030-01-01T00:00:00Z', 'test', 'done',
            '2026-08-25T12:00:00Z', '2026-12-25T12:00:00Z'),
           ('unban-just-old', '111111111111111111', '102', '2030-01-01T00:00:00Z', 'test', 'done',
            '2026-08-25T12:00:00Z', '2026-12-25T11:59:59.999999Z'),
           ('unban-null-old', '111111111111111111', '103', '2030-01-01T00:00:00Z', 'test', 'cancelled',
            '2026-08-25T12:00:00Z', NULL),
           ('unban-pending-old', '111111111111111111', '104', '2030-01-01T00:00:00Z', 'test', 'pending',
            '2026-08-25T12:00:00Z', '2026-10-25T12:00:00Z');

         INSERT INTO moderation_member_bans
           (request_id, guild_id, user_id, state, created_at, completed_at)
         VALUES
           ('ban-recent', '111111111111111111', '1', 'accepted',
            '2026-08-25T12:00:00Z', '2029-11-25T12:00:00Z'),
           ('ban-boundary', '111111111111111111', '2', 'accepted',
            '2026-08-25T12:00:00Z', '2026-12-25T12:00:00Z'),
           ('ban-just-old', '111111111111111111', '3', 'accepted',
            '2026-08-25T12:00:00Z', '2026-12-25T11:59:59.999999Z'),
           ('ban-old', '111111111111111111', '4', 'rejected',
            '2026-08-25T12:00:00Z', '2026-10-25T12:00:00Z'),
           ('ban-null-old', '111111111111111111', '5', 'accepted',
            '2026-08-25T12:00:00Z', NULL),
           ('ban-null-boundary', '111111111111111111', '6', 'accepted',
            '2026-12-25T12:00:00Z', NULL),
           ('ban-skew-created', '111111111111111111', '7', 'accepted',
            '2029-11-25T12:00:00Z', '2026-08-25T12:00:00Z'),
           ('ban-unsettled', '111111111111111111', '8', 'prepared',
            '2026-08-25T12:00:00Z', '2026-10-25T12:00:00Z');

         INSERT INTO automod_delivery_claims
           (guild_id, message_id, delivery_kind, dry_run, request_hash, claimed_at, completed_at, result_json)
         VALUES
           ('111111111111111111', 'claim-recent', 'create', FALSE, 'h1',
            '2026-08-25T12:00:00Z', '2029-11-25T12:00:00Z', '{}'),
           ('111111111111111111', 'claim-boundary', 'create', FALSE, 'h2',
            '2026-08-25T12:00:00Z', '2026-12-25T12:00:00Z', '{}'),
           ('111111111111111111', 'claim-just-old', 'create', FALSE, 'h3',
            '2026-08-25T12:00:00Z', '2026-12-25T11:59:59.999999Z', '{}'),
           ('111111111111111111', 'claim-old', 'create', FALSE, 'h4',
            '2026-08-25T12:00:00Z', '2026-10-25T12:00:00Z', '{}'),
           ('111111111111111111', 'claim-null-old', 'create', FALSE, 'h5',
            '2026-08-25T12:00:00Z', NULL, '{}'),
           ('111111111111111111', 'claim-null-boundary', 'create', FALSE, 'h6',
            '2026-12-25T12:00:00Z', NULL, '{}'),
           ('111111111111111111', 'claim-skew-claimed', 'create', FALSE, 'h7',
            '2029-11-25T12:00:00Z', '2026-08-25T12:00:00Z', '{}'),
           ('111111111111111111', 'claim-unsettled', 'create', FALSE, 'h8',
            '2026-08-25T12:00:00Z', '2026-10-25T12:00:00Z', NULL);",
    )
    .execute(pool)
    .await
    .unwrap();

    assert_eq!(
        run_moderation_retention_at(pool, RetentionMode::Execute, future_cutover, at)
            .await
            .unwrap(),
        ModerationSweep::default()
    );

    let expected = ModerationSweep {
        expired: 10,
        unparsable: 0,
    };
    assert_eq!(
        run_moderation_retention_at(pool, RetentionMode::DryRun, active, at)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM moderation_member_bans").await,
        8
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM automod_delivery_claims").await,
        8
    );

    assert_eq!(
        run_moderation_retention_at(pool, RetentionMode::Execute, active, at)
            .await
            .unwrap(),
        expected
    );
    for (sql, survivors) in [
        (
            "SELECT id FROM containment_incidents ORDER BY id",
            vec!["inc-boundary", "inc-cooldown-future"],
        ),
        (
            "SELECT request_id FROM moderation_scheduled_unbans ORDER BY request_id",
            vec!["unban-boundary", "unban-pending-old"],
        ),
        (
            "SELECT request_id FROM moderation_member_bans ORDER BY request_id",
            vec![
                "ban-boundary",
                "ban-null-boundary",
                "ban-recent",
                "ban-skew-created",
                "ban-unsettled",
            ],
        ),
        (
            "SELECT message_id FROM automod_delivery_claims ORDER BY message_id",
            vec![
                "claim-boundary",
                "claim-null-boundary",
                "claim-recent",
                "claim-skew-claimed",
                "claim-unsettled",
            ],
        ),
    ] {
        let rows: Vec<String> = sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        assert_eq!(rows, survivors, "{sql}");
    }

    assert_eq!(
        run_moderation_retention_at(pool, RetentionMode::Execute, active, at)
            .await
            .unwrap(),
        ModerationSweep::default()
    );

    let one_us_later = at + Duration::microseconds(1);
    assert_eq!(
        run_moderation_retention_at(pool, RetentionMode::Execute, active, one_us_later)
            .await
            .unwrap(),
        ModerationSweep {
            expired: 7,
            unparsable: 0,
        }
    );
    for (sql, survivors) in [
        (
            "SELECT id FROM containment_incidents ORDER BY id",
            Vec::<&str>::new(),
        ),
        (
            "SELECT request_id FROM moderation_scheduled_unbans ORDER BY request_id",
            vec!["unban-pending-old"],
        ),
        (
            "SELECT request_id FROM moderation_member_bans ORDER BY request_id",
            vec!["ban-recent", "ban-skew-created", "ban-unsettled"],
        ),
        (
            "SELECT message_id FROM automod_delivery_claims ORDER BY message_id",
            vec!["claim-recent", "claim-skew-claimed", "claim-unsettled"],
        ),
    ] {
        let rows: Vec<String> = sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        assert_eq!(rows, survivors, "{sql}");
    }

    let leap_at = OffsetDateTime::parse("2027-02-28T00:00:00Z", &Rfc3339).unwrap();
    sqlx::raw_sql(
        "INSERT INTO moderation_member_bans
           (request_id, guild_id, user_id, state, created_at, completed_at)
         VALUES
           ('ban-leap-boundary', '222222222222222222', '1', 'accepted',
            '2023-01-01T00:00:00Z', '2024-02-28T00:00:00Z'),
           ('ban-leap-just-old', '222222222222222222', '2', 'accepted',
            '2023-01-01T00:00:00Z', '2024-02-27T23:59:59.999999Z');",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        run_moderation_retention_at(pool, RetentionMode::Execute, active, leap_at)
            .await
            .unwrap(),
        ModerationSweep {
            expired: 1,
            unparsable: 0,
        }
    );
    let leap_survivors: Vec<String> = sqlx::query_scalar(
        "SELECT request_id FROM moderation_member_bans WHERE guild_id = '222222222222222222' ORDER BY request_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(leap_survivors, vec!["ban-leap-boundary"]);

    db.close().await.unwrap();
}
