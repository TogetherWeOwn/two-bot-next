//! sqlx automod persistence; callers use the same pool as the bot's S6 store.
//!
//! Delivery claims prevent duplicate effects/funnel awards. The legacy ledger
//! counts each matched message once, even across different edit revisions.
//! Claim tokens fence stale completions. No lease automatically retries a
//! mutation whose Discord outcome is uncertain. Never log SQL binds here.
//!
//! An owner also holds a Postgres advisory lock until its row is released,
//! started or settled. Postgres frees the lock when the owner's connection
//! closes, so a free lock on such a row means that its owner is gone and the
//! next delivery may take the claim over. No clock is involved: a slow owner
//! keeps its claim, and a restarted bot does not wait for a lease to end.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use sqlx::pool::PoolConnection;
use sqlx::postgres::{
    PgAdvisoryLock, PgAdvisoryLockGuard, PgAdvisoryLockKey, PgArguments, Postgres,
};
use sqlx::query::Query;
use sqlx::{Connection, PgPool, Transaction};
use tokio::sync::Mutex;

use crate::automod::AutomodFilter;
use crate::automod_runtime::{
    AutomodClaimLedger, AutomodMatch, DeliveryKey, LedgerClaim, MessageSubject, ViolationRecord,
};
pub use crate::automod_runtime::{CompletionKind, StoredOutcome};

/// The longest that one bot waits while another one checks the same message. The check is
/// one statement after the claim, so it usually takes a few milliseconds.
const VERDICT_MAX: std::time::Duration = std::time::Duration::from_secs(2);

/// Transaction handle returned by a [`RecordGuard`].
pub type RecordTransaction<'a> =
    Pin<Box<dyn Future<Output = Result<Transaction<'a, Postgres>, sqlx::Error>> + Send + 'a>>;

/// Holds the shared erasure lock and verifies the gateway session record
/// before automod writes claims or violations (#3880).
pub type RecordGuard = Arc<dyn Fn() -> RecordTransaction<'static> + Send + Sync>;

#[derive(Clone)]
pub struct AutomodStore {
    pool: PgPool,
    record_guard: Arc<OnceLock<RecordGuard>>,
}

impl fmt::Debug for AutomodStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutomodStore")
            .field("pool", &self.pool)
            .field("guarded", &self.record_guard.get().is_some())
            .finish()
    }
}

/// Opaque claim capability: only the winning insert or takeover can create it.
pub struct DeliveryClaim {
    key: DeliveryKey,
    token: crate::Secret<String>,
    /// The connection whose advisory lock shows that this owner is alive.
    hold: Mutex<Option<Hold>>,
}

type Hold = PgAdvisoryLockGuard<PoolConnection<Postgres>>;

impl fmt::Debug for DeliveryClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliveryClaim")
            .field("key", &self.key)
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

// The token is <lock>.<nonce>[:repeat][/count]. The owner holds everything
// before '/'. Counting appends the original sanction step in the same commit.
// Neither piece of recovery evidence contains content or a content digest.
const REPEAT: &str = ":repeat";

fn owner_token(lock: i64, repeated: bool) -> String {
    let tag = if repeated { REPEAT } else { "" };
    format!("{lock}.{:032x}{tag}", rand::random::<u128>())
}

/// The advisory lock key that a claim token names. Tokens from before owners
/// held a lock name none, and their claims are never taken over.
fn lock_key(token: &str) -> Option<i64> {
    token.split_once('.')?.0.parse().ok()
}

#[derive(Debug)]
pub enum ClaimResult {
    Acquired(DeliveryClaim),
    InFlight,
    Replayed(StoredOutcome),
    /// A released pre-count claim preserved its match decision: the retry
    /// owns a rotated claim and replays these IDs/reason code without
    /// re-running the mutable repeat tracker. The caller still reconciles
    /// through target resolution, counting and planning.
    Preserved(DeliveryClaim, AutomodMatch),
    /// The previous owner died before it sent anything. Carries its match
    /// decision when it had reached one.
    Recovered(DeliveryClaim, Option<AutomodMatch>),
}

impl From<ClaimResult> for LedgerClaim<DeliveryClaim> {
    fn from(result: ClaimResult) -> Self {
        match result {
            ClaimResult::Acquired(claim) => Self::Acquired(claim),
            ClaimResult::InFlight => Self::InFlight,
            ClaimResult::Replayed(outcome) => Self::Replayed(outcome),
            ClaimResult::Preserved(claim, matched) => Self::Preserved(claim, matched),
            ClaimResult::Recovered(claim, matched) => {
                let repeated = claim.token.expose().ends_with(REPEAT);
                Self::Recovered(claim, matched, repeated)
            }
        }
    }
}

