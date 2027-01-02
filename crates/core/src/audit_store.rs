//! Durable operational audit rows; no Discord client or runtime activation.
//!
//! `record` must succeed before downstream delivery. Every claim is an atomic
//! UPDATE RETURNING, and all owner writes lock the row before comparing token,
//! generation and the current lease: a lone conditional UPDATE evaluates the
//! lease before the row lock is granted, which lets an expired lease validate
//! pre-lock and mutate post-expiry behind an unchanged locker.
//! Prepared/accepted deliveries can only be reconciled, never blindly resent.
//! The downstream protocol lives in `audit_service`.

use sqlx::{postgres::PgRow, PgPool, Postgres, Row, Transaction};
use time::OffsetDateTime;

use crate::audit::{delivery_nonce, AuditChannel, AuditEvent, AuditKind};

/// Preflight-only failures park the row out of queue discovery for this long.
/// Retry scheduling, never a POST attempt count; a later preparation clears it.
pub const PREFLIGHT_DEFER_SECONDS: i64 = 60;

#[derive(Debug, thiserror::Error)]
pub enum AuditStoreError {
    #[error("audit store database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("invalid audit row: {0}")]
    Invalid(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    None,
    Pending,
    Delivering,
    Delivered,
    Quarantined,
}

impl DeliveryState {
    fn parse(value: &str) -> Result<Self, AuditStoreError> {
        match value {
            "none" => Ok(Self::None),
            "pending" => Ok(Self::Pending),
            "delivering" => Ok(Self::Delivering),
            "delivered" => Ok(Self::Delivered),
            "quarantined" => Ok(Self::Quarantined),
            _ => Err(AuditStoreError::Invalid("delivery state")),
        }
    }
}

/// Recovery never authorizes a POST, even if a bounded scan finds no marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryIntent {
    Send,
    Reconcile,
}

