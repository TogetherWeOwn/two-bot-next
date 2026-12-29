//! Fenced self-role event leases and shared exclusive-panel lanes.
//!
//! Ports legacy `src/store/selfRoleStore.ts` at d5d11793. Lease time comes from
//! PostgreSQL's wall clock after acquiring the connection and relevant locks.
//! Callers must force-fetch member state after acquiring a lane. Recovery reuses persisted
//! intent, not a recalculated button toggle. A panel claim is keyed by
//! guild/member/panel, not event, so distinct events serialize across workers.
//!
//! This is storage fencing, not a guarantee that an in-flight Discord request
//! cannot outlive a lease. The executor must check/renew before and after REST
//! calls and reconcile ambiguous mutations to the committed target.
//!
//! Transactions reborrow the connection as documented by sqlx 0.9:
//! <https://docs.rs/sqlx/0.9.0/sqlx/struct.Transaction.html>
//! Unique-index arbitration uses PostgreSQL ON CONFLICT:
//! <https://www.postgresql.org/docs/current/sql-insert.html#SQL-ON-CONFLICT>

use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Arc,
};

use sqlx::{Connection, PgConnection, PgPool};
use time::{Duration, OffsetDateTime};
use two_bot_core::self_roles::{
    event_order_from_snowflake, self_role_renew_after_ms, PanelMode, RoleOperation, SettledOutcome,
    SELF_ROLE_CLAIM_LEASE_MS,
};
use two_bot_core::Secret;

/// Observed (added/removed) and unresolved fields describe the latest snapshot.
/// Attempted/compensated fields are cumulative historical evidence: checkpoint
/// and settlement atomically retain prior IDs even across lease recovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditEffects {
    pub added_role_ids: Vec<String>,
    pub removed_role_ids: Vec<String>,
    pub attempted_added_role_ids: Vec<String>,
    pub attempted_removed_role_ids: Vec<String>,
    pub compensated_added_role_ids: Vec<String>,
    pub compensated_removed_role_ids: Vec<String>,
    pub unresolved_added_role_ids: Vec<String>,
    pub unresolved_removed_role_ids: Vec<String>,
}

impl AuditEffects {
    fn decoded(fields: &[String]) -> Result<Self, serde_json::Error> {
        Ok(Self {
            added_role_ids: serde_json::from_str(&fields[0])?,
            removed_role_ids: serde_json::from_str(&fields[1])?,
            attempted_added_role_ids: serde_json::from_str(&fields[2])?,
            attempted_removed_role_ids: serde_json::from_str(&fields[3])?,
            compensated_added_role_ids: serde_json::from_str(&fields[4])?,
            compensated_removed_role_ids: serde_json::from_str(&fields[5])?,
            unresolved_added_role_ids: serde_json::from_str(&fields[6])?,
            unresolved_removed_role_ids: serde_json::from_str(&fields[7])?,
        })
    }

    fn encoded(&self) -> [String; 8] {
        [
            &self.added_role_ids,
            &self.removed_role_ids,
            &self.attempted_added_role_ids,
            &self.attempted_removed_role_ids,
            &self.compensated_added_role_ids,
            &self.compensated_removed_role_ids,
            &self.unresolved_added_role_ids,
            &self.unresolved_removed_role_ids,
        ]
        .map(ids_json)
    }
}

/// Input for claim and settlement. Claim always persists `processing`;
/// settlement uses the typed final outcome and preserves the original intent.
#[derive(Debug, Clone)]
pub struct SelfRoleAudit {
    pub event_id: String,
    pub event_order: Option<String>,
    pub guild_id: String,
    pub panel_id: String,
    pub member_id: String,
    pub source_id: String,
    pub option_key: Option<String>,
    pub role_id: Option<String>,
    pub source: PanelMode,
    pub operation: RoleOperation,
    pub outcome: SettledOutcome,
    pub code: Option<String>,
    pub reason: Option<String>,
    pub effects: AuditEffects,
    pub desired_role_ids: Vec<String>,
    pub pre_mutation_role_ids: Vec<String>,
}

/// Discovery metadata only: this carries no lease or mutation authority.
/// Processing recovery or terminal evidence acquisition must recheck state/expiry
/// and load immutable intent/effects under the lock, never from this hint.
#[derive(Debug, Clone)]
pub struct RecoverableAudit {
    pub event_id: String,
    pub event_order: Option<String>,
    pub guild_id: String,
    pub panel_id: String,
    pub member_id: String,
    pub source_id: String,
    pub option_key: Option<String>,
    pub role_id: Option<String>,
    pub source: PanelMode,
    pub operation: RoleOperation,
}

type DiscoveryRow = (
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

impl RecoverableAudit {
    fn decoded(row: DiscoveryRow, source: PanelMode) -> Result<Self, StoreError> {
        Ok(Self {
            event_id: row.0,
            event_order: row.1,
            guild_id: row.2,
            panel_id: row.3,
            member_id: row.4,
            source_id: row.5,
            option_key: row.6,
            role_id: row.7,
            source,
            operation: match row.8.as_str() {
                "add" => RoleOperation::Add,
                "remove" => RoleOperation::Remove,
                "replace" => RoleOperation::Replace,
                _ => return Err(StoreError::InvalidAudit),
            },
        })
    }
}

/// Opaque fencing identity plus original intent returned by recovery.
///
/// The fencing token authorizes SQL fencing comparisons but must never reach
/// diagnostics; as a [`Secret`] it redacts under derived `Debug`.
#[derive(Debug, Clone)]
pub struct EventClaim {
    pub event_id: String,
    pub token: Secret<String>,
    pub generation: i32,
    pub recovered: bool,
    /// A queued observation must never turn into a live mutation on restart.
    pub dry_run: bool,
    /// False only for admission before the authoritative REST snapshot. Once
    /// initialized, even an empty desired/pre-mutation set is immutable.
    pub intent_initialized: bool,
    /// Monotonic rollback phase. Recovery must never retry the original target
    /// after a failed exchange has committed the decision to compensate.
    pub compensating: bool,
    /// An interrupted exchange may still apply remotely. Never clear on reads.
    pub exchange_pending: bool,
    /// Persisted effect snapshot at acquisition; attempts/compensations remain
    /// cumulative in storage while observed/unresolved fields are replaceable.
    pub effects: AuditEffects,
    pub desired_role_ids: Vec<String>,
    pub pre_mutation_role_ids: Vec<String>,
    pub renew_after_ms: u64,
}

/// A single paced send's immutable identity. This capability can only record a
/// definitive receipt for that send, even after ownership transfers. It cannot
/// renew claims, overwrite aggregate effects, settle an audit or publish a target.
#[derive(Debug, Clone)]
pub struct ExchangeTicket {
    exchange_id: String,
    event_id: String,
    origin_generation: i32,
    receipt_token: Secret<String>,
}

/// Facts known by the sender, not inferred from a later snapshot or a timer.
/// Received 5xx records response provenance, not proof of a rejected mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeReceipt {
    NoSend,
    Response { status: u16 },
}

/// Current-owner aggregate evidence, not authorization to retry or settle.
/// Conservative incorporation never clears uncertainty. Explicit retirement can
/// clear completed ticket contributions but never legacy or other pending work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptEvidence {
    pub effects: AuditEffects,
    pub exchange_pending: bool,
}

/// Each attempt gets a distinct ticket, including repeated same-role/direction
/// sends. Role ID and direction cannot be changed by receipt completion.
#[derive(Debug, Clone)]
pub struct ExchangeIntent {
    pub role_id: String,
    pub adding: bool,
    pub compensating: bool,
}

/// A fresh terminal-evidence fence, not a processing event or REST authority.
/// Acquisition rotates the former worker's token/generation without resurrecting
/// its rejected outcome. Unknown exchanges remain unknown across that transfer.
#[derive(Debug, Clone)]
pub struct SupersededClaim {
    event: EventClaim,
    audit: SelfRoleAudit,
}

impl SupersededClaim {
    #[must_use]
    pub fn audit(&self) -> &SelfRoleAudit {
        &self.audit
    }

    #[must_use]
    pub fn generation(&self) -> i32 {
        self.event.generation
    }

    #[must_use]
    pub fn renew_after_ms(&self) -> u64 {
        self.event.renew_after_ms
    }

    #[must_use]
    pub fn intent_initialized(&self) -> bool {
        self.event.intent_initialized
    }

    #[must_use]
    pub fn exchange_pending(&self) -> bool {
        self.event.exchange_pending
    }

    fn preserve_unknown(&self, effects: &AuditEffects) -> AuditEffects {
        let mut effects = effects.clone();
        if self.exchange_pending() {
            for (current, inherited) in [
                (
                    &mut effects.unresolved_added_role_ids,
                    &self.event.effects.unresolved_added_role_ids,
                ),
                (
                    &mut effects.unresolved_removed_role_ids,
                    &self.event.effects.unresolved_removed_role_ids,
                ),
            ] {
                current.extend(inherited.iter().cloned());
                current.sort();
                current.dedup();
            }
        }
        effects
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelKey {
    pub guild_id: String,
    pub member_id: String,
    pub panel_id: String,
}

/// Null option with `committed=true` means committed empty selection; null
/// with `committed=false` means an uninitialized lane that must not be repaired.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PanelTarget {
    pub latest_event_id: Option<String>,
    pub latest_event_order: Option<String>,
    pub option_key: Option<String>,
    pub committed: bool,
}

/// The fencing token is a [`Secret`]: redacted under derived `Debug`, and
/// exposed only at the SQL fencing comparisons that need the raw value.
#[derive(Debug, Clone)]
pub struct PanelClaim {
    pub key: PanelKey,
    pub token: Secret<String>,
    pub generation: i32,
    pub target: PanelTarget,
    pub renew_after_ms: u64,
    maintenance: bool,
}

impl PanelClaim {
    /// Synthetic claim for offline renewal tests against an already-closed pool.
    /// This fixture does not acquire a database lease or confer ownership.
    #[doc(hidden)]
    #[must_use]
    pub fn offline_fixture(renew_after_ms: u64) -> Self {
        Self {
            key: PanelKey {
                guild_id: "keeper-offline-guild".to_owned(),
                member_id: "keeper-offline-member".to_owned(),
                panel_id: "keeper-offline-panel".to_owned(),
            },
            token: Secret::new("keeper-offline-panel-sentinel".to_owned()),
            generation: 1,
            target: PanelTarget::default(),
            renew_after_ms,
            maintenance: false,
        }
    }
}

/// A superseded event has no ownership; do not confuse it with a claim.
#[derive(Debug, Clone)]
pub enum PanelClaimResult {
    Acquired(PanelClaim),
    Busy,
    Superseded(PanelTarget),
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("invalid persisted self-role intent: {0}")]
    Intent(#[from] serde_json::Error),
    #[error("self-role catalogue changed before admission")]
    CatalogueChanged,
    #[error("self-role event claim is stale or belongs to another event")]
    StaleClaim,
    #[error("self-role event and panel claim scopes differ")]
    WrongPanel,
    #[error("self-role remote exchange is still unresolved")]
    PendingExchange,
    #[error("lease duration must be positive and expiry must be representable")]
    InvalidLease,
    #[error("claim generation exhausted")]
    GenerationExhausted,
    #[error("invalid persisted self-role audit metadata")]
    InvalidAudit,
    #[error("self-role acknowledgement refused: {0}")]
    AcknowledgementRefused(String),
}

#[derive(Debug, Clone)]
pub struct SelfRoleStore {
    pool: PgPool,
    lease_ms: u64,
    test_clock_ms: Option<Arc<AtomicI64>>,
}

/// Acknowledgement caps from the bounded durable acknowledgement decision:
/// 500 unresolved ticket rows per guild, 50 per member, 20 per event, and
/// 512 bytes per row. [`SelfRoleStore::journal_role_exchange`] refuses the
/// insert that would exceed a cap before writing anything. Best-effort under
/// concurrent cross-event journals (only same-event journals serialize on the
/// event lock); terminal repair journals bypass enforcement deliberately so
/// backpressure never blocks recovery.
const ACK_MAX_UNRESOLVED_PER_GUILD: u32 = 500;
const ACK_MAX_UNRESOLVED_PER_MEMBER: u32 = 50;
const ACK_MAX_UNRESOLVED_PER_EVENT: u32 = 20;
const ACK_MAX_ROW_BYTES: usize = 512;
/// Fixed per-row storage above the variable event/role identifiers: tuple
/// header, null bitmap, the two uuid-text identity columns, disposition,
/// flags and timestamps sum to roughly 130-150 B, so 160 B of fixed cost
/// plus the two identifiers estimates the inserted row conservatively while
/// leaving headroom under the 512 B bound.
const ACK_ROW_FIXED_BYTES: usize = 160;

/// Ambiguous send outcomes persisted in `outcome_class` (migration 0449):
/// a journaled send with no received response, a received-but-not-definite
/// response status, and a bounded retry loop that gave up. Definite outcomes
/// keep the column NULL. Matches the migration CHECK set exactly.
const OUTCOME_TIMEOUT_NO_RESPONSE: &str = "timeout_no_response";
const OUTCOME_RESPONSE_AMBIGUOUS: &str = "response_ambiguous";
const OUTCOME_LOOP_EXHAUSTION: &str = "loop_exhaustion";
/// Settlement decisions persisted in `settled_as`: a replacement ticket took
/// over, or the send aged out unresolved. Matches the migration CHECK set.
const SETTLED_SUPERSEDED: &str = "superseded_settled";
const SETTLED_EXPIRED_UNKNOWN: &str = "expired_unknown";

/// Postgres `undefined_column`: the build was deployed ahead of migration
/// 0449. Settlement writers degrade to the pre-acknowledgement behavior
/// (receipts still land, settlement stays invisible) instead of failing;
/// the columns activate on their own once the migration lands.
const UNDEFINED_COLUMN: &str = "42703";

fn is_undefined_column(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(db) if db.code().as_deref() == Some(UNDEFINED_COLUMN)
    )
}