/// Production ledger: delegates 1:1 so the SQL above stays the single
/// arbitration authority for the shared activation orchestrator.
impl AutomodClaimLedger for AutomodStore {
    type Claim = DeliveryClaim;
    type Error = sqlx::Error;

    fn author_on_record(&self, _author_id: &str) -> bool {
        true
    }

    async fn ledger_claim(
        &self,
        key: &DeliveryKey,
    ) -> Result<LedgerClaim<DeliveryClaim>, sqlx::Error> {
        self.claim(key).await.map(LedgerClaim::from)
    }

    async fn ledger_claim_with_repeat(
        &self,
        key: &DeliveryKey,
        repeated: bool,
    ) -> Result<LedgerClaim<DeliveryClaim>, sqlx::Error> {
        self.claim_with_repeat(key, repeated)
            .await
            .map(LedgerClaim::from)
    }

    fn ledger_preserve(
        &self,
        claim: &DeliveryClaim,
        matched: &AutomodMatch,
    ) -> impl Future<Output = Result<bool, sqlx::Error>> + Send {
        self.preserve_match(claim, matched)
    }

    fn ledger_mark_started(
        &self,
        claim: &DeliveryClaim,
    ) -> impl Future<Output = Result<bool, sqlx::Error>> + Send {
        self.mark_mutation_started(claim)
    }

    fn ledger_complete(
        &self,
        claim: &DeliveryClaim,
        outcome: &StoredOutcome,
    ) -> impl Future<Output = Result<bool, sqlx::Error>> + Send {
        self.complete(claim, outcome)
    }

    fn ledger_release(
        &self,
        claim: &DeliveryClaim,
    ) -> impl Future<Output = Result<bool, sqlx::Error>> + Send {
        self.release_unmutated(claim)
    }

    fn ledger_record(
        &self,
        claim: &DeliveryClaim,
        subject: &MessageSubject,
        filter: AutomodFilter,
        at_iso: &str,
    ) -> impl Future<Output = Result<ViolationRecord, sqlx::Error>> + Send {
        self.record_violation(claim, subject, filter, at_iso)
    }
}

/// One conflicting delivery-claim row: settled receipt plus the preserved
/// pre-count decision (IDs only, no message content) and its owner's token.
type ClaimRow = (
    Option<sqlx::types::Json<StoredOutcome>>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    String,
);