fn delivery_intent(search_before: Option<&str>, message_id: Option<&str>) -> DeliveryIntent {
    if search_before.is_some() || message_id.is_some() {
        DeliveryIntent::Reconcile
    } else {
        DeliveryIntent::Send
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAudit {
    pub event: AuditEvent,
    /// Immutable destination captured by the first insert; never rerouted.
    pub mirror_channel_id: Option<String>,
    pub state: DeliveryState,
    pub attempts: i32,
    pub attempted_at: Option<OffsetDateTime>,
    pub nonce: Option<String>,
    pub search_before: Option<String>,
    /// Deepest fully inspected recovery page; NULL starts at channel head.
    pub reconcile_before: Option<String>,
    pub mirror_message_id: Option<String>,
    pub accepted_at: Option<OffsetDateTime>,
    pub mirrored_at: Option<OffsetDateTime>,
    pub mirror_checked_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
}

/// Opaque ownership capability, constructed only by a successful store claim.
/// A cloned capability still belongs to the same attempt, not a new worker.
#[derive(Debug, Clone)]
pub struct AuditClaim {
    row: StoredAudit,
    token: crate::Secret<String>,
    generation: i64,
}

impl AuditClaim {
    pub fn row(&self) -> &StoredAudit {
        &self.row
    }

    pub fn intent(&self) -> DeliveryIntent {
        delivery_intent(
            self.row.search_before.as_deref(),
            self.row.mirror_message_id.as_deref(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareSend {
    Prepared,
    Halted,
    LostClaim,
}

/// Classifications are bounded constants, not Discord errors or free-form text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryFailure {
    /// Caller has authoritative evidence no message was accepted (e.g. 4xx).
    DefinitelyRejected,
    /// Timeout, disconnect, or any uncertainty about acceptance.
    UncertainAcceptance,
}

/// Result of spending a reconciliation scan budget under a live owner fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconcileBound {
    Yielded,
    Quarantined,
    LostClaim,
}

const RECONCILE_SCAN_BOUND: &str = "discord_reconcile_scan_bound";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuarantineReason {
    MarkerMissing,
    PermissionRevoked,
    EvidenceConflict,
    /// Two scans spent their budget without proving presence or absence.
    ScanBoundExceeded,
}

impl QuarantineReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::MarkerMissing => "discord_marker_missing",
            Self::PermissionRevoked => "mirror_channel_permission_revoked",
            Self::EvidenceConflict => "delivery_evidence_conflict",
            Self::ScanBoundExceeded => "discord_reconcile_scan_exhausted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryHalt {
    pub engaged_at: OffsetDateTime,
    pub engaged_by: String,
}

#[derive(Debug, Clone)]
pub struct AuditStore {
    pool: PgPool,
}

impl AuditStore {
    pub fn new(pool: &PgPool) -> Self {
        Self { pool: pool.clone() }
    }

    /// Atomically insert facts + pending delivery. Replays never merge or
    /// overwrite original facts, metadata, routing, or delivery identity.
    /// Metadata must come from the metadata-only classifiers, not raw payloads.
    pub async fn record(
        &self,
        event: &AuditEvent,
        mirror_channel_id: Option<&str>,
    ) -> Result<bool, AuditStoreError> {
        let metadata: serde_json::Value = serde_json::from_str(&event.metadata_json)
            .map_err(|_| AuditStoreError::Invalid("metadata JSON"))?;
        if !metadata.is_object() || event.channel != AuditChannel::for_kind(event.kind) {
            return Err(AuditStoreError::Invalid("metadata object or kind/channel"));
        }
        let mirror = mirror_channel_id.filter(|id| !id.is_empty());
        let nonce = mirror.map(|_| delivery_nonce(&event.entry_id));
        Ok(sqlx::query(
            "INSERT INTO operational_audit_log
             (entry_id, event_kind, guild_id, occurred_at, actor_id, target_id,
              source_channel_id, destination_channel_id, message_id, action,
              metadata_json, created_at, mirror_channel_id, delivery_state, delivery_nonce)
             VALUES ($1,$2,$3,$4::timestamptz,$5,$6,$7,$8,$9,$10,$11,clock_timestamp(),$12,$13,$14)
             ON CONFLICT (entry_id) DO NOTHING",
        )
        .bind(&event.entry_id)
        .bind(event.kind.as_str())
        .bind(&event.guild_id)
        .bind(&event.occurred_at)
        .bind(&event.actor_id)
        .bind(&event.target_id)
        .bind(&event.source_channel_id)
        .bind(&event.destination_channel_id)
        .bind(&event.message_id)
        .bind(&event.action)
        .bind(&event.metadata_json)
        .bind(mirror)
        .bind(if mirror.is_some() { "pending" } else { "none" })
        .bind(nonce)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1)
    }

    /// Record a batch of audit rows inside one transaction after taking the
    /// shared `member_erasure` lock and verifying `guard`. Returns whether each
    /// row was newly inserted.
    pub async fn record_batch_guarded(
        &self,
        rows: &[(&AuditEvent, Option<&str>)],
        guard: &crate::privacy::GatewayRecordGuard,
    ) -> Result<Vec<bool>, AuditStoreError> {
        let mut prepared = Vec::with_capacity(rows.len());
        for (event, mirror_channel_id) in rows {
            let metadata: serde_json::Value = serde_json::from_str(&event.metadata_json)
                .map_err(|_| AuditStoreError::Invalid("metadata JSON"))?;
            if !metadata.is_object() || event.channel != AuditChannel::for_kind(event.kind) {
                return Err(AuditStoreError::Invalid("metadata object or kind/channel"));
            }
            let mirror = mirror_channel_id.filter(|id| !id.is_empty());
            let nonce = mirror.map(|_| delivery_nonce(&event.entry_id));
            prepared.push((*event, mirror, nonce));
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        crate::privacy::hold_erasure_lock_in(&mut tx, &guard.guild_id).await?;
        if !crate::privacy::record_vouches_in(&mut tx, guard).await? {
            tx.rollback().await?;
            return Err(AuditStoreError::Db(crate::privacy::record_changed_error()));
        }
        let mut outcomes = Vec::with_capacity(prepared.len());
        for (event, mirror, nonce) in prepared {
            let inserted = sqlx::query(
                "INSERT INTO operational_audit_log
                 (entry_id, event_kind, guild_id, occurred_at, actor_id, target_id,
                  source_channel_id, destination_channel_id, message_id, action,
                  metadata_json, created_at, mirror_channel_id, delivery_state, delivery_nonce)
                 VALUES ($1,$2,$3,$4::timestamptz,$5,$6,$7,$8,$9,$10,$11,clock_timestamp(),$12,$13,$14)
                 ON CONFLICT (entry_id) DO NOTHING",
            )
            .bind(&event.entry_id)
            .bind(event.kind.as_str())
            .bind(&event.guild_id)
            .bind(&event.occurred_at)
            .bind(&event.actor_id)
            .bind(&event.target_id)
            .bind(&event.source_channel_id)
            .bind(&event.destination_channel_id)
            .bind(&event.message_id)
            .bind(&event.action)
            .bind(&event.metadata_json)
            .bind(mirror)
            .bind(if mirror.is_some() { "pending" } else { "none" })
            .bind(nonce)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            outcomes.push(inserted);
        }
        tx.commit().await?;
        Ok(outcomes)
    }

    pub async fn get(&self, entry_id: &str) -> Result<Option<StoredAudit>, AuditStoreError> {
        let row = sqlx::query(
            "SELECT *, to_char(occurred_at AT TIME ZONE 'UTC',
               'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS occurred_iso
             FROM operational_audit_log WHERE entry_id = $1",
        )
        .bind(entry_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| stored(&row)).transpose()
    }

    /// Bounded queue discovery, not ownership or send authorization. A switch
    /// engaged after discovery is observed again by each claim/prepare.
    /// Preflight-deferred rows stay hidden until their backoff expires; the
    /// backoff is retry scheduling, never a POST attempt count. Queue position
    /// ages: a row sorts by its yield time, or by creation when it never
    /// yielded, so a recovered retry keeps a fixed position ahead of every
    /// later arrival instead of being excluded while fresh rows are delivered
    /// around it. Yielding still deprioritizes a repeatedly failing row behind
    /// rows that arrived before the yield; attempts, boundaries and accepted
    /// evidence are never touched by position.
    pub async fn pending_ids(&self) -> Result<Vec<String>, AuditStoreError> {
        Ok(sqlx::query_scalar(
            "SELECT entry_id FROM operational_audit_log
             WHERE mirror_channel_id IS NOT NULL AND event_kind = ANY($1)
               AND (delivery_state = 'pending' OR (delivery_state = 'delivering'
                 AND delivery_lease_until <= clock_timestamp()))
               AND (delivery_deferred_until IS NULL
                 OR delivery_deferred_until <= clock_timestamp())
               AND NOT EXISTS (SELECT 1 FROM audit_kill_switch WHERE id = 1)
             ORDER BY COALESCE(delivery_yielded_at, created_at),
               delivery_attempted_at NULLS FIRST, created_at, entry_id LIMIT 25",
        )
        .bind(KINDS)
        .fetch_all(&self.pool)
        .await?)
    }

    /// UPDATE RETURNING returns only this winner's ownership. Lease expiry
    /// rotates both fences but retains every ambiguity/acceptance marker.
    /// The row lock is taken before the expiry predicate is evaluated, so a
    /// claimant blocked behind an unchanged locker cannot win on a stale read.
    /// A lock-free eligibility precheck rejects ineligible rows (missing,
    /// terminal, store-only, deferred, halted) before any lock is taken, so a
    /// doomed claim never waits on a row lock while holding the shared halt
    /// guard and delaying an exclusive halt writer. The conditional UPDATE
    /// below remains the authority; the precheck only skips doomed lock waits.
    pub async fn claim(&self, entry_id: &str) -> Result<Option<AuditClaim>, AuditStoreError> {
        let eligible: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM operational_audit_log
               WHERE entry_id = $1 AND mirror_channel_id IS NOT NULL AND event_kind = ANY($2)
                 AND (delivery_state = 'pending' OR (delivery_state = 'delivering'
                   AND delivery_lease_until <= clock_timestamp()))
                 AND (delivery_deferred_until IS NULL
                   OR delivery_deferred_until <= clock_timestamp())
                 AND NOT EXISTS (SELECT 1 FROM audit_kill_switch WHERE id = 1))",
        )
        .bind(entry_id)
        .bind(KINDS)
        .fetch_one(&self.pool)
        .await?;
        if !eligible {
            return Ok(None);
        }
        let mut tx = self.pool.begin().await?;
        lock_halt(&mut tx, false).await?;
        if !lock_row(&mut tx, entry_id).await? {
            return Ok(None);
        }
        let row = sqlx::query(
            "UPDATE operational_audit_log SET delivery_state = 'delivering',
               delivery_claim_token = gen_random_uuid()::text,
               delivery_generation = delivery_generation + 1,
               delivery_lease_until = clock_timestamp() + interval '5 minutes',
               delivery_nonce = COALESCE(delivery_nonce, $2),
               delivery_deferred_until = NULL
             WHERE entry_id = $1 AND mirror_channel_id IS NOT NULL AND event_kind = ANY($3)
               AND (delivery_state = 'pending' OR (delivery_state = 'delivering'
                 AND delivery_lease_until <= clock_timestamp()))
               AND (delivery_deferred_until IS NULL
                 OR delivery_deferred_until <= clock_timestamp())
               AND NOT EXISTS (SELECT 1 FROM audit_kill_switch WHERE id = 1)
             RETURNING *, to_char(occurred_at AT TIME ZONE 'UTC',
               'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS occurred_iso",
        )
        .bind(entry_id)
        .bind(delivery_nonce(entry_id))
        .bind(KINDS)
        .fetch_optional(&mut *tx)
        .await?;
        let claim = row
            .map(|row| -> Result<_, AuditStoreError> {
                Ok(AuditClaim {
                    row: stored(&row)?,
                    token: crate::Secret::new(row.try_get("delivery_claim_token")?),
                    generation: row.try_get("delivery_generation")?,
                })
            })
            .transpose()?;
        tx.commit().await?;
        Ok(claim)
    }

    /// Persist recovery boundary and count the attempt BEFORE any Discord POST.
    /// Repeated calls, expired owners, and recovery claims cannot prepare a send.
    /// A halted claim remains unattempted and may be released safely.
    pub async fn prepare_send(
        &self,
        claim: &AuditClaim,
        search_before: &str,
    ) -> Result<PrepareSend, AuditStoreError> {
        if !snowflake_cursor(search_before) {
            return Err(AuditStoreError::Invalid("search cursor"));
        }
        if claim.intent() != DeliveryIntent::Send {
            return Ok(PrepareSend::LostClaim);
        }
        let mut tx = self.pool.begin().await?;
        lock_halt(&mut tx, false).await?;
        let halted: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM audit_kill_switch WHERE id = 1)")
                .fetch_one(&mut *tx)
                .await?;
        if halted {
            tx.commit().await?;
            return Ok(PrepareSend::Halted);
        }
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_search_before = $4,
               delivery_attempts = delivery_attempts + 1,
               delivery_attempted_at = clock_timestamp(), delivery_last_error = NULL,
               delivery_lease_until = clock_timestamp() + interval '5 minutes'
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NULL AND mirror_message_id IS NULL",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(search_before)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(if updated {
            PrepareSend::Prepared
        } else {
            PrepareSend::LostClaim
        })
    }

    /// Final authorization after transport pacing. Renew only the still-live
    /// prepared sender, without counting another attempt. The shared halt lock
    /// prevents a toggle while waiting for/evaluating the owner row fence.
    pub async fn check_prepared_send(
        &self,
        claim: &AuditClaim,
    ) -> Result<PrepareSend, AuditStoreError> {
        if claim.intent() != DeliveryIntent::Send {
            return Ok(PrepareSend::LostClaim);
        }
        let mut tx = self.pool.begin().await?;
        lock_halt(&mut tx, false).await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let halted: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM audit_kill_switch WHERE id = 1)")
                .fetch_one(&mut *tx)
                .await?;
        if halted {
            tx.commit().await?;
            return Ok(PrepareSend::Halted);
        }
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_lease_until = clock_timestamp() + interval '5 minutes'
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NOT NULL AND mirror_message_id IS NULL",
        ).bind(&claim.row.event.entry_id).bind(claim.token.expose()).bind(claim.generation)
            .execute(&mut *tx).await?.rows_affected() == 1;
        tx.commit().await?;
        Ok(if updated {
            PrepareSend::Prepared
        } else {
            PrepareSend::LostClaim
        })
    }

    /// Record the ID returned by Discord, or verified through marker recovery,
    /// separately from completion. First evidence wins; conflicting/repeated
    /// acknowledgements cannot replace it. Halt does not discard acceptance.
    pub async fn note_accepted(
        &self,
        claim: &AuditClaim,
        message_id: &str,
    ) -> Result<bool, AuditStoreError> {
        if !snowflake_id(message_id) {
            return Err(AuditStoreError::Invalid("accepted message ID"));
        }
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET mirror_message_id = $4,
               delivery_accepted_at = clock_timestamp(), delivery_last_error = NULL
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NOT NULL AND mirror_message_id IS NULL",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(message_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(updated)
    }

    /// Complete only persisted acceptance. Recovery can finish an earlier
    /// accepted ID after restart. Delivered rows are terminal and immutable.
    pub async fn complete(&self, claim: &AuditClaim) -> Result<bool, AuditStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_state = 'delivered',
               mirrored_at = clock_timestamp(), delivery_last_error = NULL,
               delivery_claim_token = NULL, delivery_lease_until = NULL
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND mirror_message_id IS NOT NULL AND delivery_accepted_at IS NOT NULL",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(updated)
    }

    /// Release only a claim for which no send was prepared. Safe for a halt
    /// that arrived before preparation; never clears earlier ambiguous
    /// acceptance evidence. A preflight failure that should rotate the queue
    /// uses `defer_preflight` instead so the row does not keep its priority.
    /// A halt-driven release marks the same fairness yield, fixing the row's
    /// queue position at release time so it ages behind older rows but ahead
    /// of later arrivals instead of keeping its position indefinitely.
    pub async fn release_unattempted(&self, claim: &AuditClaim) -> Result<bool, AuditStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_state = 'pending',
               delivery_claim_token = NULL, delivery_lease_until = NULL,
               delivery_yielded_at = clock_timestamp()
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NULL AND mirror_message_id IS NULL",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(updated)
    }

    /// Park a preflight-failed claim out of queue discovery for
    /// `PREFLIGHT_DEFER_SECONDS` without counting a POST attempt. The next
    /// claim clears the deferral. Use this when mirror preflight (permissions,
    /// history read, halt observed before preparation) fails for a reason tied
    /// to the destination rather than the row: the bounded queue then rotates
    /// to healthy rows instead of returning the same failing batch every tick.
    /// Yielding also stamps the fairness cursor, fixing the row's queue
    /// position at deferral time; once the backoff expires the row ages
    /// alongside older rows instead of being excluded by later arrivals.
    pub async fn defer_preflight(&self, claim: &AuditClaim) -> Result<bool, AuditStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_state = 'pending',
               delivery_claim_token = NULL, delivery_lease_until = NULL,
               delivery_deferred_until =
                 clock_timestamp() + ($4::double precision * interval '1 second'),
               delivery_yielded_at = clock_timestamp()
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NULL AND mirror_message_id IS NULL",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(PREFLIGHT_DEFER_SECONDS)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(updated)
    }

    /// Only an authoritative non-acceptance permits another send. Uncertainty
    /// preserves the boundary so the next claim is reconciliation-only.
    /// Neither classification can clear an already accepted message ID. Both
    /// stamp the fairness yield, fixing the row's queue position at release
    /// time so aged retries sort ahead of later arrivals; attempts, boundary
    /// and accepted evidence are preserved untouched.
    pub async fn fail_attempt(
        &self,
        claim: &AuditClaim,
        failure: DeliveryFailure,
    ) -> Result<bool, AuditStoreError> {
        let definite = failure == DeliveryFailure::DefinitelyRejected;
        if definite && claim.intent() != DeliveryIntent::Send {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_state = 'pending',
               delivery_claim_token = NULL, delivery_lease_until = NULL,
               delivery_last_error = CASE
                 WHEN NOT $5 AND delivery_last_error = $6 THEN delivery_last_error ELSE $4 END,
               delivery_yielded_at = clock_timestamp(),
               delivery_search_before = CASE WHEN $5 THEN NULL ELSE delivery_search_before END
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NOT NULL AND mirror_message_id IS NULL",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(if definite {
            "discord_send_rejected"
        } else {
            "discord_post_ambiguous"
        })
        .bind(definite)
        .bind(RECONCILE_SCAN_BOUND)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(updated)
    }

    /// Checkpoint fully inspected history and release ownership atomically.
    /// Strictly older progress resets the consecutive no-progress budget;
    /// two bounds without progress quarantine, never authorize another POST.
    /// The locked row, not the claim snapshot, owns the cursor and evidence.
    pub(crate) async fn bound_reconcile_scan(
        &self,
        claim: &AuditClaim,
        inspected_before: Option<&str>,
    ) -> Result<ReconcileBound, AuditStoreError> {
        if claim.intent() != DeliveryIntent::Reconcile {
            return Ok(ReconcileBound::LostClaim);
        }
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let current = sqlx::query(
            "SELECT delivery_reconcile_before, delivery_search_before
             FROM operational_audit_log
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NOT NULL AND mirror_message_id IS NULL",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            return Ok(ReconcileBound::LostClaim);
        };
        let saved: Option<String> = current.try_get("delivery_reconcile_before")?;
        let boundary: String = current.try_get("delivery_search_before")?;
        let progressed = if let Some(floor) = inspected_before {
            crate::audit_mirror::validate_history_page(&[], Some(floor), 1)
                .map_err(|_| AuditStoreError::Invalid("reconcile cursor"))?;
            if !crate::audit_mirror::snowflake_at_or_after(floor, &boundary)
                || saved
                    .as_deref()
                    .is_some_and(|saved| !crate::audit_mirror::snowflake_at_or_after(saved, floor))
            {
                return Err(AuditStoreError::Invalid("reconcile cursor direction"));
            }
            saved
                .as_deref()
                .is_none_or(|saved| !crate::audit_mirror::snowflake_at_or_after(floor, saved))
        } else {
            false
        };
        let state: Option<String> = sqlx::query_scalar(
            "UPDATE operational_audit_log SET
               delivery_state = CASE WHEN NOT $7 AND delivery_last_error = $4
                 THEN 'quarantined' ELSE 'pending' END,
               delivery_last_error = CASE WHEN $7 THEN 'discord_post_ambiguous'
                 WHEN delivery_last_error = $4 THEN $5 ELSE $4 END,
               delivery_reconcile_before = CASE WHEN $7 THEN $6 ELSE delivery_reconcile_before END,
               delivery_claim_token = NULL, delivery_lease_until = NULL,
               delivery_yielded_at = clock_timestamp()
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND delivery_search_before IS NOT NULL AND mirror_message_id IS NULL
             RETURNING delivery_state",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(RECONCILE_SCAN_BOUND)
        .bind(QuarantineReason::ScanBoundExceeded.as_str())
        .bind(inspected_before)
        .bind(progressed)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        match state.as_deref() {
            Some("pending") => Ok(ReconcileBound::Yielded),
            Some("quarantined") => Ok(ReconcileBound::Quarantined),
            None => Ok(ReconcileBound::LostClaim),
            _ => Err(AuditStoreError::Invalid("bounded scan state")),
        }
    }

    /// Renew an active owner only; expiration cannot be undone by a stale
    /// worker. Recovery stops scanning once acceptance is recorded; it may
    /// complete that evidence, but must not renew it to keep reading or POST.
    pub async fn renew(&self, claim: &AuditClaim) -> Result<bool, AuditStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_lease_until = clock_timestamp() + interval '5 minutes'
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()
               AND ($4 OR mirror_message_id IS NULL)",
        ).bind(&claim.row.event.entry_id).bind(claim.token.expose()).bind(claim.generation)
            .bind(claim.intent() == DeliveryIntent::Send)
            .execute(&mut *tx).await?.rows_affected() == 1;
        tx.commit().await?;
        Ok(updated)
    }

    pub async fn quarantine(
        &self,
        claim: &AuditClaim,
        reason: QuarantineReason,
    ) -> Result<bool, AuditStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.row.event.entry_id).await?;
        let updated = sqlx::query(
            "UPDATE operational_audit_log SET delivery_state = 'quarantined',
               delivery_last_error = $4, delivery_claim_token = NULL, delivery_lease_until = NULL
             WHERE entry_id = $1 AND delivery_claim_token = $2 AND delivery_generation = $3
               AND delivery_state = 'delivering' AND delivery_lease_until > clock_timestamp()",
        )
        .bind(&claim.row.event.entry_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(reason.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(updated)
    }

    /// Return errors unchanged. The pure core models legacy switch-read
    /// fail-open; it must not convert a failed audit write into send permission.
    pub async fn delivery_halt(&self) -> Result<Option<DeliveryHalt>, AuditStoreError> {
        let row = sqlx::query("SELECT engaged_at, engaged_by FROM audit_kill_switch WHERE id = 1")
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| {
            Ok(DeliveryHalt {
                engaged_at: r.try_get("engaged_at")?,
                engaged_by: r.try_get("engaged_by")?,
            })
        })
        .transpose()
    }

    pub async fn engage_halt(&self, engaged_by: &str) -> Result<bool, AuditStoreError> {
        if !snowflake_id(engaged_by) {
            return Err(AuditStoreError::Invalid("halt actor ID"));
        }
        let mut tx = self.pool.begin().await?;
        lock_halt(&mut tx, true).await?;
        let inserted = sqlx::query(
            "INSERT INTO audit_kill_switch (id, engaged_at, engaged_by)
             VALUES (1,clock_timestamp(),$1) ON CONFLICT (id) DO NOTHING",
        )
        .bind(engaged_by)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(inserted)
    }

    pub async fn disengage_halt(&self) -> Result<bool, AuditStoreError> {
        let mut tx = self.pool.begin().await?;
        lock_halt(&mut tx, true).await?;
        let removed = sqlx::query("DELETE FROM audit_kill_switch WHERE id = 1")
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(removed)
    }
}