/// One loud warning per process: every later settlement write takes the
/// same degraded path until migration 0449 lands.
static ACK_LEGACY_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_ack_legacy_lane() {
    if !ACK_LEGACY_WARNED.swap(true, Ordering::SeqCst) {
        tracing::warn!(
            "self_role_exchanges lacks acknowledgement columns; \
             settlement degraded until migration 0449 lands"
        );
    }
}

impl SelfRoleStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            lease_ms: SELF_ROLE_CLAIM_LEASE_MS,
            test_clock_ms: None,
        }
    }

    pub fn with_lease(pool: PgPool, lease_ms: u64) -> Result<Self, StoreError> {
        if lease_ms == 0 || lease_ms > i64::MAX as u64 {
            return Err(StoreError::InvalidLease);
        }
        Ok(Self {
            pool,
            lease_ms,
            test_clock_ms: None,
        })
    }

    /// Explicit deterministic fixture clock, in Unix milliseconds. Never use
    /// this constructor for a runtime store; `new`/`with_lease` use database time.
    #[doc(hidden)]
    pub fn with_test_clock(
        pool: PgPool,
        lease_ms: u64,
        clock_ms: Arc<AtomicI64>,
    ) -> Result<Self, StoreError> {
        let mut store = Self::with_lease(pool, lease_ms)?;
        store.test_clock_ms = Some(clock_ms);
        Ok(store)
    }

    async fn now(&self, conn: &mut PgConnection) -> Result<OffsetDateTime, StoreError> {
        if let Some(clock) = &self.test_clock_ms {
            return OffsetDateTime::from_unix_timestamp_nanos(
                i128::from(clock.load(Ordering::SeqCst)) * 1_000_000,
            )
            .map_err(|_| StoreError::InvalidLease);
        }
        // NOT now()/CURRENT_TIMESTAMP/statement_timestamp(): those predate waits.
        let (now,): (OffsetDateTime,) = sqlx::query_as("SELECT clock_timestamp()")
            .fetch_one(conn)
            .await?;
        Ok(now)
    }

    fn expiry(&self, now: OffsetDateTime) -> Result<OffsetDateTime, StoreError> {
        now.checked_add(Duration::milliseconds(self.lease_ms as i64))
            .ok_or(StoreError::InvalidLease)
    }

    /// Superseded multi-choice reactions have no panel repair lane. Fold late
    /// receipts under the audit lock without reclaiming the obsolete intent.
    pub async fn retire_superseded_reactions(
        &self,
        guild_id: &str,
        panel_id: &str,
        limit: usize,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        let rows: Vec<(String, i32)> = sqlx::query_as(
            "SELECT event_id,claim_generation FROM self_role_audit a
             WHERE guild_id=$1 AND panel_id=$2 AND outcome='rejected'
             AND code='superseded_by_later_reaction'
             AND EXISTS (SELECT FROM self_role_exchanges e WHERE e.event_id=a.event_id
                         AND e.disposition <> 'pending' AND e.retired_at IS NULL)
             ORDER BY event_id LIMIT $3 FOR UPDATE SKIP LOCKED",
        )
        .bind(guild_id)
        .bind(panel_id)
        .bind(limit.min(32) as i64)
        .fetch_all(&mut *tx)
        .await?;
        for (event_id, generation) in rows {
            lock_exchange_receipts(&mut tx, &event_id).await?;
            let now = self.now(&mut tx).await?;
            retire_exchange_evidence(&mut tx, &event_id, generation, now).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Bounded, configured-source discovery. The result is a hint, never a claim;
    /// concurrent sweepers still arbitrate through `claim_pending_audit`.
    /// Recover gateway reactions in delivery order even when an earlier lease expired later.
    pub async fn recoverable_audits(
        &self,
        guild_id: &str,
        panel_id: &str,
        source_id: &str,
        source: PanelMode,
        limit: usize,
    ) -> Result<Vec<RecoverableAudit>, StoreError> {
        if limit == 0 {
            return Ok(vec![]);
        }
        let mut conn = self.pool.acquire().await?;
        let now = self.now(&mut conn).await?;
        let rows: Vec<DiscoveryRow> = sqlx::query_as(
            "SELECT event_id,event_order,guild_id,panel_id,member_id,source_id,
             option_key,role_id,operation FROM self_role_audit
             WHERE outcome='processing' AND guild_id=$1 AND panel_id=$2
             AND source_id=$3 AND source=$4 AND processing_expires_at <= $5
             AND (event_id NOT LIKE 'reaction:gateway:%' OR NOT EXISTS (
                 SELECT 1 FROM self_role_audit prior
                 WHERE prior.guild_id=$1 AND prior.member_id=self_role_audit.member_id
                 AND prior.outcome='processing' AND prior.event_id LIKE 'reaction:gateway:%'
                 AND prior.event_order COLLATE \"C\" < self_role_audit.event_order COLLATE \"C\"
                 AND prior.processing_expires_at > $5
                 AND NOT (prior.exchange_pending AND prior.claim_token IS NULL)
                 AND (prior.role_id=self_role_audit.role_id OR
                      (self_role_audit.code='queued_exclusive' AND prior.panel_id=$2))))
             ORDER BY CASE WHEN event_id LIKE 'reaction:gateway:%' AND NOT exchange_pending
                           THEN event_order END COLLATE \"C\",
                      processing_expires_at,event_id COLLATE \"C\" LIMIT $6",
        )
        .bind(guild_id)
        .bind(panel_id)
        .bind(source_id)
        .bind(source.as_str())
        .bind(now)
        .bind(limit.min(32) as i64)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|row| RecoverableAudit::decoded(row, source))
            .collect()
    }

    /// Configured-source terminal discovery, separate from processing admission.
    /// Historical attempts remain eligible until a fenced repair receipt; unknown
    /// sends stay eligible even if an authoritative snapshot appears restored.
    pub async fn superseded_audits(
        &self,
        guild_id: &str,
        panel_id: &str,
        source_id: &str,
        source: PanelMode,
        limit: usize,
    ) -> Result<Vec<RecoverableAudit>, StoreError> {
        if limit == 0 {
            return Ok(vec![]);
        }
        let mut conn = self.pool.acquire().await?;
        let now = self.now(&mut conn).await?;
        let rows: Vec<DiscoveryRow> = sqlx::query_as(
            "SELECT event_id,event_order,guild_id,panel_id,member_id,source_id,
             option_key,role_id,operation FROM self_role_audit
             WHERE outcome='rejected' AND code='superseded_by_later_event'
             AND NOT repair_complete AND guild_id=$1 AND panel_id=$2
             AND source_id=$3 AND source=$4
             AND (repair_expires_at IS NULL OR repair_expires_at <= $5)
             AND (exchange_pending OR added_role_ids <> '[]' OR removed_role_ids <> '[]'
                  OR attempted_added_role_ids <> '[]' OR attempted_removed_role_ids <> '[]'
                  OR compensated_added_role_ids <> '[]' OR compensated_removed_role_ids <> '[]'
                  OR unresolved_added_role_ids <> '[]' OR unresolved_removed_role_ids <> '[]')
             ORDER BY repair_expires_at NULLS FIRST,event_id COLLATE \"C\" LIMIT $6",
        )
        .bind(guild_id)
        .bind(panel_id)
        .bind(source_id)
        .bind(source.as_str())
        .bind(now)
        .bind(limit.min(32) as i64)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|row| RecoverableAudit::decoded(row, source))
            .collect()
    }

    /// Acquire terminal EVIDENCE ownership under the audit lock, never a borrowed
    /// old token. Recheck metadata/due state and reload intent/effects. Rotating
    /// the generation refuses the former worker's late writes; its unknown send
    /// cannot then be cleared by the new worker's observations or compensation.
    /// REST work still requires a separate fresh committed maintenance lane.
    pub async fn claim_superseded_audit(
        &self,
        hint: &RecoverableAudit,
    ) -> Result<Option<SupersededClaim>, StoreError> {
        type TerminalRow = (
            i32,
            Option<OffsetDateTime>,
            String,
            String,
            Vec<String>,
            bool,
            bool,
            bool,
            Option<String>,
        );
        let mut tx = self.pool.begin().await?;
        let prior: Option<TerminalRow> = sqlx::query_as(
            "SELECT claim_generation,repair_expires_at,desired_role_ids,pre_mutation_role_ids,
             ARRAY[added_role_ids,removed_role_ids,attempted_added_role_ids,attempted_removed_role_ids,
             compensated_added_role_ids,compensated_removed_role_ids,unresolved_added_role_ids,
             unresolved_removed_role_ids],intent_initialized,compensating,exchange_pending,reason
             FROM self_role_audit WHERE event_id=$1 AND outcome='rejected'
             AND code='superseded_by_later_event' AND NOT repair_complete
             AND guild_id=$2 AND member_id=$3 AND panel_id=$4 AND source_id=$5
             AND source=$6 AND event_order IS NOT DISTINCT FROM $7
             AND option_key IS NOT DISTINCT FROM $8 AND role_id IS NOT DISTINCT FROM $9
             AND operation=$10 FOR UPDATE",
        )
        .bind(&hint.event_id)
        .bind(&hint.guild_id)
        .bind(&hint.member_id)
        .bind(&hint.panel_id)
        .bind(&hint.source_id)
        .bind(hint.source.as_str())
        .bind(&hint.event_order)
        .bind(&hint.option_key)
        .bind(&hint.role_id)
        .bind(hint.operation.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let now = self.now(&mut tx).await?;
        let Some((
            generation,
            _,
            desired,
            before,
            effects,
            initialized,
            compensating,
            pending,
            reason,
        )) = prior.filter(|p| p.1.is_none_or(|expiry| expiry <= now))
        else {
            tx.commit().await?;
            return Ok(None);
        };
        let effects = AuditEffects::decoded(&effects)?;
        if !pending && effects == AuditEffects::default() {
            tx.commit().await?;
            return Ok(None);
        }
        let generation = generation
            .checked_add(1)
            .ok_or(StoreError::GenerationExhausted)?;
        let desired_role_ids = serde_json::from_str(&desired)?;
        let pre_mutation_role_ids = serde_json::from_str(&before)?;
        let (token,): (String,) = sqlx::query_as(
            "UPDATE self_role_audit SET claim_token=gen_random_uuid()::text,
             claim_generation=$2,repair_expires_at=$3 WHERE event_id=$1 RETURNING claim_token",
        )
        .bind(&hint.event_id)
        .bind(generation)
        .bind(self.expiry(now)?)
        .fetch_one(&mut *tx)
        .await?;
        let audit = SelfRoleAudit {
            event_id: hint.event_id.clone(),
            event_order: hint.event_order.clone(),
            guild_id: hint.guild_id.clone(),
            panel_id: hint.panel_id.clone(),
            member_id: hint.member_id.clone(),
            source_id: hint.source_id.clone(),
            option_key: hint.option_key.clone(),
            role_id: hint.role_id.clone(),
            source: hint.source,
            operation: hint.operation,
            outcome: SettledOutcome::Rejected,
            code: Some("superseded_by_later_event".into()),
            reason,
            effects: effects.clone(),
            desired_role_ids,
            pre_mutation_role_ids,
        };
        let claim = SupersededClaim {
            event: EventClaim {
                event_id: hint.event_id.clone(),
                token: Secret::new(token),
                generation,
                recovered: true,
                dry_run: false,
                intent_initialized: initialized,
                compensating,
                exchange_pending: pending,
                effects,
                desired_role_ids: audit.desired_role_ids.clone(),
                pre_mutation_role_ids: audit.pre_mutation_role_ids.clone(),
                renew_after_ms: self_role_renew_after_ms(self.lease_ms),
            },
            audit,
        };
        tx.commit().await?;
        Ok(Some(claim))
    }

    pub async fn owns_superseded_claim(&self, claim: &SupersededClaim) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, &claim.event).await?;
        let now = self.now(&mut tx).await?;
        let owned = owns_terminal(&mut tx, claim, now).await?;
        tx.commit().await?;
        Ok(owned)
    }

    pub async fn renew_superseded_claim(
        &self,
        claim: &SupersededClaim,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, &claim.event).await?;
        let now = self.now(&mut tx).await?;
        let changed = sqlx::query(
            "UPDATE self_role_audit SET repair_expires_at=$5 WHERE event_id=$1
             AND claim_token=$2 AND claim_generation=$3 AND outcome='rejected'
             AND code='superseded_by_later_event' AND NOT repair_complete AND repair_expires_at > $4",
        )
        .bind(&claim.event.event_id)
        .bind(claim.event.token.expose())
        .bind(claim.event.generation)
        .bind(now)
        .bind(self.expiry(now)?)
        .execute(&mut *tx)
        .await?
        .rows_affected() == 1;
        tx.commit().await?;
        Ok(changed)
    }

    /// Evaluate both repair fences against one post-lock clock. Separate checks
    /// could accept a terminal owner that expired while waiting for the lane.
    pub async fn owns_superseded_repair(
        &self,
        claim: &SupersededClaim,
        panel: &PanelClaim,
    ) -> Result<bool, StoreError> {
        check_repair_scope(claim, panel)?;
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, panel).await?;
        lock_event(&mut tx, &claim.event).await?;
        let now = self.now(&mut tx).await?;
        let owned = claim.intent_initialized()
            && owns_terminal(&mut tx, claim, now).await?
            && owns_repair_panel(&mut tx, panel, now).await?;
        tx.commit().await?;
        Ok(owned)
    }

    /// Journal only with BOTH live fences after panel -> audit lock waits.
    /// The caller must check both again after journaling/pacing and after REST.
    pub async fn journal_superseded_repair(
        &self,
        claim: &SupersededClaim,
        panel: &PanelClaim,
        effects: &AuditEffects,
    ) -> Result<bool, StoreError> {
        check_repair_scope(claim, panel)?;
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, panel).await?;
        lock_event(&mut tx, &claim.event).await?;
        let now = self.now(&mut tx).await?;
        if !owns_terminal(&mut tx, claim, now).await?
            || !owns_repair_panel(&mut tx, panel, now).await?
            || !claim.intent_initialized()
        {
            tx.rollback().await?;
            return Ok(false);
        }
        let effects = claim.preserve_unknown(effects);
        let changed = record_terminal_exchange(&mut tx, &claim.event, &effects, Some(true)).await?;
        if changed {
            pin_legacy_exchange(&mut tx, &claim.event, &effects).await?;
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// Late evidence is fenced but is not authority to send. An unknown exchange
    /// inherited at acquisition cannot be cleared by this repair's responses.
    pub async fn record_superseded_repair(
        &self,
        claim: &SupersededClaim,
        effects: &AuditEffects,
        exchange_pending: bool,
    ) -> Result<bool, StoreError> {
        let effects = claim.preserve_unknown(effects);
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, &claim.event).await?;
        let changed = record_terminal_exchange(
            &mut tx,
            &claim.event,
            &effects,
            Some(exchange_pending || claim.exchange_pending()),
        )
        .await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// Acknowledge externally verified convergence, NOT success of the old event.
    /// Require a live evidence owner and unchanged committed maintenance target;
    /// never rewrite outcome, original intent, or panel chronology/target.
    pub async fn finish_superseded_repair(
        &self,
        claim: &SupersededClaim,
        panel: &PanelClaim,
    ) -> Result<bool, StoreError> {
        check_repair_scope(claim, panel)?;
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, panel).await?;
        lock_event(&mut tx, &claim.event).await?;
        let now = self.now(&mut tx).await?;
        if !owns_terminal(&mut tx, claim, now).await?
            || !owns_repair_panel(&mut tx, panel, now).await?
            || !claim.intent_initialized()
        {
            tx.rollback().await?;
            return Ok(false);
        }
        let (pending, unresolved): (bool, bool) = sqlx::query_as(
            "SELECT (exchange_pending OR EXISTS
                 (SELECT 1 FROM self_role_exchanges WHERE event_id=$1 AND retired_at IS NULL)
                 OR EXISTS (SELECT 1 FROM self_role_exchange_baselines WHERE event_id=$1 AND legacy_pending)),
             (jsonb_array_length(unresolved_added_role_ids::jsonb)>0
             OR jsonb_array_length(unresolved_removed_role_ids::jsonb)>0)
             FROM self_role_audit WHERE event_id=$1",
        )
        .bind(&claim.event.event_id)
        .fetch_one(&mut *tx)
        .await?;
        if pending || unresolved || claim.exchange_pending() {
            return Err(StoreError::PendingExchange);
        }
        sqlx::query("UPDATE self_role_audit SET repair_complete=TRUE,repair_expires_at=NULL WHERE event_id=$1")
            .bind(&claim.event.event_id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Insert-first deduplication with an already computed immutable intent.
    pub async fn claim_audit(&self, row: &SelfRoleAudit) -> Result<Option<EventClaim>, StoreError> {
        self.claim_audit_inner(row, true, None).await
    }

    /// Store the delivery before the gateway advances. Generation zero has no
    /// owner, so either the live queue or recovery can take the first lease.
    pub async fn enqueue_reaction(
        &self,
        row: &SelfRoleAudit,
        revision: i64,
        exclusive: bool,
        dry_run: bool,
        replaced: Option<&str>,
    ) -> Result<Option<String>, StoreError> {
        let mut tx = self.pool.begin().await?;
        let current: i64 = sqlx::query_scalar(
            "SELECT revision FROM guild_settings_revision WHERE singleton=TRUE FOR SHARE",
        )
        .fetch_one(&mut *tx)
        .await?;
        if current != revision {
            return Err(StoreError::CatalogueChanged);
        }
        let now = self.now(&mut tx).await?;
        let created = now
            .to_offset(time::UtcOffset::UTC)
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| StoreError::InvalidLease)?;
        // The serial gateway writer can restart while its previous burst's
        // logical clock is still ahead of the wall clock.
        let order: Option<String> = sqlx::query_scalar(
            "INSERT INTO self_role_audit
             (event_id,event_order,guild_id,panel_id,member_id,source_id,option_key,role_id,
              source,operation,outcome,added_role_ids,removed_role_ids,processing_expires_at,
              created_at,intent_initialized,code,reason)
             VALUES ($1, greatest($2::text COLLATE \"C\",
                 (SELECT lpad((left(max(event_order COLLATE \"C\"),13)::bigint+1)::text,13,'0')
                    || ':generated:' || $1 FROM self_role_audit
                  WHERE guild_id=$3 AND member_id=$5 AND event_id LIKE 'reaction:gateway:%')),
                 $3,$4,$5,$6,$7,$8,$9,$10,'processing','[]','[]',$11,$12,false,$13,$14)
             ON CONFLICT (event_id) DO NOTHING RETURNING event_order",
        )
        .bind(&row.event_id)
        .bind(&row.event_order)
        .bind(&row.guild_id)
        .bind(&row.panel_id)
        .bind(&row.member_id)
        .bind(&row.source_id)
        .bind(&row.option_key)
        .bind(&row.role_id)
        .bind(row.source.as_str())
        .bind(row.operation.as_str())
        .bind(now)
        .bind(created)
        .bind(exclusive.then_some("queued_exclusive"))
        .bind(dry_run.then_some("dry_run"))
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = replaced.filter(|_| order.is_some()) {
            sqlx::query(
                "UPDATE self_role_audit SET outcome='rejected',code='queue_replaced',
                 processing_expires_at=NULL WHERE event_id=$1 AND claim_generation=0
                 AND outcome='processing'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(order)
    }

    /// Runtime admission before lane acquisition and authoritative REST reads.
    /// Supplied snapshot/effect fields must be empty; initialization is a
    /// separate fenced write and is required before the first mutation.
    pub async fn claim_pending_audit(
        &self,
        row: &SelfRoleAudit,
    ) -> Result<Option<EventClaim>, StoreError> {
        self.claim_pending_inner(row, None).await
    }

    /// Fresh service admission shares the settings writer's revision lock.
    /// A stale catalogue cannot insert work after a destructive edit commits;
    /// if admission wins, its processing audit makes that edit refuse to drain.
    /// Recovery uses the original claim path, never a new settings revision.
    pub async fn claim_pending_audit_at_revision(
        &self,
        row: &SelfRoleAudit,
        revision: i64,
    ) -> Result<Option<EventClaim>, StoreError> {
        self.claim_pending_inner(row, Some(revision)).await
    }

    async fn claim_pending_inner(
        &self,
        row: &SelfRoleAudit,
        revision: Option<i64>,
    ) -> Result<Option<EventClaim>, StoreError> {
        if !row.desired_role_ids.is_empty()
            || !row.pre_mutation_role_ids.is_empty()
            || row.effects != AuditEffects::default()
        {
            return Err(StoreError::StaleClaim);
        }
        self.claim_audit_inner(row, false, revision).await
    }

    async fn claim_audit_inner(
        &self,
        row: &SelfRoleAudit,
        initialized: bool,
        expected_revision: Option<i64>,
    ) -> Result<Option<EventClaim>, StoreError> {
        let mut tx = self.pool.begin().await?;
        if let Some(expected) = expected_revision {
            let (current,): (i64,) = sqlx::query_as(
                "SELECT revision FROM guild_settings_revision WHERE singleton=TRUE FOR SHARE",
            )
            .fetch_one(&mut *tx)
            .await?;
            if current != expected {
                tx.rollback().await?;
                return Err(StoreError::CatalogueChanged);
            }
        }
        let now = self.now(&mut tx).await?;
        let expires = self.expiry(now)?;
        let created = now
            .to_offset(time::UtcOffset::UTC)
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| StoreError::InvalidLease)?;
        let mut query = sqlx::query_as::<_, (String,)>(
            "INSERT INTO self_role_audit
             (event_id, event_order, guild_id, panel_id, member_id, source_id, option_key, role_id,
              source, operation, outcome, added_role_ids, removed_role_ids,
              attempted_added_role_ids, attempted_removed_role_ids,
              compensated_added_role_ids, compensated_removed_role_ids,
              unresolved_added_role_ids, unresolved_removed_role_ids,
              desired_role_ids, pre_mutation_role_ids, claim_token, claim_generation,
              processing_expires_at, created_at, intent_initialized)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'processing',
                     $11,$12,$13,$14,$15,$16,$17,$18,$19,$20,gen_random_uuid()::text,1,$21,$22,$23)
             ON CONFLICT (event_id) DO NOTHING RETURNING claim_token",
        )
        .bind(&row.event_id)
        .bind(&row.event_order)
        .bind(&row.guild_id)
        .bind(&row.panel_id)
        .bind(&row.member_id)
        .bind(&row.source_id)
        .bind(&row.option_key)
        .bind(&row.role_id)
        .bind(row.source.as_str())
        .bind(row.operation.as_str());
        for effect in row.effects.encoded() {
            query = query.bind(effect);
        }
        let inserted = query
            .bind(ids_json(&row.desired_role_ids))
            .bind(ids_json(&row.pre_mutation_role_ids))
            .bind(expires)
            .bind(created)
            .bind(initialized)
            .fetch_optional(&mut *tx)
            .await?;
        let claim = if let Some((token,)) = inserted {
            EventClaim {
                event_id: row.event_id.clone(),
                token: Secret::new(token),
                generation: 1,
                recovered: false,
                dry_run: false,
                intent_initialized: initialized,
                compensating: false,
                exchange_pending: false,
                effects: row.effects.clone(),
                desired_role_ids: row.desired_role_ids.clone(),
                pre_mutation_role_ids: row.pre_mutation_role_ids.clone(),
                renew_after_ms: self_role_renew_after_ms(self.lease_ms),
            }
        } else {
            // Nonexclusive reactions have no panel lane to supersede an old
            // rollback. Fence it before granting the newer same-role claim.
            // Keep the unresolved receipt and never report the old send as successful.
            if row.event_id.starts_with("reaction:gateway:") {
                sqlx::query(
                    "UPDATE self_role_audit prior SET outcome='rejected',
                     code='superseded_by_later_reaction',processing_expires_at=NULL
                     FROM self_role_audit newer
                     WHERE newer.event_id=$1 AND newer.outcome='processing'
                     AND newer.code IS DISTINCT FROM 'queued_exclusive'
                     AND prior.guild_id=newer.guild_id AND prior.member_id=newer.member_id
                     AND prior.role_id=newer.role_id AND prior.event_id LIKE 'reaction:gateway:%'
                     AND prior.event_order COLLATE \"C\" < newer.event_order COLLATE \"C\"
                     AND prior.outcome='processing' AND prior.exchange_pending
                     AND (prior.claim_token IS NULL OR prior.processing_expires_at <= $2)",
                )
                .bind(&row.event_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            type RecoveryRow = (
                i32,
                String,
                String,
                OffsetDateTime,
                Vec<String>,
                bool,
                bool,
                bool,
                bool,
            );
            let prior: Option<RecoveryRow> = sqlx::query_as(
                "SELECT claim_generation, desired_role_ids, pre_mutation_role_ids,
                 processing_expires_at, ARRAY[added_role_ids,removed_role_ids,
                 attempted_added_role_ids,attempted_removed_role_ids,
                 compensated_added_role_ids,compensated_removed_role_ids,
                 unresolved_added_role_ids,unresolved_removed_role_ids], intent_initialized, compensating, exchange_pending,
                 reason IS NOT DISTINCT FROM 'dry_run'
                 FROM self_role_audit WHERE event_id=$1 AND outcome='processing'
                 AND guild_id=$2 AND member_id=$3 AND panel_id=$4 AND source_id=$5
                 AND source=$6 AND event_order IS NOT DISTINCT FROM $7
                 AND option_key IS NOT DISTINCT FROM $8 AND role_id IS NOT DISTINCT FROM $9
                 AND operation=$10
                 AND (event_id NOT LIKE 'reaction:gateway:%' OR NOT EXISTS (
                     SELECT 1 FROM self_role_audit prior
                     WHERE prior.guild_id=$2 AND prior.member_id=$3 AND prior.outcome='processing'
                     AND prior.event_id LIKE 'reaction:gateway:%'
                     AND prior.event_order COLLATE \"C\" < $7 COLLATE \"C\"
                     AND NOT (self_role_audit.code IS NOT DISTINCT FROM 'queued_exclusive'
                          AND prior.panel_id=$4 AND prior.exchange_pending
                          AND (prior.claim_token IS NULL OR prior.processing_expires_at <= $11))
                     AND (prior.role_id=$9 OR (self_role_audit.code='queued_exclusive'
                          AND prior.panel_id=$4))))
                 FOR UPDATE",
            )
            .bind(&row.event_id)
            .bind(&row.guild_id)
            .bind(&row.member_id)
            .bind(&row.panel_id)
            .bind(&row.source_id)
            .bind(row.source.as_str())
            .bind(&row.event_order)
            .bind(&row.option_key)
            .bind(&row.role_id)
            .bind(row.operation.as_str())
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?;
            let now = self.now(&mut tx).await?;
            if let Some((
                generation,
                desired,
                before,
                _,
                effects,
                intent_initialized,
                compensating,
                exchange_pending,
                dry_run,
            )) = prior.filter(|p| p.3 <= now)
            {
                let effects = AuditEffects::decoded(&effects)?;
                let next = generation
                    .checked_add(1)
                    .ok_or(StoreError::GenerationExhausted)?;
                let desired_role_ids = serde_json::from_str(&desired)?;
                let pre_mutation_role_ids = serde_json::from_str(&before)?;
                let (token,): (String,) = sqlx::query_as(
                    "UPDATE self_role_audit SET claim_token=gen_random_uuid()::text,
                     claim_generation=$2, processing_expires_at=$3 WHERE event_id=$1
                     RETURNING claim_token",
                )
                .bind(&row.event_id)
                .bind(next)
                .bind(self.expiry(now)?)
                .fetch_one(&mut *tx)
                .await?;
                EventClaim {
                    event_id: row.event_id.clone(),
                    token: Secret::new(token),
                    generation: next,
                    recovered: true,
                    dry_run,
                    intent_initialized,
                    compensating,
                    exchange_pending,
                    effects,
                    desired_role_ids,
                    pre_mutation_role_ids,
                    renew_after_ms: self_role_renew_after_ms(self.lease_ms),
                }
            } else {
                // Supersession and admission must commit together.
                tx.rollback().await?;
                return Ok(None);
            }
        };
        // INSERT may have waited on a conflicting uncommitted row. Grant a
        // fresh lease only once this transaction owns the row.
        let expires = self.expiry(self.now(&mut tx).await?)?;
        sqlx::query("UPDATE self_role_audit SET processing_expires_at=$2 WHERE event_id=$1")
            .bind(&claim.event_id)
            .bind(expires)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(claim))
    }

    /// Initialize exactly once under the live event fence. A recovered intent
    /// (including an empty target) can never be overwritten. Caller holds the
    /// exclusive panel lane, when applicable, before fetching these snapshots.
    pub async fn initialize_intent(
        &self,
        claim: &mut EventClaim,
        desired: &[String],
        before: &[String],
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let changed = sqlx::query(
            "UPDATE self_role_audit SET desired_role_ids=$4,pre_mutation_role_ids=$5,
             intent_initialized=TRUE WHERE event_id=$1 AND claim_token=$2
             AND claim_generation=$3 AND outcome='processing' AND NOT intent_initialized
             AND processing_expires_at > $6",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(serde_json::to_string(desired)?)
        .bind(serde_json::to_string(before)?)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        if changed {
            claim.intent_initialized = true;
            claim.desired_role_ids = desired.to_vec();
            claim.pre_mutation_role_ids = before.to_vec();
        }
        Ok(changed)
    }

    pub async fn owns_claim(&self, claim: &EventClaim) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let (owned,): (bool,) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM self_role_audit WHERE event_id=$1
             AND claim_token=$2 AND claim_generation=$3 AND outcome='processing'
             AND processing_expires_at > $4)",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(owned)
    }

    /// Relinquish ownership without changing the retry deadline or the
    /// unknown outcome. A later reaction may now supersede this rollback.
    pub async fn park_pending_reaction(&self, claim: &EventClaim) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE self_role_audit SET claim_token=NULL WHERE event_id=$1
             AND claim_token=$2 AND claim_generation=$3 AND outcome='processing'
             AND exchange_pending",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn renew_claim(&self, claim: &EventClaim) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let changed = sqlx::query(
            "UPDATE self_role_audit SET processing_expires_at=$5 WHERE event_id=$1
             AND claim_token=$2 AND claim_generation=$3 AND outcome='processing'
             AND processing_expires_at > $4",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .bind(self.expiry(now)?)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }

    /// Try once; the executor owns bounded retry/backoff. Only a lane winner
    /// supersedes older audit intents. Repair (`event=None`) retains chronology.
    pub async fn claim_panel(
        &self,
        key: &PanelKey,
        event: Option<(&str, &str)>,
    ) -> Result<PanelClaimResult, StoreError> {
        let mut tx = self.pool.begin().await?;
        let expires = self.expiry(self.now(&mut tx).await?)?;
        let event_id = event.map(|(id, _)| id);
        let event_order = event.map(|(_, order)| order);
        let inserted: Option<(String,)> = sqlx::query_as(
            "INSERT INTO self_role_panel_claims
             (guild_id,member_id,panel_id,claim_token,claim_generation,processing_expires_at,
              latest_event_id,latest_event_order)
             VALUES ($1,$2,$3,gen_random_uuid()::text,1,$4,$5,$6)
             ON CONFLICT (guild_id,member_id,panel_id) DO NOTHING RETURNING claim_token",
        )
        .bind(&key.guild_id)
        .bind(&key.member_id)
        .bind(&key.panel_id)
        .bind(expires)
        .bind(event_id)
        .bind(event_order)
        .fetch_optional(&mut *tx)
        .await?;
        let (token, generation, target) = if let Some((token,)) = inserted {
            (
                token,
                1,
                PanelTarget {
                    latest_event_id: event_id.map(str::to_owned),
                    latest_event_order: event_order.map(str::to_owned),
                    ..PanelTarget::default()
                },
            )
        } else {
            let (generation, expiry, latest_id, option, committed, order):
                (i32, OffsetDateTime, Option<String>, Option<String>, bool, Option<String>) = sqlx::query_as(
                "SELECT claim_generation,processing_expires_at,latest_event_id,
                 latest_option_key,target_committed,latest_event_order
                 FROM self_role_panel_claims WHERE guild_id=$1 AND member_id=$2 AND panel_id=$3 FOR UPDATE",
            ).bind(&key.guild_id).bind(&key.member_id).bind(&key.panel_id)
                .fetch_one(&mut *tx).await?;
            let prior_order =
                order.or_else(|| latest_id.as_deref().and_then(event_order_from_snowflake));
            let mut target = PanelTarget {
                latest_event_id: latest_id,
                latest_event_order: prior_order,
                option_key: option,
                committed,
            };
            if event_order
                .zip(target.latest_event_order.as_deref())
                .is_some_and(|(a, b)| a < b)
            {
                tx.commit().await?;
                return Ok(PanelClaimResult::Superseded(target));
            }
            if expiry > self.now(&mut tx).await? {
                tx.commit().await?;
                return Ok(PanelClaimResult::Busy);
            }
            let next = generation
                .checked_add(1)
                .ok_or(StoreError::GenerationExhausted)?;
            if let Some((id, order)) = event {
                target.latest_event_id = Some(id.to_owned());
                target.latest_event_order = Some(order.to_owned());
            }
            let (token,): (String,) = sqlx::query_as(
                "UPDATE self_role_panel_claims SET claim_token=gen_random_uuid()::text,
                 claim_generation=$4, processing_expires_at=$5, latest_event_id=$6, latest_event_order=$7
                 WHERE guild_id=$1 AND member_id=$2 AND panel_id=$3 RETURNING claim_token",
            ).bind(&key.guild_id).bind(&key.member_id).bind(&key.panel_id)
                .bind(next).bind(expires).bind(&target.latest_event_id).bind(&target.latest_event_order)
                .fetch_one(&mut *tx).await?;
            (token, next, target)
        };
        if let Some((id, order)) = event {
            sqlx::query(
                "UPDATE self_role_audit SET outcome='rejected',code='superseded_by_later_event',
                 reason='a later exclusive-panel event was accepted',processing_expires_at=NULL
                 WHERE guild_id=$1 AND member_id=$2 AND panel_id=$3 AND event_id<>$4
                 AND event_order COLLATE \"C\" < $5 COLLATE \"C\" AND outcome='processing'",
            )
            .bind(&key.guild_id)
            .bind(&key.member_id)
            .bind(&key.panel_id)
            .bind(id)
            .bind(order)
            .execute(&mut *tx)
            .await?;
        }
        // Superseding audits can also wait for locks. Start the winning lease
        // only after all admission work, while we still own the panel row.
        let expires = self.expiry(self.now(&mut tx).await?)?;
        sqlx::query("UPDATE self_role_panel_claims SET processing_expires_at=$4 WHERE guild_id=$1 AND member_id=$2 AND panel_id=$3")
            .bind(&key.guild_id).bind(&key.member_id).bind(&key.panel_id)
            .bind(expires).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(PanelClaimResult::Acquired(PanelClaim {
            key: key.clone(),
            token: Secret::new(token),
            generation,
            target,
            renew_after_ms: self_role_renew_after_ms(self.lease_ms),
            maintenance: event.is_none(),
        }))
    }

    /// Move an older processing owner to terminal discovery even when its row
    /// arrived after the winning lane's bulk supersession. This is not settlement:
    /// pending exchanges, immutable intent and all effects remain untouched.
    /// Recheck stored chronology/scope and the live event fence after panel ->
    /// audit waits; a discovery hint or a stale Superseded result is insufficient.
    pub async fn supersede_processing_audit(
        &self,
        claim: &EventClaim,
        key: &PanelKey,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        let panel: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT latest_event_id,latest_event_order FROM self_role_panel_claims
             WHERE guild_id=$1 AND member_id=$2 AND panel_id=$3 FOR UPDATE",
        )
        .bind(&key.guild_id)
        .bind(&key.member_id)
        .bind(&key.panel_id)
        .fetch_optional(&mut *tx)
        .await?;
        lock_event(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let event: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT event_order FROM self_role_audit WHERE event_id=$1
             AND guild_id=$2 AND member_id=$3 AND panel_id=$4",
        )
        .bind(&claim.event_id)
        .bind(&key.guild_id)
        .bind(&key.member_id)
        .bind(&key.panel_id)
        .fetch_optional(&mut *tx)
        .await?;
        let later =
            panel
                .filter(|(id, _)| id.as_deref().is_some_and(|id| id != claim.event_id))
                .and_then(|(id, order)| {
                    order.or_else(|| id.as_deref().and_then(event_order_from_snowflake))
                })
                .zip(event.and_then(|(order,)| {
                    order.or_else(|| event_order_from_snowflake(&claim.event_id))
                }))
                .is_some_and(|(panel, event)| event < panel);
        if !later {
            tx.rollback().await?;
            return Ok(false);
        }
        let changed = sqlx::query(
            "UPDATE self_role_audit SET outcome='rejected',code='superseded_by_later_event',
             reason='a later exclusive-panel event was accepted',processing_expires_at=NULL
             WHERE event_id=$1 AND claim_token=$2 AND claim_generation=$3
             AND outcome='processing' AND processing_expires_at > $4",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }

    pub async fn owns_panel_claim(&self, claim: &PanelClaim) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let (owned,): (bool,) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM self_role_panel_claims WHERE guild_id=$1
             AND member_id=$2 AND panel_id=$3 AND claim_token=$4 AND claim_generation=$5
             AND processing_expires_at > $6)",
        )
        .bind(&claim.key.guild_id)
        .bind(&claim.key.member_id)
        .bind(&claim.key.panel_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(owned)
    }

    pub async fn renew_panel_claim(&self, claim: &PanelClaim) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let changed = sqlx::query(
            "UPDATE self_role_panel_claims SET processing_expires_at=$7 WHERE guild_id=$1
             AND member_id=$2 AND panel_id=$3 AND claim_token=$4 AND claim_generation=$5
             AND processing_expires_at > $6",
        )
        .bind(&claim.key.guild_id)
        .bind(&claim.key.member_id)
        .bind(&claim.key.panel_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .bind(self.expiry(now)?)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }

    /// Retain the committed target and chronology; stale releases are no-ops.
    pub async fn release_panel_claim(&self, claim: &PanelClaim) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let changed = sqlx::query(
            "UPDATE self_role_panel_claims SET processing_expires_at=$6 WHERE guild_id=$1
             AND member_id=$2 AND panel_id=$3 AND claim_token=$4 AND claim_generation=$5",
        )
        .bind(&claim.key.guild_id)
        .bind(&claim.key.member_id)
        .bind(&claim.key.panel_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(changed)
    }

    /// Seed a previously uninitialized lane from freshly fetched member state.
    pub async fn set_panel_claim_option(
        &self,
        claim: &mut PanelClaim,
        option: Option<&str>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        let changed = set_panel_option(&mut tx, claim, option, now).await?;
        tx.commit().await?;
        if changed {
            claim.target.option_key = option.map(str::to_owned);
            claim.target.committed = true;
        }
        Ok(changed)
    }

    /// Effects may arrive after expiry, but never after transfer to a new
    /// generation. This records evidence, not authorization for another REST call.
    pub async fn update_audit_effects(
        &self,
        claim: &EventClaim,
        effects: &AuditEffects,
    ) -> Result<bool, StoreError> {
        self.checkpoint_execution(claim, effects, false).await
    }

    /// Pure acknowledgement cap check (no database): allow the insert only when
    /// every unresolved count is strictly under its cap and the estimated row
    /// fits the 512 B bound. Over any cap, refuse at the store boundary with
    /// an error naming the tripped dimension, never a silent substitution.
    /// Mapping the refusal through the runtime error taxonomy so operators
    /// see the dimension end to end is follow-up work.
    pub fn check_acknowledgement_caps(
        guild_unresolved: u32,
        member_unresolved: u32,
        event_unresolved: u32,
        row_bytes: usize,
    ) -> Result<(), StoreError> {
        if guild_unresolved >= ACK_MAX_UNRESOLVED_PER_GUILD {
            return Err(StoreError::AcknowledgementRefused(format!(
                "guild cap reached: {guild_unresolved} unresolved rows \
                 (cap {ACK_MAX_UNRESOLVED_PER_GUILD})"
            )));
        }
        if member_unresolved >= ACK_MAX_UNRESOLVED_PER_MEMBER {
            return Err(StoreError::AcknowledgementRefused(format!(
                "member cap reached: {member_unresolved} unresolved rows \
                 (cap {ACK_MAX_UNRESOLVED_PER_MEMBER})"
            )));
        }
        if event_unresolved >= ACK_MAX_UNRESOLVED_PER_EVENT {
            return Err(StoreError::AcknowledgementRefused(format!(
                "event cap reached: {event_unresolved} unresolved rows \
                 (cap {ACK_MAX_UNRESOLVED_PER_EVENT})"
            )));
        }
        if row_bytes > ACK_MAX_ROW_BYTES {
            return Err(StoreError::AcknowledgementRefused(format!(
                "row size {row_bytes} B exceeds the {ACK_MAX_ROW_BYTES} B bound"
            )));
        }
        Ok(())
    }

    /// Journal a distinct send and its attempted/unresolved role evidence in one
    /// transaction. The clock is sampled after panel -> event lock waits. This is
    /// not send authorization: the executor must fence again after the DB wait.
    pub async fn journal_role_exchange(
        &self,
        claim: &EventClaim,
        panel: Option<&PanelClaim>,
        intent: &ExchangeIntent,
    ) -> Result<Option<ExchangeTicket>, StoreError> {
        validate_exchange_intent(intent)?;
        let mut tx = self.pool.begin().await?;
        if let Some(panel) = panel {
            lock_panel(&mut tx, panel).await?;
        }
        lock_event(&mut tx, claim).await?;
        check_exchange_scope(&mut tx, claim, panel, intent).await?;
        let now = self.now(&mut tx).await?;
        let (owned,): (bool,) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM self_role_audit WHERE event_id=$1
             AND claim_token=$2 AND claim_generation=$3 AND outcome='processing'
             AND intent_initialized AND processing_expires_at > $4)",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        if !owned || !claim.intent_initialized {
            tx.rollback().await?;
            return Ok(None);
        }
        if let Some(panel) = panel {
            let owned = if panel.maintenance {
                owns_repair_panel(&mut tx, panel, now).await?
            } else {
                owns_live_panel(&mut tx, panel, now).await?
            };
            if !owned {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        // Fixed refusal before any insert: a capped guild/member/event or an
        // oversized row refuses here, so a refused attempt never partially
        // writes. The transaction rolls back on drop.
        enforce_acknowledgement_caps(&mut tx, claim, intent).await?;
        let ticket = insert_role_exchange(&mut tx, claim, intent).await?;
        tx.commit().await?;
        Ok(Some(ticket))
    }

    /// Terminal repair journals with both live fences. A rotated evidence owner
    /// can create a new ticket but cannot complete a former worker's ticket.
    pub async fn journal_terminal_role_exchange(
        &self,
        claim: &SupersededClaim,
        panel: &PanelClaim,
        intent: &ExchangeIntent,
    ) -> Result<Option<ExchangeTicket>, StoreError> {
        validate_exchange_intent(intent)?;
        check_repair_scope(claim, panel)?;
        if !intent.compensating {
            return Err(StoreError::InvalidAudit);
        }
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, panel).await?;
        lock_event(&mut tx, &claim.event).await?;
        check_exchange_scope(&mut tx, &claim.event, Some(panel), intent).await?;
        let now = self.now(&mut tx).await?;
        if !claim.intent_initialized()
            || !owns_terminal(&mut tx, claim, now).await?
            || !owns_repair_panel(&mut tx, panel, now).await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let ticket = insert_role_exchange(&mut tx, &claim.event, intent).await?;
        tx.commit().await?;
        Ok(Some(ticket))
    }

    /// Definite versus ambiguous is the `merge_receipt_evidence` definition:
    /// `NoSend`, `Response 204` and `Response 400..=499` are definite; any
    /// other received `200..=599` status is ambiguous. Returns the ambiguous
    /// outcome class, or `None` for definite statuses and for values outside
    /// `200..=599` (which [`Self::complete_role_exchange`] rejects before
    /// classification).
    pub fn classify_ambiguous_response(status: u16) -> Option<&'static str> {
        if !(200..=599).contains(&status) {
            return None;
        }
        if status == 204 || (400..=499).contains(&status) {
            return None;
        }
        Some(OUTCOME_RESPONSE_AMBIGUOUS)
    }

    /// Complete only this immutable exchange receipt. The original sender may
    /// write after event/lane generation transfer because this statement cannot
    /// touch either ownership relation, aggregate effects, outcome or target.
    /// Exact replay is idempotent; contradictory receipts fail closed. Neither a
    /// receipt nor its timestamp retires aggregate unknown work by itself.
    /// An ambiguous response also persists its outcome class; a definite
    /// receipt clears ambiguity (a received definite outcome supersedes any
    /// earlier timeout note). Ahead of migration 0449 the receipt still lands
    /// through the legacy statement and the class stays invisible.
    pub async fn complete_role_exchange(
        &self,
        ticket: &ExchangeTicket,
        receipt: ExchangeReceipt,
    ) -> Result<bool, StoreError> {
        let (disposition, status) = match receipt {
            ExchangeReceipt::NoSend => ("no_send", None),
            ExchangeReceipt::Response { status } if (200..=599).contains(&status) => (
                "response",
                Some(i16::try_from(status).map_err(|_| StoreError::InvalidAudit)?),
            ),
            ExchangeReceipt::Response { .. } => return Err(StoreError::InvalidAudit),
        };
        let outcome_class = match receipt {
            ExchangeReceipt::Response { status } => Self::classify_ambiguous_response(status),
            ExchangeReceipt::NoSend => None,
        };
        let settled = sqlx::query(
            "UPDATE self_role_exchanges SET disposition=$5,response_status=$6,
             completed_at=COALESCE(completed_at,clock_timestamp()),outcome_class=$7
             WHERE exchange_id=$1 AND event_id=$2 AND origin_generation=$3 AND receipt_token=$4
             AND (disposition='pending' OR (disposition=$5 AND response_status IS NOT DISTINCT FROM $6))",
        )
        .bind(&ticket.exchange_id)
        .bind(&ticket.event_id)
        .bind(ticket.origin_generation)
        .bind(ticket.receipt_token.expose())
        .bind(disposition)
        .bind(status)
        .bind(outcome_class)
        .execute(&self.pool)
        .await;
        let settled = match settled {
            Ok(settled) => settled,
            Err(error) if is_undefined_column(&error) => {
                warn_ack_legacy_lane();
                sqlx::query(
                    "UPDATE self_role_exchanges SET disposition=$5,response_status=$6,
                     completed_at=COALESCE(completed_at,clock_timestamp())
                     WHERE exchange_id=$1 AND event_id=$2 AND origin_generation=$3 AND receipt_token=$4
                     AND (disposition='pending' OR (disposition=$5 AND response_status IS NOT DISTINCT FROM $6))",
                )
                .bind(&ticket.exchange_id)
                .bind(&ticket.event_id)
                .bind(ticket.origin_generation)
                .bind(ticket.receipt_token.expose())
                .bind(disposition)
                .bind(status)
                .execute(&self.pool)
                .await?
            }
            Err(error) => return Err(error.into()),
        };
        Ok(settled.rows_affected() == 1)
    }

    /// Count one more wire send for a still-live ticket. Fresh tickets start
    /// at one send; each retry bumps the count. Returns true when it bumped.
    /// Completed or settled tickets are never bumped, and ahead of migration
    /// 0449 the count stays invisible.
    pub async fn note_wire_retry(&self, ticket: &ExchangeTicket) -> Result<bool, StoreError> {
        let bumped = sqlx::query(
            "UPDATE self_role_exchanges SET attempt_no=attempt_no+1
             WHERE exchange_id=$1 AND event_id=$2 AND origin_generation=$3 AND receipt_token=$4
             AND disposition='pending' AND settled_at IS NULL",
        )
        .bind(&ticket.exchange_id)
        .bind(&ticket.event_id)
        .bind(ticket.origin_generation)
        .bind(ticket.receipt_token.expose())
        .execute(&self.pool)
        .await;
        match bumped {
            Ok(bumped) => Ok(bumped.rows_affected() == 1),
            Err(error) if is_undefined_column(&error) => {
                warn_ack_legacy_lane();
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Record a timeout or loop-exhaustion outcome on a still-pending ticket
    /// without completing it: disposition stays `pending`, `completed_at`
    /// stays NULL, so no pending-to-terminal transition changes meaning.
    /// Only `OUTCOME_TIMEOUT_NO_RESPONSE` and `OUTCOME_LOOP_EXHAUSTION`
    /// are accepted; anything else (including the completion-owned
    /// `OUTCOME_RESPONSE_AMBIGUOUS`) is refused. Returns true when it wrote.
    pub async fn note_ambiguous_outcome(
        &self,
        ticket: &ExchangeTicket,
        outcome_class: &str,
    ) -> Result<bool, StoreError> {
        if outcome_class != OUTCOME_TIMEOUT_NO_RESPONSE && outcome_class != OUTCOME_LOOP_EXHAUSTION
        {
            return Err(StoreError::AcknowledgementRefused(format!(
                "unknown outcome class '{outcome_class}'"
            )));
        }
        let noted = sqlx::query(
            "UPDATE self_role_exchanges SET outcome_class=$5
             WHERE exchange_id=$1 AND event_id=$2 AND origin_generation=$3 AND receipt_token=$4
             AND disposition='pending' AND settled_at IS NULL",
        )
        .bind(&ticket.exchange_id)
        .bind(&ticket.event_id)
        .bind(ticket.origin_generation)
        .bind(ticket.receipt_token.expose())
        .bind(outcome_class)
        .execute(&self.pool)
        .await;
        match noted {
            Ok(noted) => Ok(noted.rows_affected() == 1),
            Err(error) if is_undefined_column(&error) => {
                warn_ack_legacy_lane();
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Settle the superseded row when a replacement ticket takes over:
    /// `superseded_by` names the replacement ticket's `exchange_id`,
    /// `settled_as` becomes `SETTLED_SUPERSEDED` and `settled_at` is set.
    /// The replacement row is untouched. Both tickets must belong to the
    /// same event and differ; settled rows are never re-settled. Returns
    /// true when it wrote. Ahead of migration 0449 the link stays invisible.
    pub async fn supersede_role_exchange(
        &self,
        superseded: &ExchangeTicket,
        replacement: &ExchangeTicket,
    ) -> Result<bool, StoreError> {
        if superseded.event_id != replacement.event_id
            || superseded.exchange_id == replacement.exchange_id
        {
            return Ok(false);
        }
        let linked = sqlx::query(
            "UPDATE self_role_exchanges SET superseded_by=$5,settled_as=$6,
             settled_at=clock_timestamp()
             WHERE exchange_id=$1 AND event_id=$2 AND origin_generation=$3 AND receipt_token=$4
             AND settled_at IS NULL",
        )
        .bind(&superseded.exchange_id)
        .bind(&superseded.event_id)
        .bind(superseded.origin_generation)
        .bind(superseded.receipt_token.expose())
        .bind(&replacement.exchange_id)
        .bind(SETTLED_SUPERSEDED)
        .execute(&self.pool)
        .await;
        match linked {
            Ok(linked) => Ok(linked.rows_affected() == 1),
            Err(error) if is_undefined_column(&error) => {
                warn_ack_legacy_lane();
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Settle pending, unsettled rows older than the bound (database clock)
    /// as `SETTLED_EXPIRED_UNKNOWN` with `settled_at` set, and return how
    /// many rows settled. Expiry settles; it never invents a receipt, so
    /// disposition stays `pending` and the row is never re-settled. Ahead
    /// of migration 0449 there is nothing to settle.
    pub async fn expire_stale_exchanges(&self, older_than: Duration) -> Result<u64, StoreError> {
        if older_than.is_negative() {
            return Ok(0);
        }
        let settled = sqlx::query(
            "UPDATE self_role_exchanges SET settled_as=$2,settled_at=clock_timestamp()
             WHERE disposition='pending' AND settled_at IS NULL
             AND created_at < clock_timestamp() - make_interval(secs => $1)",
        )
        .bind(older_than.as_seconds_f64())
        .bind(SETTLED_EXPIRED_UNKNOWN)
        .execute(&self.pool)
        .await;
        match settled {
            Ok(settled) => Ok(settled.rows_affected()),
            Err(error) if is_undefined_column(&error) => {
                warn_ack_legacy_lane();
                Ok(0)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// List the `exchange_id`s of pending, unsettled rows for the event, in
    /// order: the recovery retry set. Settled rows are skipped instead of
    /// re-probed; genuinely pending rows are returned. Ahead of migration
    /// 0449 every pending row is unsettled, so the unfiltered pending list
    /// is exactly this query.
    pub async fn pending_retry_candidates(
        pool: &PgPool,
        event_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let candidates: Result<Vec<(String,)>, sqlx::Error> = sqlx::query_as(
            "SELECT exchange_id FROM self_role_exchanges \
             WHERE event_id = $1 AND disposition = 'pending' AND settled_at IS NULL \
             ORDER BY exchange_id",
        )
        .bind(event_id)
        .fetch_all(pool)
        .await;
        match candidates {
            Ok(rows) => Ok(rows.into_iter().map(|row| row.0).collect()),
            Err(error) if is_undefined_column(&error) => {
                warn_ack_legacy_lane();
                let rows: Vec<(String,)> = sqlx::query_as(
                    "SELECT exchange_id FROM self_role_exchanges \
                     WHERE event_id = $1 AND disposition = 'pending' ORDER BY exchange_id",
                )
                .bind(event_id)
                .fetch_all(pool)
                .await?;
                Ok(rows.into_iter().map(|row| row.0).collect())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Incorporate sender facts only with the current live processing fences.
    /// The optional lane must be a normal same-scope lane; receipt possession
    /// alone is deliberately insufficient. Observed effects, immutable intent,
    /// outcome, tokens, expiries and committed targets remain untouched.
    pub async fn incorporate_role_receipts(
        &self,
        claim: &EventClaim,
        panel: Option<&PanelClaim>,
    ) -> Result<Option<ReceiptEvidence>, StoreError> {
        if panel.is_some_and(|panel| panel.maintenance) {
            return Err(StoreError::WrongPanel);
        }
        let mut tx = self.pool.begin().await?;
        if let Some(panel) = panel {
            lock_panel(&mut tx, panel).await?;
        }
        lock_event(&mut tx, claim).await?;
        check_panel_scope(&mut tx, claim, panel).await?;
        let now = self.now(&mut tx).await?;
        let (owned,): (bool,) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM self_role_audit WHERE event_id=$1
             AND claim_token=$2 AND claim_generation=$3 AND outcome='processing'
             AND intent_initialized AND processing_expires_at > $4)",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        if !owned || !claim.intent_initialized {
            tx.rollback().await?;
            return Ok(None);
        }
        if let Some(panel) = panel {
            if !owns_live_panel(&mut tx, panel, now).await? {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let evidence = incorporate_exchange_evidence(&mut tx, claim).await?;
        tx.commit().await?;
        Ok(Some(evidence))
    }

    /// Terminal incorporation requires a fresh typed evidence owner and the
    /// live committed maintenance lane. It cannot resurrect the rejected event
    /// or acknowledge repair completion. Unknown/legacy evidence stays pending.
    pub async fn incorporate_terminal_receipts(
        &self,
        claim: &SupersededClaim,
        panel: &PanelClaim,
    ) -> Result<Option<ReceiptEvidence>, StoreError> {
        check_repair_scope(claim, panel)?;
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, panel).await?;
        lock_event(&mut tx, &claim.event).await?;
        let now = self.now(&mut tx).await?;
        if !claim.intent_initialized()
            || !owns_terminal(&mut tx, claim, now).await?
            || !owns_repair_panel(&mut tx, panel, now).await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let evidence = incorporate_exchange_evidence(&mut tx, &claim.event).await?;
        tx.commit().await?;
        Ok(Some(evidence))
    }

    /// Retire completed ticket uncertainty only under the current live fences.
    /// Receipt rows are locked before sampling time; pending tickets and explicit
    /// legacy uncertainty are never retired. A received ambiguous response keeps
    /// effect uncertainty even though its send provenance is no longer unknown.
    pub async fn retire_role_receipts(
        &self,
        claim: &EventClaim,
        panel: Option<&PanelClaim>,
    ) -> Result<Option<ReceiptEvidence>, StoreError> {
        if panel.is_some_and(|panel| panel.maintenance) {
            return Err(StoreError::WrongPanel);
        }
        let mut tx = self.pool.begin().await?;
        if let Some(panel) = panel {
            lock_panel(&mut tx, panel).await?;
        }
        lock_event(&mut tx, claim).await?;
        check_panel_scope(&mut tx, claim, panel).await?;
        lock_exchange_receipts(&mut tx, &claim.event_id).await?;
        let now = self.now(&mut tx).await?;
        let (owned,): (bool,) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM self_role_audit WHERE event_id=$1
             AND claim_token=$2 AND claim_generation=$3 AND outcome='processing'
             AND intent_initialized AND processing_expires_at > $4)",
        )
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        if !owned || !claim.intent_initialized {
            tx.rollback().await?;
            return Ok(None);
        }
        if let Some(panel) = panel {
            if !owns_live_panel(&mut tx, panel, now).await? {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let evidence =
            retire_exchange_evidence(&mut tx, &claim.event_id, claim.generation, now).await?;
        tx.commit().await?;
        Ok(Some(evidence))
    }

    /// Terminal retirement requires both current repair fences. Refresh the typed
    /// acquisition snapshot only after commit so later preservation cannot revive
    /// this owner's already-retired ticket uncertainty. Outcome/intent stay fixed.
    pub async fn retire_terminal_receipts(
        &self,
        claim: &mut SupersededClaim,
        panel: &PanelClaim,
    ) -> Result<Option<ReceiptEvidence>, StoreError> {
        check_repair_scope(claim, panel)?;
        let mut tx = self.pool.begin().await?;
        lock_panel(&mut tx, panel).await?;
        lock_event(&mut tx, &claim.event).await?;
        lock_exchange_receipts(&mut tx, &claim.event.event_id).await?;
        let now = self.now(&mut tx).await?;
        if !claim.intent_initialized()
            || !owns_terminal(&mut tx, claim, now).await?
            || !owns_repair_panel(&mut tx, panel, now).await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let evidence =
            retire_exchange_evidence(&mut tx, &claim.event.event_id, claim.event.generation, now)
                .await?;
        tx.commit().await?;
        claim.event.effects = evidence.effects.clone();
        claim.event.exchange_pending = evidence.exchange_pending;
        claim.audit.effects = evidence.effects.clone();
        Ok(Some(evidence))
    }

    /// Atomically retain exchange evidence and the monotonic rollback decision.
    /// Like late effects this is token/generation fenced, not REST authorization.
    /// A false phase never clears a persisted rollback, including after recovery.
    pub async fn checkpoint_execution(
        &self,
        claim: &EventClaim,
        effects: &AuditEffects,
        compensating: bool,
    ) -> Result<bool, StoreError> {
        self.checkpoint_exchange(claim, effects, compensating, None)
            .await
    }

    /// Pending send intent and effects commit together. Only the worker that
    /// received this exchange's response (or knows it did not send) may clear
    /// its pending flag; recovery must preserve any earlier unknown exchange.
    pub async fn checkpoint_exchange(
        &self,
        claim: &EventClaim,
        effects: &AuditEffects,
        compensating: bool,
        exchange_pending: Option<bool>,
    ) -> Result<bool, StoreError> {
        self.checkpoint_exchange_inner(claim, effects, compensating, exchange_pending, false)
            .await
    }

    /// Compatibility journal for lane-only stale maintenance, not send authority.
    /// If tickets already exist, pin this untracked attempt in the legacy floor
    /// atomically with its aggregate journal. Never manufacture a live event.
    pub async fn journal_legacy_exchange(
        &self,
        claim: &EventClaim,
        effects: &AuditEffects,
        compensating: bool,
    ) -> Result<bool, StoreError> {
        self.checkpoint_exchange_inner(claim, effects, compensating, Some(true), true)
            .await
    }

    async fn checkpoint_exchange_inner(
        &self,
        claim: &EventClaim,
        effects: &AuditEffects,
        compensating: bool,
        exchange_pending: Option<bool>,
        legacy_journal: bool,
    ) -> Result<bool, StoreError> {
        // Read pending tickets only after the audit lock wait. A statement begun
        // before a journal commits must not clear it using a pre-wait snapshot.
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, claim).await?;
        let mut query = sqlx::query(
            "UPDATE self_role_audit SET added_role_ids=$1,removed_role_ids=$2,
             attempted_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
                 FROM jsonb_array_elements_text(attempted_added_role_ids::jsonb || $3::jsonb)),
             attempted_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
                 FROM jsonb_array_elements_text(attempted_removed_role_ids::jsonb || $4::jsonb)),
             compensated_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
                 FROM jsonb_array_elements_text(compensated_added_role_ids::jsonb || $5::jsonb)),
             compensated_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
                 FROM jsonb_array_elements_text(compensated_removed_role_ids::jsonb || $6::jsonb)),
             unresolved_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
                 FROM (SELECT value FROM jsonb_array_elements_text($7::jsonb)
                       UNION SELECT role_id FROM self_role_exchanges
                       WHERE event_id=$9 AND retired_at IS NULL AND adding
                       UNION SELECT value FROM self_role_exchange_baselines,
                           LATERAL jsonb_array_elements_text(unresolved_added_role_ids::jsonb)
                       WHERE event_id=$9) pending),
             unresolved_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
                 FROM (SELECT value FROM jsonb_array_elements_text($8::jsonb)
                       UNION SELECT role_id FROM self_role_exchanges
                       WHERE event_id=$9 AND retired_at IS NULL AND NOT adding
                       UNION SELECT value FROM self_role_exchange_baselines,
                           LATERAL jsonb_array_elements_text(unresolved_removed_role_ids::jsonb)
                       WHERE event_id=$9) pending),
             compensating=compensating OR $12,
             exchange_pending=COALESCE($13,exchange_pending) OR EXISTS
                 (SELECT 1 FROM self_role_exchanges WHERE event_id=$9 AND retired_at IS NULL)
                 OR EXISTS (SELECT 1 FROM self_role_exchange_baselines WHERE event_id=$9 AND legacy_pending)
             WHERE event_id=$9 AND claim_token=$10 AND claim_generation=$11 AND outcome='processing'
             AND (NOT $12 OR intent_initialized)",
        );
        for effect in effects.encoded() {
            query = query.bind(effect);
        }
        let mut changed = query
            .bind(&claim.event_id)
            .bind(claim.token.expose())
            .bind(claim.generation)
            .bind(compensating)
            .bind(exchange_pending)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        if legacy_journal {
            if !changed {
                changed = record_terminal_exchange(&mut tx, claim, effects, Some(true)).await?;
            }
            if changed {
                pin_legacy_exchange(&mut tx, claim, effects).await?;
            }
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// Record late result/compensation evidence for a superseded event under
    /// its still-current token/generation. An old worker can have a Discord
    /// mutation in flight when its panel lane expires; the rejection stays
    /// terminal (outcome/code are never rewritten) and this authorizes no
    /// further REST work or panel-target publication. Only the supersession
    /// rejection accepts evidence; a transferred generation (new token) and
    /// any other terminal outcome are refused.
    pub async fn record_superseded_effects(
        &self,
        claim: &EventClaim,
        effects: &AuditEffects,
    ) -> Result<bool, StoreError> {
        self.record_superseded_exchange(claim, effects, None).await
    }

    /// Same terminal evidence fence, including the original response's pending
    /// state. This cannot reopen rejection or publish a target.
    pub async fn record_superseded_exchange(
        &self,
        claim: &EventClaim,
        effects: &AuditEffects,
        exchange_pending: Option<bool>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, claim).await?;
        let changed = record_terminal_exchange(&mut tx, claim, effects, exchange_pending).await?;
        tx.commit().await?;
        Ok(changed)
    }

    /// Explicit claim is required (no unsafe implicit lookup of another worker's
    /// token). Original intent/order/created_at stay immutable during settlement.
    pub async fn finish_audit(
        &self,
        row: &SelfRoleAudit,
        claim: &EventClaim,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, claim).await?;
        finish_audit(&mut tx, row, claim).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Runtime settlement, unlike late evidence, requires a live event and no
    /// unknown exchange. Sample the clock only after acquiring the event lock.
    pub async fn finish_owned_audit(
        &self,
        row: &SelfRoleAudit,
        claim: &EventClaim,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_event(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        require_settleable_event(&mut tx, claim, now).await?;
        finish_audit(&mut tx, row, claim).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Publish committed target and settled audit atomically. A stale event
    /// rolls back the panel write; a stale panel makes no writes at all.
    pub async fn finish_audit_and_set_panel_option(
        &self,
        row: &SelfRoleAudit,
        claim: &EventClaim,
        panel: &mut PanelClaim,
        option: Option<&str>,
    ) -> Result<bool, StoreError> {
        if row.guild_id != panel.key.guild_id
            || row.member_id != panel.key.member_id
            || row.panel_id != panel.key.panel_id
        {
            return Err(StoreError::WrongPanel);
        }
        let mut tx = self.pool.begin().await?;
        // Match lane admission's panel -> audit lock order. Check panel expiry
        // only after BOTH locks; settlement must not wait after authorization.
        lock_panel(&mut tx, panel).await?;
        lock_event(&mut tx, claim).await?;
        let now = self.now(&mut tx).await?;
        if !set_panel_option(&mut tx, panel, option, now).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        require_settleable_event(&mut tx, claim, now).await?;
        finish_audit(&mut tx, row, claim).await?;
        tx.commit().await?;
        panel.target.option_key = option.map(str::to_owned);
        panel.target.committed = true;
        Ok(true)
    }
}

fn ids_json(ids: &Vec<String>) -> String {
    #[expect(
        clippy::expect_used,
        reason = "Vec<String> serializes to a JSON array infallibly"
    )]
    serde_json::to_string(ids).expect("role-id array serializes")
}

fn validate_exchange_intent(intent: &ExchangeIntent) -> Result<(), StoreError> {
    if !intent.role_id.parse::<u64>().is_ok_and(|id| id > 0)
        || !intent.role_id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(StoreError::InvalidAudit);
    }
    Ok(())
}

/// Count unresolved ticket rows for the journal's guild/member/event and refuse
/// the insert that would exceed a cap. Unresolved means `pending`: nothing
/// writes the acknowledgement settlement columns yet, so the predicate stays
/// valid on databases with and without migration 0449. Runs inside the
/// journal transaction after the event lock, before the insert. Same-event
/// journals serialize on the event lock, so the event cap is exact; the
/// guild/member counts are best-effort under concurrent cross-event journals.
async fn enforce_acknowledgement_caps(
    conn: &mut PgConnection,
    claim: &EventClaim,
    intent: &ExchangeIntent,
) -> Result<(), StoreError> {
    let scope: Option<(String, String)> =
        sqlx::query_as("SELECT guild_id,member_id FROM self_role_audit WHERE event_id=$1")
            .bind(&claim.event_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((guild_id, member_id)) = scope else {
        return Err(StoreError::StaleClaim);
    };
    let guild_unresolved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM self_role_exchanges e
         JOIN self_role_audit a ON e.event_id=a.event_id
         WHERE a.guild_id=$1 AND e.disposition='pending'",
    )
    .bind(&guild_id)
    .fetch_one(&mut *conn)
    .await?;
    let member_unresolved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM self_role_exchanges e
         JOIN self_role_audit a ON e.event_id=a.event_id
         WHERE a.guild_id=$1 AND a.member_id=$2 AND e.disposition='pending'",
    )
    .bind(&guild_id)
    .bind(&member_id)
    .fetch_one(&mut *conn)
    .await?;
    let event_unresolved: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM self_role_exchanges WHERE event_id=$1 AND disposition='pending'",
    )
    .bind(&claim.event_id)
    .fetch_one(&mut *conn)
    .await?;
    SelfRoleStore::check_acknowledgement_caps(
        u32::try_from(guild_unresolved).unwrap_or(u32::MAX),
        u32::try_from(member_unresolved).unwrap_or(u32::MAX),
        u32::try_from(event_unresolved).unwrap_or(u32::MAX),
        estimated_ack_row_bytes(&claim.event_id, &intent.role_id),
    )
}

/// Estimated stored size of the ticket row the journal is about to insert:
/// fixed per-row storage plus the variable event/role identifiers. Settlement
/// fields are NULL at insert time, so they contribute nothing here.
fn estimated_ack_row_bytes(event_id: &str, role_id: &str) -> usize {
    ACK_ROW_FIXED_BYTES
        .saturating_add(event_id.len())
        .saturating_add(role_id.len())
}

async fn check_exchange_scope(
    conn: &mut PgConnection,
    claim: &EventClaim,
    panel: Option<&PanelClaim>,
    intent: &ExchangeIntent,
) -> Result<(), StoreError> {
    let guild = check_panel_scope(conn, claim, panel).await?;
    if intent.role_id == guild {
        return Err(StoreError::InvalidAudit);
    }
    Ok(())
}

async fn check_panel_scope(
    conn: &mut PgConnection,
    claim: &EventClaim,
    panel: Option<&PanelClaim>,
) -> Result<String, StoreError> {
    let scope: Option<(String, String, String)> =
        sqlx::query_as("SELECT guild_id,member_id,panel_id FROM self_role_audit WHERE event_id=$1")
            .bind(&claim.event_id)
            .fetch_optional(conn)
            .await?;
    let Some((guild, member, panel_id)) = scope else {
        return Err(StoreError::StaleClaim);
    };
    if panel.is_some_and(|panel| {
        panel.key.guild_id != guild
            || panel.key.member_id != member
            || panel.key.panel_id != panel_id
    }) {
        return Err(StoreError::WrongPanel);
    }
    Ok(guild)
}

// Audit locking serializes baseline capture with tracked and legacy journals.
// Only the pre-ticket aggregate is captured; repeated calls never absorb ticket
// uncertainty into the legacy floor. Missing upgrade attribution fails closed.
async fn ensure_exchange_baseline(
    conn: &mut PgConnection,
    event_id: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO self_role_exchange_baselines
         (event_id,legacy_pending,unresolved_added_role_ids,unresolved_removed_role_ids)
         SELECT event_id,exchange_pending OR unresolved_added_role_ids <> '[]'
             OR unresolved_removed_role_ids <> '[]',unresolved_added_role_ids,unresolved_removed_role_ids
         FROM self_role_audit WHERE event_id=$1 ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(event_id)
    .execute(conn)
    .await?;
    Ok(())
}

async fn pin_legacy_exchange(
    conn: &mut PgConnection,
    claim: &EventClaim,
    effects: &AuditEffects,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE self_role_exchange_baselines SET legacy_pending=TRUE,
         unresolved_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(unresolved_added_role_ids::jsonb || $2::jsonb)),
         unresolved_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(unresolved_removed_role_ids::jsonb || $3::jsonb))
         WHERE event_id=$1",
    )
    .bind(&claim.event_id)
    .bind(ids_json(&effects.unresolved_added_role_ids))
    .bind(ids_json(&effects.unresolved_removed_role_ids))
    .execute(conn)
    .await?;
    Ok(())
}

async fn lock_exchange_receipts(conn: &mut PgConnection, event_id: &str) -> Result<(), StoreError> {
    sqlx::query(
        "SELECT exchange_id FROM self_role_exchanges WHERE event_id=$1
         ORDER BY exchange_id FOR UPDATE",
    )
    .bind(event_id)
    .fetch_all(conn)
    .await?;
    Ok(())
}

async fn retire_exchange_evidence(
    conn: &mut PgConnection,
    event_id: &str,
    generation: i32,
    now: OffsetDateTime,
) -> Result<ReceiptEvidence, StoreError> {
    ensure_exchange_baseline(conn, event_id).await?;
    let (legacy_pending, added, removed): (bool, String, String) = sqlx::query_as(
        "SELECT legacy_pending,unresolved_added_role_ids,unresolved_removed_role_ids
         FROM self_role_exchange_baselines WHERE event_id=$1",
    )
    .bind(event_id)
    .fetch_one(&mut *conn)
    .await?;
    let legacy_added: Vec<String> = serde_json::from_str(&added)?;
    let legacy_removed: Vec<String> = serde_json::from_str(&removed)?;
    let (fields,): (Vec<String>,) = sqlx::query_as(
        "SELECT ARRAY[added_role_ids,removed_role_ids,attempted_added_role_ids,
         attempted_removed_role_ids,compensated_added_role_ids,compensated_removed_role_ids,
         unresolved_added_role_ids,unresolved_removed_role_ids]
         FROM self_role_audit WHERE event_id=$1",
    )
    .bind(event_id)
    .fetch_one(&mut *conn)
    .await?;
    let receipts: Vec<RetirementRow> = sqlx::query_as(
        "SELECT role_id,adding,compensating,disposition,response_status,retired_at IS NOT NULL
         FROM self_role_exchanges WHERE event_id=$1",
    )
    .bind(event_id)
    .fetch_all(&mut *conn)
    .await?;
    let evidence = retired_receipt_evidence(
        AuditEffects::decoded(&fields)?,
        legacy_pending,
        &legacy_added,
        &legacy_removed,
        &receipts,
    );
    // Missing columns abort a PostgreSQL transaction. Isolate the new-column
    // write in a savepoint so the legacy fallback can use the enclosing one.
    let mut settlement = conn.begin().await?;
    let retired = sqlx::query(
        "UPDATE self_role_exchanges SET retired_at=$2,retired_generation=$3,
         settled_at=CASE WHEN outcome_class IS NOT NULL AND settled_at IS NULL
             THEN clock_timestamp() ELSE settled_at END,
         settled_as=CASE WHEN outcome_class IS NOT NULL AND settled_at IS NULL
             THEN $4 ELSE settled_as END
         WHERE event_id=$1 AND retired_at IS NULL AND disposition <> 'pending'",
    )
    .bind(event_id)
    .bind(now)
    .bind(generation)
    .bind(SETTLED_EXPIRED_UNKNOWN)
    .execute(&mut *settlement)
    .await;
    match retired {
        Ok(_) => settlement.commit().await?,
        Err(error) if is_undefined_column(&error) => {
            settlement.rollback().await?;
            warn_ack_legacy_lane();
            sqlx::query(
                "UPDATE self_role_exchanges SET retired_at=$2,retired_generation=$3
                 WHERE event_id=$1 AND retired_at IS NULL AND disposition <> 'pending'",
            )
            .bind(event_id)
            .bind(now)
            .bind(generation)
            .execute(&mut *conn)
            .await?;
        }
        Err(error) => return Err(error.into()),
    }
    let mut query = sqlx::query(
        "UPDATE self_role_audit SET attempted_added_role_ids=$1,attempted_removed_role_ids=$2,
         compensated_added_role_ids=$3,compensated_removed_role_ids=$4,
         unresolved_added_role_ids=$5,unresolved_removed_role_ids=$6,
         exchange_pending=$7 WHERE event_id=$8",
    );
    for field in evidence.effects.encoded().into_iter().skip(2) {
        query = query.bind(field);
    }
    query
        .bind(evidence.exchange_pending)
        .bind(event_id)
        .execute(conn)
        .await?;
    Ok(evidence)
}

type RetirementRow = (String, bool, bool, String, Option<i16>, bool);

fn retired_receipt_evidence(
    mut effects: AuditEffects,
    legacy_pending: bool,
    legacy_added: &[String],
    legacy_removed: &[String],
    receipts: &[RetirementRow],
) -> ReceiptEvidence {
    let unattributed = effects.unresolved_added_role_ids.iter().any(|role| {
        !receipts
            .iter()
            .any(|receipt| receipt.0 == *role && receipt.1)
    }) || effects.unresolved_removed_role_ids.iter().any(|role| {
        !receipts
            .iter()
            .any(|receipt| receipt.0 == *role && !receipt.1)
    });
    for (ids, adding) in [
        (&mut effects.unresolved_added_role_ids, true),
        (&mut effects.unresolved_removed_role_ids, false),
    ] {
        ids.retain(|role| {
            let completed = receipts.iter().any(|receipt| {
                receipt.0 == *role && receipt.1 == adding && !receipt.5 && receipt.3 != "pending"
            });
            let prior_ambiguous = receipts.iter().any(|receipt| {
                receipt.0 == *role
                    && receipt.1 == adding
                    && receipt.5
                    && receipt.3 == "response"
                    && !receipt
                        .4
                        .is_some_and(|status| status == 204 || (400..=499).contains(&status))
            });
            !completed || prior_ambiguous
        });
    }
    for role in legacy_added {
        retain_role(&mut effects.unresolved_added_role_ids, role);
    }
    for role in legacy_removed {
        retain_role(&mut effects.unresolved_removed_role_ids, role);
    }
    let mut evidence = ReceiptEvidence {
        effects,
        exchange_pending: legacy_pending || unattributed,
    };
    for (role, adding, compensating, disposition, status, retired) in receipts {
        merge_receipt_evidence(
            &mut evidence,
            role,
            *adding,
            *compensating,
            disposition,
            *status,
            !*retired,
        );
    }
    evidence
}

// Caller holds the audit lock and has checked every applicable live fence.
// Receipt reads use a new post-lock snapshot. Completion takes no audit lock,
// so a receipt arriving after this read is picked up by a later incorporation;
// observing pending is conservative and never retires unknown work.
async fn incorporate_exchange_evidence(
    conn: &mut PgConnection,
    claim: &EventClaim,
) -> Result<ReceiptEvidence, StoreError> {
    let (fields, pending): (Vec<String>, bool) = sqlx::query_as(
        "SELECT ARRAY[added_role_ids,removed_role_ids,attempted_added_role_ids,
         attempted_removed_role_ids,compensated_added_role_ids,compensated_removed_role_ids,
         unresolved_added_role_ids,unresolved_removed_role_ids],exchange_pending
         FROM self_role_audit WHERE event_id=$1",
    )
    .bind(&claim.event_id)
    .fetch_one(&mut *conn)
    .await?;
    let mut evidence = ReceiptEvidence {
        effects: AuditEffects::decoded(&fields)?,
        exchange_pending: pending,
    };
    let receipts: Vec<(String, bool, bool, String, Option<i16>)> = sqlx::query_as(
        "SELECT role_id,adding,compensating,disposition,response_status
         FROM self_role_exchanges WHERE event_id=$1",
    )
    .bind(&claim.event_id)
    .fetch_all(&mut *conn)
    .await?;
    for (role, adding, compensating, disposition, status) in receipts {
        merge_receipt_evidence(
            &mut evidence,
            &role,
            adding,
            compensating,
            &disposition,
            status,
            true,
        );
    }
    let mut query = sqlx::query(
        "UPDATE self_role_audit SET attempted_added_role_ids=$1,attempted_removed_role_ids=$2,
         compensated_added_role_ids=$3,compensated_removed_role_ids=$4,
         unresolved_added_role_ids=$5,unresolved_removed_role_ids=$6,
         exchange_pending=exchange_pending OR $7 WHERE event_id=$8",
    );
    for field in evidence.effects.encoded().into_iter().skip(2) {
        query = query.bind(field);
    }
    query
        .bind(evidence.exchange_pending)
        .bind(&claim.event_id)
        .execute(conn)
        .await?;
    Ok(evidence)
}

