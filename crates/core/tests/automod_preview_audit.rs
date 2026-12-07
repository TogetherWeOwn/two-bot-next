#![cfg(feature = "db")]

//! Database proofs for the preview audit transaction (spec §6, T17 core half).
//! These tests use the shared disposable database fixture and run in the
//! standard CI integration sweep with its guarded `TWO_TEST_DATABASE_URL`.
//! None of the tests consults DATABASE_URL or inherited application credentials.
//!
//! The lock test checks exclusion and rollback using two transactions. The row
//! test uses a rolled-back transaction over `pg_temp` to check insertion and
//! same-transaction reload. The committed-row test checks replay on a separate
//! connection; it does not prove that a real handler commits before replying.

use std::time::Duration;

use sqlx::{migrate::Migrator, Connection, PgPool, Postgres, Transaction};
use tokio::time::Instant;
use two_bot_core::automod_preview_attempt::PreviewAttemptStore;
use two_bot_core::automod_preview_audit as preview_audit;
use two_bot_core::automod_preview_store::SqlPreviewStore;
use two_bot_testsupport::TestDatabase;

const MIGRATION: &str = include_str!("../../cutover/migrations/0130_custom_commands.sql");
const AT: &str = "2026-11-02T08:00:00.123456Z";

fn matched_record() -> two_bot_core::custom_commands::AuditRecord {
    preview_audit::preview_audit_record(
        "test-guild-one",
        "actor-one",
        "channel-one",
        "matched",
        "filter=bad_words;exemption=none;mode=dry_run;len=0_50".to_owned(),
    )
}

const INTERACTION_ID: &str = "lock-test-999";
const OTHER_INTERACTION_ID: &str = "1000";

async fn try_claim(tx: &mut Transaction<'_, Postgres>, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(preview_audit::preview_audit_id(id))
        .fetch_one(&mut **tx)
        .await
}

async fn observe_claims(pool: &PgPool) -> Result<(bool, bool, bool), sqlx::Error> {
    let mut holder = pool.begin().await?;
    preview_audit::lock_preview_attempt(&mut holder, INTERACTION_ID).await?;

    // Both transactions stay open, so the contender uses a separate connection.
    let mut contender = pool.begin().await?;
    let same = try_claim(&mut contender, INTERACTION_ID).await?;
    let other = try_claim(&mut contender, OTHER_INTERACTION_ID).await?;

    holder.rollback().await?;
    let released = try_claim(&mut contender, INTERACTION_ID).await?;
    contender.rollback().await?;
    Ok((same, other, released))
}

#[tokio::test]
async fn preview_claim_excludes_contender_and_rollback_releases_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
    let db = TestDatabase::create(&url, &Migrator::DEFAULT).await?;
    let observations = observe_claims(db.pool()).await;
    db.close().await?;

    // Assert after teardown so a broken lock cannot strand the fixture.
    let (same, other, released) = observations?;
    assert!(!same, "claim lock excludes the same interaction");
    assert!(other, "unrelated interaction remains independent");
    assert!(released, "rollback releases the claim");
    Ok(())
}

#[tokio::test]
async fn committed_preview_replays_on_another_connection() -> Result<(), Box<dyn std::error::Error>>
{
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
    let db = TestDatabase::create(&url, &Migrator::DEFAULT).await?;
    let proof = tokio::spawn(verify_committed_replay(db.pool().clone())).await;
    db.close().await?;
    proof??;
    Ok(())
}

#[tokio::test]
async fn sql_preview_store_releases_a_live_claim_at_its_deadline(
) -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
    let db = TestDatabase::create(&url, &Migrator::DEFAULT).await?;
    let proof = tokio::spawn(verify_live_claim_expiry(db.pool().clone())).await;
    db.close().await?;
    proof??;
    Ok(())
}

async fn verify_live_claim_expiry(pool: PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(MIGRATION).execute(&pool).await?;
    let id = preview_audit::preview_audit_id("live-claim-999");
    let deadline = Instant::now() + Duration::from_millis(1_500);
    let mut holder = SqlPreviewStore::new(&pool, deadline);
    assert_eq!(holder.claim_and_read(&id).await?, None);

    // Expire the original client budget with the holder still alive. PostgreSQL
    // uses real time, so its relative idle timer does not advance with Tokio.
    // The contender's 750ms lock timeout is shorter than either idle timeout.
    tokio::time::pause();
    tokio::time::advance(deadline.saturating_duration_since(Instant::now())).await;
    tokio::time::resume();
    let mut contender = SqlPreviewStore::new(&pool, Instant::now() + Duration::from_secs(5));
    assert_eq!(contender.claim_and_read(&id).await?, None);
    let error = holder
        .insert_and_commit(matched_record(), &id, AT)
        .await
        .expect_err("the expired holder cannot commit");
    assert!(matches!(error, sqlx::Error::Io(err) if err.kind() == std::io::ErrorKind::TimedOut));
    assert_eq!(
        contender
            .insert_and_commit(matched_record(), &id, AT)
            .await?,
        "2026-11-02 08:00:00.123456+00"
    );
    Ok(())
}

async fn verify_committed_replay(pool: PgPool) -> Result<(), sqlx::Error> {
    // This persistent table lives only in the guarded disposable database.
    sqlx::raw_sql(MIGRATION).execute(&pool).await?;
    let mut writer = pool.acquire().await?;
    let mut reader = pool.acquire().await?;
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reader)
        .await?;
    assert_ne!(
        writer_pid, reader_pid,
        "proof requires distinct connections"
    );

    let id = preview_audit::preview_audit_id("committed-replay-999");
    let mut tx = writer.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'America/New_York'")
        .execute(&mut *tx)
        .await?;
    preview_audit::lock_preview_attempt(&mut tx, "committed-replay-999").await?;
    assert_eq!(
        preview_audit::load_preview_audit(&mut *tx, &id).await?,
        None
    );
    let stored = preview_audit::insert_preview_audit(&mut *tx, &matched_record(), &id, AT).await?;
    assert_eq!(
        preview_audit::load_preview_audit(&mut *reader, &id).await?,
        None,
        "uncommitted insert is not visible on the other connection"
    );
    tx.commit().await?;

    let mut replay = reader.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *replay)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'Asia/Tokyo'")
        .execute(&mut *replay)
        .await?;
    preview_audit::lock_preview_attempt(&mut replay, "committed-replay-999").await?;
    let row = preview_audit::load_preview_audit(&mut *replay, &id)
        .await?
        .expect("committed row is visible on the other connection");
    assert_eq!(stored, "2026-11-02 08:00:00.123456+00");
    assert_eq!(row.created_at, stored);
    assert_eq!(row.outcome, "matched");
    assert_eq!(row.reason, matched_record().reason);
    let expected = two_bot_core::automod_preview_report::render_preview_reply(
        &two_bot_core::automod_preview::PreviewVerdict {
            result: two_bot_core::automod_preview::PreviewResult::Matched,
            filter: Some(two_bot_core::automod::AutomodFilter::BadWords),
            knobs: two_bot_core::automod_preview::deciding_knobs(
                two_bot_core::automod::AutomodFilter::BadWords,
            ),
            exemption: None,
            dry_run: true,
        },
        &stored,
    );
    assert_eq!(
        preview_audit::replay_preview_reply(&row.outcome, row.reason.as_deref(), &row.created_at),
        Some(expected)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM automation_audit_log WHERE id = $1")
        .bind(&id)
        .fetch_one(&mut *replay)
        .await?;
    assert_eq!(count, 1);
    replay.rollback().await?;
    Ok(())
}