// A lone conditional owner UPDATE evaluates its snapshot predicates (notably
// the lease comparison) before contending for the row lock. A worker blocked
// behind a locker that commits without changing the tuple would then mutate
// a lease that expired while it waited. Every owner mutation takes this row
// lock first, so token, generation, state and the current lease are always
// evaluated against the row version current at mutation time. Lock order is
// always halt-advisory first, then this row lock, so concurrent owners and
// halt writers cannot deadlock. Returns false when the row does not exist.
// Source: https://www.postgresql.org/docs/current/explicit-locking.html
async fn lock_row(tx: &mut Transaction<'_, Postgres>, entry_id: &str) -> Result<bool, sqlx::Error> {
    Ok(
        sqlx::query("SELECT 1 FROM operational_audit_log WHERE entry_id = $1 FOR UPDATE")
            .bind(entry_id)
            .fetch_optional(&mut **tx)
            .await?
            .is_some(),
    )
}

async fn lock_halt(tx: &mut Transaction<'_, Postgres>, write: bool) -> Result<(), sqlx::Error> {
    let query = if write {
        "SELECT pg_advisory_xact_lock(hashtextextended('two-bot-next:audit-delivery-halt', 0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('two-bot-next:audit-delivery-halt', 0))"
    };
    sqlx::query(query).execute(&mut **tx).await?;
    Ok(())
}