fn merge_receipt_evidence(
    evidence: &mut ReceiptEvidence,
    role: &str,
    adding: bool,
    compensating: bool,
    disposition: &str,
    status: Option<i16>,
    include_uncertainty: bool,
) {
    let effects = &mut evidence.effects;
    let attempted = if adding {
        &mut effects.attempted_added_role_ids
    } else {
        &mut effects.attempted_removed_role_ids
    };
    retain_role(attempted, role);
    if compensating && disposition == "response" && status == Some(204) {
        let compensated = if adding {
            &mut effects.compensated_added_role_ids
        } else {
            &mut effects.compensated_removed_role_ids
        };
        retain_role(compensated, role);
    }
    let definite = disposition == "no_send"
        || (disposition == "response"
            && status.is_some_and(|status| status == 204 || (400..=499).contains(&status)));
    if !definite && include_uncertainty {
        if disposition != "response" {
            evidence.exchange_pending = true;
        }
        let unresolved = if adding {
            &mut effects.unresolved_added_role_ids
        } else {
            &mut effects.unresolved_removed_role_ids
        };
        retain_role(unresolved, role);
    }
}

fn retain_role(ids: &mut Vec<String>, role: &str) {
    ids.push(role.to_owned());
    ids.sort();
    ids.dedup();
}