impl AutomodStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            record_guard: Arc::new(OnceLock::new()),
        }
    }

    /// Wire a guard that holds the shared erasure lock and checks the gateway
    /// session record before claims or violations are written (#3880).
    pub fn set_record_guard(&self, guard: RecordGuard) {
        let _ = self.record_guard.set(guard);
    }

    async fn hold_record(&self) -> Result<Option<Transaction<'static, Postgres>>, sqlx::Error> {
        match self.record_guard.get() {
            Some(guard) => guard().await.map(Some),
            None => Ok(None),
        }
    }

    pub async fn claim(&self, key: &DeliveryKey) -> Result<ClaimResult, sqlx::Error> {
        self.claim_with_repeat(key, false).await
    }

    /// Claim a delivery. Next to another bot, that one can be checking the same message at
    /// this moment. It may not be able to save the message, so this bot has to count it too
    /// and needs the verdict (#3507). An owner that died gives its claim up at once.
    async fn claim_with_repeat(
        &self,
        key: &DeliveryKey,
        repeated: bool,
    ) -> Result<ClaimResult, sqlx::Error> {
        let started = tokio::time::Instant::now();
        loop {
            if let Some(result) = self.try_claim(key, repeated).await? {
                return Ok(result);
            }
            if started.elapsed() >= VERDICT_MAX {
                return Ok(ClaimResult::InFlight);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// `None` while the bot that has the claim is still checking the message.
    async fn try_claim(
        &self,
        key: &DeliveryKey,
        repeated: bool,
    ) -> Result<Option<ClaimResult>, sqlx::Error> {
        let guard_tx = self.hold_record().await?;
        // Lock first: a row must never be visible before its owner's lock.
        let lock = rand::random::<i64>();
        let token = owner_token(lock, repeated);
        let mut hold = PgAdvisoryLock::with_key(PgAdvisoryLockKey::BigInt(lock))
            .acquire(self.pool.acquire().await?)
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO automod_delivery_claims
               (guild_id, message_id, delivery_kind, dry_run, request_hash, claim_token)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT DO NOTHING",
        )
        .bind(&key.guild_id)
        .bind(&key.message_id)
        .bind(key.kind_name())
        .bind(key.dry_run)
        .bind(&key.request_hash)
        .bind(&token)
        .execute(&mut *hold)
        .await?
        .rows_affected()
            == 1;
        drop(guard_tx);
        if inserted {
            return Ok(Some(ClaimResult::Acquired(DeliveryClaim {
                key: key.clone(),
                token: token.into(),
                hold: Mutex::new(Some(hold)),
            })));
        }
        let row: Option<ClaimRow> = sqlx::query_as(
            "SELECT result_json, matched_filter, matched_guild_id, matched_channel_id,
                    matched_message_id, matched_author_id, released, claim_token
             FROM automod_delivery_claims
             WHERE guild_id = $1 AND message_id = $2 AND delivery_kind = $3
               AND dry_run = $4 AND request_hash = $5",
        )
        .bind(&key.guild_id)
        .bind(&key.message_id)
        .bind(key.kind_name())
        .bind(key.dry_run)
        .bind(&key.request_hash)
        .fetch_optional(&mut *hold)
        .await?;
        let Some((
            result,
            filter_name,
            guild_id,
            channel_id,
            message_id,
            author_id,
            released,
            previous,
        )) = row
        else {
            return Ok(None);
        };
        if let Some(result) = result {
            return Ok(Some(ClaimResult::Replayed(result.0)));
        }
        let matched = match (filter_name, guild_id, channel_id, message_id, author_id) {
            (
                Some(filter_name),
                Some(guild_id),
                Some(channel_id),
                Some(message_id),
                Some(author_id),
            ) => {
                let Some(filter) = AutomodFilter::from_persisted_name(&filter_name) else {
                    // An unrecognised stored name is replayable state
                    // corruption, never an invented match: block the retry
                    // for explicit reconciliation instead of accepting fresh.
                    return Ok(Some(ClaimResult::InFlight));
                };
                Some(AutomodMatch {
                    subject: MessageSubject {
                        guild_id,
                        channel_id,
                        message_id,
                        author_id,
                    },
                    filter,
                    funnel: key.kind.funnel(true),
                })
            }
            _ => None,
        };
        // Rotate ownership of a claim that its owner released, or whose owner
        // is gone. Only one retry wins; losers stay InFlight. Once a mutation
        // has started its outcome is unknown, so nobody takes the claim over.
        let (owner, count) = previous.split_at(previous.find('/').unwrap_or(previous.len()));
        let token = owner_token(lock, owner.ends_with(REPEAT));
        let rotated = sqlx::query(
            "UPDATE automod_delivery_claims
             SET claim_token = $6, released = FALSE
             WHERE guild_id = $1 AND message_id = $2 AND delivery_kind = $3
               AND dry_run = $4 AND request_hash = $5
               AND claim_token = $7 AND result_json IS NULL AND mutation_started = FALSE
               AND (released OR pg_try_advisory_xact_lock($8))",
        )
        .bind(&key.guild_id)
        .bind(&key.message_id)
        .bind(key.kind_name())
        .bind(key.dry_run)
        .bind(&key.request_hash)
        .bind(format!("{token}{count}"))
        .bind(&previous)
        .bind(lock_key(&previous))
        .execute(&mut *hold)
        .await?
        .rows_affected()
            == 1;
        if !rotated {
            return Ok(matched.is_some().then_some(ClaimResult::InFlight));
        }
        let claim = DeliveryClaim {
            key: key.clone(),
            token: token.into(),
            hold: Mutex::new(Some(hold)),
        };
        Ok(Some(match matched {
            Some(matched) if released => ClaimResult::Preserved(claim, matched),
            matched => ClaimResult::Recovered(claim, matched),
        }))
    }

    /// Run one write of a claim on the connection that holds it. True when it
    /// changed the row. `ends_hold` marks a write after which the row itself
    /// refuses every takeover: the connection goes back, and later writes
    /// (each fenced by the token) use the pool.
    async fn write(
        &self,
        claim: &DeliveryClaim,
        query: Query<'_, Postgres, PgArguments>,
        ends_hold: bool,
    ) -> Result<bool, sqlx::Error> {
        let mut hold = claim.hold.lock().await;
        let result = match hold.as_deref_mut() {
            Some(owner) => query.execute(owner).await?,
            None => query.execute(&self.pool).await?,
        };
        let written = result.rows_affected() == 1;
        if written && ends_hold {
            *hold = None;
        }
        Ok(written)
    }

    /// Preserve a pre-count match decision on the winning claim. The gateway
    /// calls this immediately after `inspect` returns a match, before target
    /// resolution: a same-revision retry then replays these IDs/reason code
    /// even when unrelated traffic has since swept the mutable in-memory
    /// repeat history. Setting is idempotent and owner-gated by token; only
    /// an active unmutated claim can carry a decision. Returns `false` when
    /// the claim is gone, settled, started, or counted.
    pub async fn preserve_match(
        &self,
        claim: &DeliveryClaim,
        matched: &AutomodMatch,
    ) -> Result<bool, sqlx::Error> {
        if claim.key.dry_run
            || claim.key.guild_id != matched.subject.guild_id
            || claim.key.message_id != matched.subject.message_id
        {
            return Err(sqlx::Error::InvalidArgument(
                "preserved match requires a matching enforce claim".into(),
            ));
        }
        let query = sqlx::query(
            "UPDATE automod_delivery_claims
             SET matched_filter = $1, matched_guild_id = $2, matched_channel_id = $3,
                 matched_message_id = $4, matched_author_id = $5
             WHERE claim_token = $6 AND guild_id = $7 AND message_id = $8
               AND matched_filter IS NULL AND mutation_started = FALSE
               AND counted = FALSE AND result_json IS NULL AND released = FALSE",
        )
        .bind(matched.filter.as_str())
        .bind(&matched.subject.guild_id)
        .bind(&matched.subject.channel_id)
        .bind(&matched.subject.message_id)
        .bind(&matched.subject.author_id)
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id);
        self.write(claim, query, false).await
    }

    /// Commit this fence BEFORE sending the first Discord mutation. On failure
    /// the caller sends nothing; after success only `complete` can settle it.
    pub async fn mark_mutation_started(&self, claim: &DeliveryClaim) -> Result<bool, sqlx::Error> {
        let query = sqlx::query(
            "UPDATE automod_delivery_claims SET mutation_started = TRUE
             WHERE split_part(claim_token, '/', 1) = $1 AND guild_id = $2 AND message_id = $3
               AND result_json IS NULL AND mutation_started = FALSE AND dry_run = FALSE
               AND released = FALSE",
        )
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id);
        self.write(claim, query, true).await
    }

    pub async fn complete(
        &self,
        claim: &DeliveryClaim,
        outcome: &StoredOutcome,
    ) -> Result<bool, sqlx::Error> {
        if claim.key.dry_run
            && (outcome.deleted
                || !matches!(
                    outcome.outcome,
                    CompletionKind::Accepted | CompletionKind::DryRun
                ))
        {
            return Err(sqlx::Error::InvalidArgument(
                "dry-run claim cannot complete a mutation".into(),
            ));
        }
        let query = sqlx::query(
            "UPDATE automod_delivery_claims SET result_json = $1, completed_at = CURRENT_TIMESTAMP
             WHERE split_part(claim_token, '/', 1) = $2 AND guild_id = $3 AND message_id = $4 AND result_json IS NULL
               AND released = FALSE",
        )
        .bind(sqlx::types::Json(outcome))
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id);
        self.write(claim, query, true).await
    }

    /// Resolver/DB failures before mutation can be retried — but only before
    /// counting. Once the violation ledger holds this delivery, the claim is
    /// reconciliation evidence: keep it even if no Discord mutation started,
    /// so a retry never degrades to a silent AlreadyProcessed. After marking
    /// any mutation started, retain the claim even if a later followup was
    /// rejected.
    ///
    /// When the claim carries a preserved match decision, the row is marked
    /// released instead of deleted: the same-revision retry replays the
    /// decision (`ClaimResult::Preserved`) without re-running the mutable
    /// in-memory repeat tracker, which unrelated traffic may have swept in
    /// the meantime. Claims with no decision delete as before. Returns
    /// `false` when the claim is gone, settled, started, or counted.
    pub async fn release_unmutated(&self, claim: &DeliveryClaim) -> Result<bool, sqlx::Error> {
        let query = sqlx::query(
            "UPDATE automod_delivery_claims SET released = TRUE
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3
               AND mutation_started = FALSE AND counted = FALSE AND result_json IS NULL
               AND matched_filter IS NOT NULL AND released = FALSE",
        )
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id);
        if self.write(claim, query, true).await? {
            return Ok(true);
        }
        let query = sqlx::query(
            "DELETE FROM automod_delivery_claims
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3
               AND mutation_started = FALSE AND counted = FALSE AND result_json IS NULL
               AND matched_filter IS NULL",
        )
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id);
        self.write(claim, query, true).await
    }

    /// Run only for a resolved enforcing match (including protected targets).
    /// Inserting the processed ID FIRST arbitrates concurrent retries before
    /// the counter is touched, unlike a SELECT-then-increment race.
    ///
    /// Only the claim that inserted the ID becomes `counted`. When its owner
    /// dies there, the next owner gets the same count and `inserted` back, so
    /// it finishes the enforcement without counting the message again.
    pub async fn record_violation(
        &self,
        claim: &DeliveryClaim,
        subject: &MessageSubject,
        filter: AutomodFilter,
        at_iso: &str,
    ) -> Result<ViolationRecord, sqlx::Error> {
        if claim.key.dry_run
            || claim.key.guild_id != subject.guild_id
            || claim.key.message_id != subject.message_id
        {
            return Err(sqlx::Error::InvalidArgument(
                "violation requires a matching enforce claim".into(),
            ));
        }
        let guard_tx = self.hold_record().await?;
        let mut hold = claim.hold.lock().await;
        let mut tx = match guard_tx {
            Some(tx) => tx,
            None => {
                let mut tx = match hold.as_deref_mut() {
                    Some(owner) => owner.begin().await?,
                    None => self.pool.begin().await?,
                };
                sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                    .execute(&mut *tx)
                    .await?;
                tx
            }
        };
        let active: Option<Option<i32>> = sqlx::query_scalar(
            "SELECT CASE WHEN counted THEN split_part(claim_token, '/', 2)::int END
             FROM automod_delivery_claims
             WHERE split_part(claim_token, '/', 1) = $1 AND guild_id = $2 AND message_id = $3
               AND NOT mutation_started AND result_json IS NULL AND NOT released
               AND (NOT counted OR EXISTS (
                   SELECT 1 FROM automod_processed_messages
                   WHERE guild_id = $2 AND message_id = $3 AND user_id = $4
               )) FOR UPDATE",
        )
        .bind(claim.token.expose())
        .bind(&subject.guild_id)
        .bind(&subject.message_id)
        .bind(&subject.author_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(counted) = active else {
            return Err(sqlx::Error::InvalidArgument(
                "violation requires an active unmutated claim".into(),
            ));
        };
        if let Some(count) = counted {
            return Ok(ViolationRecord {
                count: count as u64,
                inserted: true,
            });
        }
        lock_violation_tables(&mut tx).await?;
        if deleted_since(&mut tx, subject, at_iso).await? {
            sqlx::query(
                "DELETE FROM automod_delivery_claims
                 WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3
                   AND NOT counted AND NOT mutation_started AND result_json IS NULL
                   AND NOT released",
            )
            .bind(claim.token.expose())
            .bind(&subject.guild_id)
            .bind(&subject.message_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Err(sqlx::Error::InvalidArgument(
                "member data deleted since delivery".into(),
            ));
        }
        let violation = count_violation(&mut tx, subject, filter, at_iso).await?;
        sqlx::query(
            "UPDATE automod_delivery_claims SET counted = $4,
                claim_token = CASE WHEN $4 THEN claim_token || '/' || $5::int ELSE claim_token END
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3",
        )
        .bind(claim.token.expose())
        .bind(&subject.guild_id)
        .bind(&subject.message_id)
        .bind(violation.inserted)
        .bind(violation.count as i32)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(violation)
    }

    /// Count a violation without a claim, for a delivery that must not be stored.
    /// Only for an author whom the bot has on record.
    pub async fn record_unclaimed_violation(
        &self,
        subject: &MessageSubject,
        filter: AutomodFilter,
        at_iso: &str,
    ) -> Result<ViolationRecord, sqlx::Error> {
        let mut tx = match self.hold_record().await? {
            Some(tx) => tx,
            None => {
                self.pool
                    .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                    .await?
            }
        };
        lock_violation_tables(&mut tx).await?;
        if deleted_since(&mut tx, subject, at_iso).await? {
            tx.rollback().await?;
            return Err(sqlx::Error::InvalidArgument(
                "member data deleted since delivery".into(),
            ));
        }
        let violation = count_violation(&mut tx, subject, filter, at_iso).await?;
        tx.commit().await?;
        Ok(violation)
    }
}

async fn lock_violation_tables(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::query("LOCK TABLE automod_processed_messages, automod_violations IN ROW EXCLUSIVE MODE")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn deleted_since(
    tx: &mut Transaction<'_, Postgres>,
    subject: &MessageSubject,
    at_iso: &str,
) -> Result<bool, sqlx::Error> {
    let Some(began_at_ms) = crate::parse_iso_millis(at_iso) else {
        return Ok(false);
    };
    crate::privacy::deleted_since_in(tx, &subject.guild_id, &subject.author_id, began_at_ms).await
}

async fn count_violation(
    tx: &mut Transaction<'_, Postgres>,
    subject: &MessageSubject,
    filter: AutomodFilter,
    at_iso: &str,
) -> Result<ViolationRecord, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO automod_processed_messages (guild_id, message_id, user_id, processed_at)
         VALUES ($1, $2, $3, $4) ON CONFLICT (guild_id, message_id) DO NOTHING",
    )
    .bind(&subject.guild_id)
    .bind(&subject.message_id)
    .bind(&subject.author_id)
    .bind(at_iso)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1;
    let count = if inserted {
        let (count,): (i32,) = sqlx::query_as(
            "INSERT INTO automod_violations
               (guild_id, user_id, violation_count, last_filter, last_message_id, updated_at)
             VALUES ($1, $2, 1, $3, $4, $5)
             ON CONFLICT (guild_id, user_id) DO UPDATE
               SET violation_count = automod_violations.violation_count + 1,
                   last_filter = excluded.last_filter,
                   last_message_id = excluded.last_message_id,
                   updated_at = excluded.updated_at
             RETURNING violation_count",
        )
        .bind(&subject.guild_id)
        .bind(&subject.author_id)
        .bind(filter.as_str())
        .bind(&subject.message_id)
        .bind(at_iso)
        .fetch_one(&mut **tx)
        .await?;
        count
    } else {
        existing_count(tx, subject).await?
    };
    Ok(ViolationRecord {
        count: count as u64,
        inserted,
    })
}

