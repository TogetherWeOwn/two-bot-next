//! sqlx automod persistence; callers use the same pool as the bot's S6 store.
//!
//! Delivery claims prevent duplicate effects/funnel awards. The legacy ledger
//! counts each matched message once, even across different edit revisions.
//! Claim tokens fence stale completions. No lease automatically retries a
//! mutation whose Discord outcome is uncertain. Never log SQL binds here.

use std::future::Future;

use sqlx::{PgPool, Postgres, Transaction};

use crate::automod::AutomodFilter;
use crate::automod_runtime::{
    AutomodClaimLedger, AutomodMatch, DeliveryKey, LedgerClaim, MessageSubject, ViolationRecord,
};
pub use crate::automod_runtime::{CompletionKind, StoredOutcome};

/// The longest that one bot waits while another one checks the same message. The check is
/// one statement after the claim, so it usually takes a few milliseconds.
const VERDICT_MAX: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct AutomodStore {
    pool: PgPool,
}

/// Opaque claim capability: only the winning insert can create it.
#[derive(Debug)]
pub struct DeliveryClaim {
    key: DeliveryKey,
    token: crate::Secret<String>,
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
}

impl From<ClaimResult> for LedgerClaim<DeliveryClaim> {
    fn from(result: ClaimResult) -> Self {
        match result {
            ClaimResult::Acquired(claim) => Self::Acquired(claim),
            ClaimResult::InFlight => Self::InFlight,
            ClaimResult::Replayed(outcome) => Self::Replayed(outcome),
            ClaimResult::Preserved(claim, matched) => Self::Preserved(claim, matched),
        }
    }
}

/// Production ledger: delegates 1:1 so the SQL above stays the single
/// arbitration authority for the shared activation orchestrator.
impl AutomodClaimLedger for AutomodStore {
    type Claim = DeliveryClaim;
    type Error = sqlx::Error;