async fn owns_live_panel(
    conn: &mut PgConnection,
    claim: &PanelClaim,
    now: OffsetDateTime,
) -> Result<bool, StoreError> {
    let (owned,): (bool,) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM self_role_panel_claims WHERE guild_id=$1
         AND member_id=$2 AND panel_id=$3 AND claim_token=$4 AND claim_generation=$5
         AND processing_expires_at > $6)",
    )
    .bind(&claim.key.guild_id)
    .bind(&claim.key.member_id)
    .bind(&claim.key.panel_id)
    .bind(claim.token.expose())
    .bind(claim.generation)
    .bind(now)
    .fetch_one(conn)
    .await?;
    Ok(owned)
}

// Caller holds the event lock (and a panel lock when required) and has checked
// all applicable fences against one post-lock clock. No receipt is fabricated
// for legacy aggregate uncertainty: pre-existing pending/effects stay intact.
async fn insert_role_exchange(
    conn: &mut PgConnection,
    claim: &EventClaim,
    intent: &ExchangeIntent,
) -> Result<ExchangeTicket, StoreError> {
    ensure_exchange_baseline(&mut *conn, &claim.event_id).await?;
    let (exchange_id, receipt_token): (String, String) = sqlx::query_as(
        "INSERT INTO self_role_exchanges
         (event_id,origin_generation,role_id,adding,compensating)
         VALUES ($1,$2,$3,$4,$5) RETURNING exchange_id,receipt_token",
    )
    .bind(&claim.event_id)
    .bind(claim.generation)
    .bind(&intent.role_id)
    .bind(intent.adding)
    .bind(intent.compensating)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE self_role_audit SET exchange_pending=TRUE,repair_complete=FALSE,
         compensating=CASE WHEN outcome='processing' THEN compensating OR $4 ELSE compensating END,
         attempted_added_role_ids=CASE WHEN $3 THEN
             (SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
              FROM jsonb_array_elements_text(attempted_added_role_ids::jsonb || jsonb_build_array($2::text)))
             ELSE attempted_added_role_ids END,
         attempted_removed_role_ids=CASE WHEN NOT $3 THEN
             (SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
              FROM jsonb_array_elements_text(attempted_removed_role_ids::jsonb || jsonb_build_array($2::text)))
             ELSE attempted_removed_role_ids END,
         unresolved_added_role_ids=CASE WHEN $3 THEN
             (SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
              FROM jsonb_array_elements_text(unresolved_added_role_ids::jsonb || jsonb_build_array($2::text)))
             ELSE unresolved_added_role_ids END,
         unresolved_removed_role_ids=CASE WHEN NOT $3 THEN
             (SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
              FROM jsonb_array_elements_text(unresolved_removed_role_ids::jsonb || jsonb_build_array($2::text)))
             ELSE unresolved_removed_role_ids END WHERE event_id=$1",
    )
    .bind(&claim.event_id)
    .bind(&intent.role_id)
    .bind(intent.adding)
    .bind(intent.compensating)
    .execute(conn)
    .await?;
    Ok(ExchangeTicket {
        exchange_id,
        event_id: claim.event_id.clone(),
        origin_generation: claim.generation,
        receipt_token: Secret::new(receipt_token),
    })
}