const KINDS: &[&str] = &[
    "message_edit",
    "message_delete",
    "member_update",
    "voice_join",
    "voice_leave",
    "voice_move",
    "moderation_action",
];

fn stored(row: &PgRow) -> Result<StoredAudit, AuditStoreError> {
    let kind = match row.try_get::<&str, _>("event_kind")? {
        "message_edit" => AuditKind::MessageEdit,
        "message_delete" => AuditKind::MessageDelete,
        "member_update" => AuditKind::MemberUpdate,
        "voice_join" => AuditKind::VoiceJoin,
        "voice_leave" => AuditKind::VoiceLeave,
        "voice_move" => AuditKind::VoiceMove,
        "moderation_action" => AuditKind::ModerationAction,
        _ => return Err(AuditStoreError::Invalid("operational kind")),
    };
    Ok(StoredAudit {
        event: AuditEvent {
            entry_id: row.try_get("entry_id")?,
            kind,
            channel: AuditChannel::for_kind(kind),
            guild_id: row.try_get("guild_id")?,
            occurred_at: row.try_get("occurred_iso")?,
            actor_id: row.try_get("actor_id")?,
            target_id: row.try_get("target_id")?,
            source_channel_id: row.try_get("source_channel_id")?,
            destination_channel_id: row.try_get("destination_channel_id")?,
            message_id: row.try_get("message_id")?,
            action: row.try_get("action")?,
            metadata_json: row.try_get("metadata_json")?,
        },
        mirror_channel_id: row.try_get("mirror_channel_id")?,
        state: DeliveryState::parse(row.try_get("delivery_state")?)?,
        attempts: row.try_get("delivery_attempts")?,
        attempted_at: row.try_get("delivery_attempted_at")?,
        nonce: row.try_get("delivery_nonce")?,
        search_before: row.try_get("delivery_search_before")?,
        reconcile_before: row.try_get("delivery_reconcile_before")?,
        mirror_message_id: row.try_get("mirror_message_id")?,
        accepted_at: row.try_get("delivery_accepted_at")?,
        mirrored_at: row.try_get("mirrored_at")?,
        mirror_checked_at: row.try_get("mirror_checked_at")?,
        last_error: row.try_get("delivery_last_error")?,
    })
}