    async fn ledger_claim(
        &self,
        key: &DeliveryKey,
    ) -> Result<LedgerClaim<DeliveryClaim>, sqlx::Error> {
        self.claim(key).await.map(LedgerClaim::from)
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
/// pre-count decision (IDs only, no message content).
type ClaimRow = (
    Option<sqlx::types::Json<StoredOutcome>>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
);

impl AutomodStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Claim a delivery. Next to another bot, that one can be checking the same message at
    /// this moment. It may not be able to save the message, so this bot has to count it too
    /// and needs the verdict (#3507). A bot that ended in between left none.
    pub async fn claim(&self, key: &DeliveryKey) -> Result<ClaimResult, sqlx::Error> {
        let started = tokio::time::Instant::now();
        loop {
            if let Some(result) = self.try_claim(key).await? {
                return Ok(result);
            }
            if started.elapsed() >= VERDICT_MAX {
                return Ok(ClaimResult::InFlight);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// `None` while the bot that has the claim is still checking the message.
    async fn try_claim(&self, key: &DeliveryKey) -> Result<Option<ClaimResult>, sqlx::Error> {
        let inserted: Option<(String,)> = sqlx::query_as(
            "INSERT INTO automod_delivery_claims
               (guild_id, message_id, delivery_kind, dry_run, request_hash)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT DO NOTHING RETURNING claim_token",
        )
        .bind(&key.guild_id)
        .bind(&key.message_id)
        .bind(key.kind_name())
        .bind(key.dry_run)
        .bind(&key.request_hash)
        .fetch_optional(&self.pool)
        .await?;
        if let Some((token,)) = inserted {
            return Ok(Some(ClaimResult::Acquired(DeliveryClaim {
                key: key.clone(),
                token: token.into(),
            })));
        }
        let row: Option<ClaimRow> = sqlx::query_as(
            "SELECT result_json, matched_filter, matched_guild_id, matched_channel_id,
                    matched_message_id, matched_author_id, released
             FROM automod_delivery_claims
             WHERE guild_id = $1 AND message_id = $2 AND delivery_kind = $3
               AND dry_run = $4 AND request_hash = $5",
        )
        .bind(&key.guild_id)
        .bind(&key.message_id)
        .bind(key.kind_name())
        .bind(key.dry_run)
        .bind(&key.request_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(Some(match row {
            None | Some((None, None, ..)) => return Ok(None),
            Some((Some(result), ..)) => ClaimResult::Replayed(result.0),
            Some((
                None,
                Some(filter_name),
                Some(guild_id),
                Some(channel_id),
                Some(message_id),
                Some(author_id),
                true,
            )) => {
                let Some(filter) = AutomodFilter::from_persisted_name(&filter_name) else {
                    // An unrecognised stored name is replayable state
                    // corruption, never an invented match: block the retry
                    // for explicit reconciliation instead of accepting fresh.
                    return Ok(Some(ClaimResult::InFlight));
                };
                let matched = AutomodMatch {
                    subject: MessageSubject {
                        guild_id,
                        channel_id,
                        message_id,
                        author_id,
                    },
                    filter,
                    funnel: key.kind.funnel(true),
                };
                // Rotate ownership to the retry so it can reconcile through
                // target resolution, counting and planning. Only one retry
                // wins; losers stay InFlight.
                let rotated: Option<(String,)> = sqlx::query_as(
                    "UPDATE automod_delivery_claims
                     SET claim_token = gen_random_uuid()::text, released = FALSE
                     WHERE guild_id = $1 AND message_id = $2 AND delivery_kind = $3
                       AND dry_run = $4 AND request_hash = $5
                       AND released = TRUE AND result_json IS NULL
                       AND matched_filter IS NOT NULL AND mutation_started = FALSE
                       AND counted = FALSE
                     RETURNING claim_token",
                )
                .bind(&key.guild_id)
                .bind(&key.message_id)
                .bind(key.kind_name())
                .bind(key.dry_run)
                .bind(&key.request_hash)
                .fetch_optional(&self.pool)
                .await?;
                match rotated {
                    Some((token,)) => ClaimResult::Preserved(
                        DeliveryClaim {
                            key: key.clone(),
                            token: token.into(),
                        },
                        matched,
                    ),
                    None => ClaimResult::InFlight,
                }
            }
            _ => ClaimResult::InFlight,
        }))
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
        let affected = sqlx::query(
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
        .bind(&claim.key.message_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// Commit this fence BEFORE sending the first Discord mutation. On failure
    /// the caller sends nothing; after success only `complete` can settle it.
    pub async fn mark_mutation_started(&self, claim: &DeliveryClaim) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "UPDATE automod_delivery_claims SET mutation_started = TRUE
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3
               AND result_json IS NULL AND mutation_started = FALSE AND dry_run = FALSE
               AND released = FALSE",
        )
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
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
        let affected = sqlx::query(
            "UPDATE automod_delivery_claims SET result_json = $1, completed_at = CURRENT_TIMESTAMP
             WHERE claim_token = $2 AND guild_id = $3 AND message_id = $4 AND result_json IS NULL
               AND released = FALSE",
        )
        .bind(sqlx::types::Json(outcome))
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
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
        let marked: Option<(bool,)> = sqlx::query_as(
            "UPDATE automod_delivery_claims SET released = TRUE
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3
               AND mutation_started = FALSE AND counted = FALSE AND result_json IS NULL
               AND matched_filter IS NOT NULL AND released = FALSE
             RETURNING TRUE",
        )
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id)
        .fetch_optional(&self.pool)
        .await?;
        if marked.is_some() {
            return Ok(true);
        }
        let affected = sqlx::query(
            "DELETE FROM automod_delivery_claims
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3
               AND mutation_started = FALSE AND counted = FALSE AND result_json IS NULL
               AND matched_filter IS NULL",
        )
        .bind(claim.token.expose())
        .bind(&claim.key.guild_id)
        .bind(&claim.key.message_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// Run only for a resolved enforcing match (including protected targets).
    /// Inserting the processed ID FIRST arbitrates concurrent retries before
    /// the counter is touched, unlike a SELECT-then-increment race.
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
        let mut tx = self.pool.begin().await?;
        let active: Option<(bool, bool, bool, bool)> = sqlx::query_as(
            "SELECT mutation_started, counted, result_json IS NOT NULL, released
             FROM automod_delivery_claims
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3 FOR UPDATE",
        )
        .bind(claim.token.expose())
        .bind(&subject.guild_id)
        .bind(&subject.message_id)
        .fetch_optional(&mut *tx)
        .await?;
        if active != Some((false, false, false, false)) {
            return Err(sqlx::Error::InvalidArgument(
                "violation requires an active unmutated claim".into(),
            ));
        }
        let violation = count_violation(&mut tx, subject, filter, at_iso).await?;
        sqlx::query(
            "UPDATE automod_delivery_claims SET counted = TRUE
             WHERE claim_token = $1 AND guild_id = $2 AND message_id = $3",
        )
        .bind(claim.token.expose())
        .bind(&subject.guild_id)
        .bind(&subject.message_id)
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
        let mut tx = self.pool.begin().await?;
        let violation = count_violation(&mut tx, subject, filter, at_iso).await?;
        tx.commit().await?;
        Ok(violation)
    }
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