fn check_repair_scope(claim: &SupersededClaim, panel: &PanelClaim) -> Result<(), StoreError> {
    if claim.audit.guild_id != panel.key.guild_id
        || claim.audit.member_id != panel.key.member_id
        || claim.audit.panel_id != panel.key.panel_id
        || !panel.maintenance
    {
        return Err(StoreError::WrongPanel);
    }
    Ok(())
}

async fn owns_terminal(
    conn: &mut PgConnection,
    claim: &SupersededClaim,
    now: OffsetDateTime,
) -> Result<bool, StoreError> {
    let (owned,): (bool,) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM self_role_audit WHERE event_id=$1
         AND claim_token=$2 AND claim_generation=$3 AND outcome='rejected'
         AND code='superseded_by_later_event' AND NOT repair_complete AND repair_expires_at > $4)",
    )
    .bind(&claim.event.event_id)
    .bind(claim.event.token.expose())
    .bind(claim.event.generation)
    .bind(now)
    .fetch_one(conn)
    .await?;
    Ok(owned)
}

async fn owns_repair_panel(
    conn: &mut PgConnection,
    claim: &PanelClaim,
    now: OffsetDateTime,
) -> Result<bool, StoreError> {
    let (owned,): (bool,) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM self_role_panel_claims WHERE guild_id=$1
         AND member_id=$2 AND panel_id=$3 AND claim_token=$4 AND claim_generation=$5
         AND processing_expires_at > $6 AND target_committed
         AND latest_option_key IS NOT DISTINCT FROM $7)",
    )
    .bind(&claim.key.guild_id)
    .bind(&claim.key.member_id)
    .bind(&claim.key.panel_id)
    .bind(claim.token.expose())
    .bind(claim.generation)
    .bind(now)
    .bind(&claim.target.option_key)
    .fetch_one(conn)
    .await?;
    Ok(owned && claim.target.committed)
}