fn snowflake_cursor(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit())
}

fn snowflake_id(value: &str) -> bool {
    snowflake_cursor(value) && value.bytes().any(|b| b != b'0')
}

#[cfg(test)]
#[path = "audit_cursor_checkpoint_acceptance.rs"]
mod cursor_checkpoint_acceptance;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_audit_claim_capability() {
        let claim = AuditClaim {
            row: StoredAudit {
                event: AuditEvent::new(
                    "fixture-entry".into(),
                    crate::audit::AuditKind::MessageDelete,
                    "1".into(),
                    "2026-09-30T00:00:00Z".into(),
                ),
                mirror_channel_id: None,
                state: DeliveryState::Delivering,
                attempts: 1,
                attempted_at: None,
                nonce: None,
                search_before: None,
                reconcile_before: None,
                mirror_message_id: None,
                accepted_at: None,
                mirrored_at: None,
                mirror_checked_at: None,
                last_error: None,
            },
            token: crate::Secret::new("fixture-audit-ownership-capability".to_owned()),
            generation: 1,
        };
        for output in [format!("{claim:?}"), format!("{claim:#?}")] {
            assert!(!output.contains("fixture-audit-ownership-capability"));
            assert!(output.contains("[REDACTED]"));
        }
    }

    #[test]
    fn any_recovery_evidence_forbids_a_send() {
        assert_eq!(delivery_intent(None, None), DeliveryIntent::Send);
        for (cursor, message) in [
            (Some("0"), None),
            (None, Some("12")),
            (Some("1"), Some("2")),
        ] {
            assert_eq!(delivery_intent(cursor, message), DeliveryIntent::Reconcile);
        }
    }
}
