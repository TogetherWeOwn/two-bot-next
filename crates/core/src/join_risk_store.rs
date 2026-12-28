//! Durable join-risk claims.
//!
//! Ports legacy `two-bot` at `d5d1179348feb9157bcac8c875de9399d4f5c76a`:
//! `src/moderation/containmentStore.ts` (`recordJoinRisk`, blob
//! `283e877060ca4398c8f700a6752b00026c1e73b1`) over the legacy table
//! recreated by migration `0360_join_risk_flags.sql`. Scoring stays in
//! [`JoinRiskObservation::score`]; this store makes the
//! check-duplicate / count / score / insert sequence atomic and restart-safe.
//! It registers no listener, executes nothing and does not arm containment.
//!
//! The advisory-lock key uses the legacy derivation (first two big-endian
//! `int4`s of SHA-256 over `joins:{guild}`), so a legacy process on the same
//! database serializes against this store. Timestamps are canonical
//! `YYYY-MM-DDTHH:MM:SS.sssZ` TEXT in storage only.

use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};

use crate::raid::{JoinRiskEvidence, JoinRiskObservation};
use crate::temporal::Moment;

/// `0000-01-01T00:00:00.000Z`: the earliest four-digit-year ISO instant.
const MIN_ISO_MS: i64 = -62_167_219_200_000;
/// Last four-digit-year ISO instant.
const MAX_ISO_MS: i64 = 253_402_300_799_999;

#[derive(Debug, thiserror::Error)]
pub enum JoinRiskStoreError {
    #[error("join-risk store database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("invalid join-risk record: {0}")]
    Invalid(&'static str),
}

/// Result of [`JoinRiskStore::record`].
#[derive(Debug, Clone, PartialEq)]
pub enum JoinRiskClaim {
    /// This call inserted the observation and persisted its evidence.
    /// Pass `persisted = true` to [`JoinRiskEvidence::staff_message`].
    Persisted {
        evidence: Box<JoinRiskEvidence>,
        /// Prior claimed rows in the window plus this join (legacy `joinCount`).
        join_count: u64,
    },
    /// The event ID was already claimed. Nothing is recounted or reinserted
    /// (legacy `{ persisted: false, score: 0, reasons: [], flagged: false }`).
    /// A failed send must not turn this replay into a second alert.
    Duplicate,
}

/// Durable claims over the legacy `join_risk_flags` table.
#[derive(Debug, Clone)]
pub struct JoinRiskStore {
    pool: PgPool,
}

impl JoinRiskStore {
    /// Reuse the runtime's pool instead of opening a separate pool per handler.
    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Atomically claim `observation.event_id` and persist its evidence at
    /// `now_ms` (legacy `recordJoinRisk`).
    ///
    /// Claims for one guild are serialized; the recent-row count and score are
    /// computed inside that lock, so concurrent joins count each event ID once
    /// and every claim sees every earlier claim exactly once. All claimed rows
    /// count — including unflagged and bulk-suppressed ones — and the current
    /// join contributes one, exactly like the legacy `COUNT(*)` plus one.
    pub async fn record(
        &self,
        observation: JoinRiskObservation,
        now_ms: i64,
    ) -> Result<JoinRiskClaim, JoinRiskStoreError> {
        let now = instant_in_range(now_ms).ok_or(JoinRiskStoreError::Invalid("processing time"))?;
        let first = observation
            .first_in_window_ms(now_ms)
            .and_then(|ms| instant_in_range(ms.max(MIN_ISO_MS)))
            .ok_or(JoinRiskStoreError::Invalid("window cutoff"))?;
        let mut tx = self.pool.begin().await?;
        advisory_lock(
            &mut tx,
            &format!("joins:{guild}", guild = observation.guild_id),
        )
        .await?;
        let existing: Option<String> =
            sqlx::query_scalar("SELECT event_id FROM join_risk_flags WHERE event_id = $1")
                .bind(&observation.event_id)
                .fetch_optional(&mut *tx)
                .await?;
        if existing.is_some() {
            tx.commit().await?;
            return Ok(JoinRiskClaim::Duplicate);
        }
        // PostgreSQL spells ISO year zero as 1 BC.
        let recent: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM join_risk_flags
             WHERE guild_id = $1 AND
               (CASE WHEN starts_with(created_at, '0000-')
                     THEN '0001' || substr(created_at, 5) || ' BC'
                     ELSE created_at END)::timestamptz BETWEEN $2 AND $3",
        )
        .bind(&observation.guild_id)
        .bind(first)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        let evidence = observation.score(recent.max(0) as u64);
        let reasons = serde_json::to_string(&evidence.reasons)
            .map_err(|_| JoinRiskStoreError::Invalid("reasons"))?;
        sqlx::query(
            "INSERT INTO join_risk_flags \
               (event_id, guild_id, member_id, account_created_at, joined_at, source, score, \
                reasons_json, bulk_join_window, flagged, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&evidence.observation.event_id)
        .bind(&evidence.observation.guild_id)
        .bind(&evidence.observation.member_id)
        .bind(&evidence.observation.account_created_at)
        .bind(&evidence.observation.joined_at)
        .bind(&evidence.observation.source)
        .bind(i32::from(evidence.score))
        .bind(&reasons)
        .bind(evidence.observation.bulk_join_window)
        .bind(evidence.flagged)
        .bind(Moment::from(now).floor_iso_millis())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(JoinRiskClaim::Persisted {
            join_count: evidence.join_count,
            evidence: Box::new(evidence),
        })
    }
}

async fn advisory_lock(tx: &mut PgConnection, scope: &str) -> Result<(), sqlx::Error> {
    let (high, low) = legacy_lock_key(scope);
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(high)
        .bind(low)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Legacy `createHash('sha256')…readInt32BE(0)` / `readInt32BE(4)`.
fn legacy_lock_key(scope: &str) -> (i32, i32) {
    let digest = Sha256::digest(scope.as_bytes());
    (
        i32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]),
        i32::from_be_bytes([digest[4], digest[5], digest[6], digest[7]]),
    )
}

fn instant_in_range(ms: i64) -> Option<time::OffsetDateTime> {
    if !(MIN_ISO_MS..=MAX_ISO_MS).contains(&ms) {
        return None;
    }
    Moment::from_unix_millis(ms)?.ceil_postgres()
}