async fn record_terminal_exchange(
    conn: &mut PgConnection,
    claim: &EventClaim,
    effects: &AuditEffects,
    exchange_pending: Option<bool>,
) -> Result<bool, StoreError> {
    let mut query = sqlx::query(
        "UPDATE self_role_audit SET added_role_ids=$1,removed_role_ids=$2,
         attempted_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(attempted_added_role_ids::jsonb || $3::jsonb)),
         attempted_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(attempted_removed_role_ids::jsonb || $4::jsonb)),
         compensated_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(compensated_added_role_ids::jsonb || $5::jsonb)),
         compensated_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(compensated_removed_role_ids::jsonb || $6::jsonb)),
         unresolved_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM (SELECT value FROM jsonb_array_elements_text($7::jsonb)
                   UNION SELECT role_id FROM self_role_exchanges
                   WHERE event_id=$9 AND retired_at IS NULL AND adding
                       UNION SELECT value FROM self_role_exchange_baselines,
                           LATERAL jsonb_array_elements_text(unresolved_added_role_ids::jsonb)
                       WHERE event_id=$9) pending),
         unresolved_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM (SELECT value FROM jsonb_array_elements_text($8::jsonb)
                   UNION SELECT role_id FROM self_role_exchanges
                   WHERE event_id=$9 AND retired_at IS NULL AND NOT adding
                       UNION SELECT value FROM self_role_exchange_baselines,
                           LATERAL jsonb_array_elements_text(unresolved_removed_role_ids::jsonb)
                       WHERE event_id=$9) pending),
         exchange_pending=COALESCE($12,exchange_pending) OR EXISTS
             (SELECT 1 FROM self_role_exchanges WHERE event_id=$9 AND retired_at IS NULL)
                 OR EXISTS (SELECT 1 FROM self_role_exchange_baselines WHERE event_id=$9 AND legacy_pending),
         repair_complete=FALSE
         WHERE event_id=$9 AND claim_token=$10 AND claim_generation=$11
         AND outcome='rejected' AND code='superseded_by_later_event'",
    );
    for effect in effects.encoded() {
        query = query.bind(effect);
    }
    Ok(query
        .bind(&claim.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(exchange_pending)
        .execute(conn)
        .await?
        .rows_affected()
        == 1)
}