async fn existing_count(
    tx: &mut Transaction<'_, Postgres>,
    subject: &MessageSubject,
) -> Result<i32, sqlx::Error> {
    let (user_id, count): (String, i32) = sqlx::query_as(
        "SELECT p.user_id, v.violation_count FROM automod_processed_messages p
         JOIN automod_violations v ON v.guild_id = p.guild_id AND v.user_id = p.user_id
         WHERE p.guild_id = $1 AND p.message_id = $2",
    )
    .bind(&subject.guild_id)
    .bind(&subject.message_id)
    .fetch_one(&mut **tx)
    .await?;
    if user_id != subject.author_id {
        return Err(sqlx::Error::InvalidArgument(
            "automod message id belongs to another user".into(),
        ));
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automod_runtime::{FunnelDisposition, MessageDeliveryKind};

    #[test]
    fn claim_debug_redacts_capability_in_nested_results() {
        let fixture_token = "automod-claim-capability-fixture";
        let key = DeliveryKey {
            guild_id: "guild".into(),
            message_id: "message".into(),
            kind: MessageDeliveryKind::Create,
            dry_run: false,
            request_hash: "revision".into(),
        };
        let claim = DeliveryClaim {
            key,
            token: fixture_token.to_owned().into(),
            hold: Mutex::new(None),
        };
        assert_eq!(claim.token.expose(), fixture_token);
        for output in [format!("{claim:?}"), format!("{claim:#?}")] {
            assert!(output.contains("[REDACTED]"));
            assert!(!output.contains(fixture_token));
        }
        let result = ClaimResult::Acquired(claim);
        for output in [format!("{result:?}"), format!("{result:#?}")] {
            assert!(output.contains("[REDACTED]"));
            assert!(!output.contains(fixture_token));
        }
        let ClaimResult::Acquired(claim) = result else {
            unreachable!()
        };
        let matched = AutomodMatch {
            subject: MessageSubject {
                guild_id: "guild".into(),
                channel_id: "channel".into(),
                message_id: "message".into(),
                author_id: "author".into(),
            },
            filter: AutomodFilter::BadWords,
            funnel: FunnelDisposition::CaptureOnly,
        };
        let result = ClaimResult::Preserved(claim, matched);
        for output in [format!("{result:?}"), format!("{result:#?}")] {
            assert!(output.contains("[REDACTED]"));
            assert!(!output.contains(fixture_token));
        }
    }
}