async fn lock_event(conn: &mut PgConnection, claim: &EventClaim) -> Result<(), StoreError> {
    sqlx::query("SELECT event_id FROM self_role_audit WHERE event_id=$1 FOR UPDATE")
        .bind(&claim.event_id)
        .fetch_optional(conn)
        .await?;
    Ok(())
}

async fn lock_panel(conn: &mut PgConnection, claim: &PanelClaim) -> Result<(), StoreError> {
    sqlx::query("SELECT panel_id FROM self_role_panel_claims WHERE guild_id=$1 AND member_id=$2 AND panel_id=$3 FOR UPDATE")
        .bind(&claim.key.guild_id).bind(&claim.key.member_id).bind(&claim.key.panel_id)
        .fetch_optional(conn).await?;
    Ok(())
}

async fn require_settleable_event(
    conn: &mut PgConnection,
    claim: &EventClaim,
    now: OffsetDateTime,
) -> Result<(), StoreError> {
    let pending: Option<(bool,)> = sqlx::query_as(
        "SELECT (exchange_pending OR EXISTS
             (SELECT 1 FROM self_role_exchanges WHERE event_id=$1 AND retired_at IS NULL)
                 OR EXISTS (SELECT 1 FROM self_role_exchange_baselines WHERE event_id=$1 AND legacy_pending))
         FROM self_role_audit WHERE event_id=$1
         AND claim_token=$2 AND claim_generation=$3 AND outcome='processing'
         AND intent_initialized AND processing_expires_at > $4",
    )
    .bind(&claim.event_id)
    .bind(claim.token.expose())
    .bind(claim.generation)
    .bind(now)
    .fetch_optional(conn)
    .await?;
    match pending {
        Some((false,)) => Ok(()),
        Some((true,)) => Err(StoreError::PendingExchange),
        None => Err(StoreError::StaleClaim),
    }
}

// Call only with the panel row locked and time sampled after all needed locks.
async fn set_panel_option(
    conn: &mut PgConnection,
    claim: &PanelClaim,
    option: Option<&str>,
    now: OffsetDateTime,
) -> Result<bool, StoreError> {
    Ok(sqlx::query(
        "UPDATE self_role_panel_claims SET latest_option_key=$7,target_committed=TRUE
         WHERE guild_id=$1 AND member_id=$2 AND panel_id=$3 AND claim_token=$4
         AND claim_generation=$5 AND processing_expires_at > $6",
    )
    .bind(&claim.key.guild_id)
    .bind(&claim.key.member_id)
    .bind(&claim.key.panel_id)
    .bind(claim.token.expose())
    .bind(claim.generation)
    .bind(now)
    .bind(option)
    .execute(conn)
    .await?
    .rows_affected()
        == 1)
}

async fn finish_audit(
    conn: &mut PgConnection,
    row: &SelfRoleAudit,
    claim: &EventClaim,
) -> Result<(), StoreError> {
    if row.event_id != claim.event_id {
        return Err(StoreError::StaleClaim);
    }
    let mut query = sqlx::query(
        "UPDATE self_role_audit SET option_key=$1,role_id=$2,source=$3,operation=$4,
         outcome=$5,code=$6,reason=$7,added_role_ids=$8,removed_role_ids=$9,
         attempted_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(attempted_added_role_ids::jsonb || $10::jsonb)),
         attempted_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(attempted_removed_role_ids::jsonb || $11::jsonb)),
         compensated_added_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(compensated_added_role_ids::jsonb || $12::jsonb)),
         compensated_removed_role_ids=(SELECT COALESCE(jsonb_agg(DISTINCT value ORDER BY value),'[]'::jsonb)::text
             FROM jsonb_array_elements_text(compensated_removed_role_ids::jsonb || $13::jsonb)),
         unresolved_added_role_ids=$14,unresolved_removed_role_ids=$15,processing_expires_at=NULL
         WHERE event_id=$16 AND claim_token=$17 AND claim_generation=$18 AND outcome='processing'
         AND guild_id=$19 AND member_id=$20 AND panel_id=$21 AND source_id=$22
         AND NOT EXISTS (SELECT 1 FROM self_role_exchanges WHERE event_id=$16 AND retired_at IS NULL)
         AND NOT EXISTS (SELECT 1 FROM self_role_exchange_baselines WHERE event_id=$16 AND legacy_pending)",
    )
    .bind(&row.option_key)
    .bind(&row.role_id)
    .bind(row.source.as_str())
    .bind(row.operation.as_str())
    .bind(row.outcome.as_str())
    .bind(&row.code)
    .bind(&row.reason);
    for effect in row.effects.encoded() {
        query = query.bind(effect);
    }
    let changed = query
        .bind(&row.event_id)
        .bind(claim.token.expose())
        .bind(claim.generation)
        .bind(&row.guild_id)
        .bind(&row.member_id)
        .bind(&row.panel_id)
        .bind(&row.source_id)
        .execute(conn)
        .await?
        .rows_affected();
    if changed != 1 {
        return Err(StoreError::StaleClaim);
    }
    Ok(())
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    #[test]
    fn retirement_preserves_legacy_overlap_and_ambiguous_effects() {
        for adding in [false, true] {
            for compensating in [false, true] {
                for (disposition, status, ambiguous) in [
                    ("no_send", None, false),
                    ("response", Some(204), false),
                    ("response", Some(403), false),
                    ("response", Some(429), false),
                    ("response", Some(500), true),
                    ("response", Some(302), true),
                    ("response", Some(200), true),
                ] {
                    let mut effects = AuditEffects::default();
                    let unresolved = if adding {
                        &mut effects.unresolved_added_role_ids
                    } else {
                        &mut effects.unresolved_removed_role_ids
                    };
                    unresolved.push("101".into());
                    let completed = (
                        "101".into(),
                        adding,
                        compensating,
                        disposition.into(),
                        status,
                        false,
                    );
                    let pending = ("101".into(), adding, false, "pending".into(), None, false);
                    let evidence = retired_receipt_evidence(
                        effects.clone(),
                        false,
                        &[],
                        &[],
                        std::slice::from_ref(&completed),
                    );
                    assert!(!evidence.exchange_pending);
                    let unresolved = if adding {
                        &evidence.effects.unresolved_added_role_ids
                    } else {
                        &evidence.effects.unresolved_removed_role_ids
                    };
                    assert_eq!(unresolved.contains(&"101".into()), ambiguous);
                    let compensated = if adding {
                        &evidence.effects.compensated_added_role_ids
                    } else {
                        &evidence.effects.compensated_removed_role_ids
                    };
                    assert_eq!(
                        compensated.contains(&"101".into()),
                        compensating && status == Some(204)
                    );
                    let overlap = retired_receipt_evidence(
                        effects.clone(),
                        false,
                        &[],
                        &[],
                        &[completed.clone(), pending],
                    );
                    assert!(overlap.exchange_pending);
                    assert!(if adding {
                        &overlap.effects.unresolved_added_role_ids
                    } else {
                        &overlap.effects.unresolved_removed_role_ids
                    }
                    .contains(&"101".into()));
                    let legacy = ["101".into()];
                    let inherited = retired_receipt_evidence(
                        effects,
                        true,
                        if adding { &legacy } else { &[] },
                        if adding { &[] } else { &legacy },
                        std::slice::from_ref(&completed),
                    );
                    assert!(inherited.exchange_pending);
                    assert!(if adding {
                        &inherited.effects.unresolved_added_role_ids
                    } else {
                        &inherited.effects.unresolved_removed_role_ids
                    }
                    .contains(&"101".into()));
                    let mut retired = completed;
                    retired.5 = true;
                    assert_eq!(
                        retired_receipt_evidence(
                            evidence.effects.clone(),
                            false,
                            &[],
                            &[],
                            &[retired.clone()]
                        ),
                        evidence,
                    );
                    let observed = retired_receipt_evidence(
                        AuditEffects::default(),
                        false,
                        &[],
                        &[],
                        &[retired],
                    );
                    assert!(!observed.exchange_pending);
                    assert!(observed.effects.unresolved_added_role_ids.is_empty());
                    assert!(observed.effects.unresolved_removed_role_ids.is_empty());
                }
            }
        }
        let ambiguous = (
            "101".into(),
            true,
            false,
            "response".into(),
            Some(500),
            true,
        );
        let no_send = ("101".into(), true, false, "no_send".into(), None, false);
        let effects = AuditEffects {
            unresolved_added_role_ids: vec!["101".into(), "999".into()],
            ..AuditEffects::default()
        };
        let evidence = retired_receipt_evidence(effects, false, &[], &[], &[ambiguous, no_send]);
        assert!(evidence.exchange_pending);
        assert_eq!(evidence.effects.unresolved_added_role_ids, ["101", "999"]);
    }
}
