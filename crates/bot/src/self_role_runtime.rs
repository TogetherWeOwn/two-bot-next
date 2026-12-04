//! Claim admission and immutable planning for the shared command runtime.
//!
//! This feature service does not own a router, listener or HTTP client. The
//! command runtime will compose it with its existing ActionExecutor. Gateway
//! registration remains disabled until execution/repair acceptance lands.

use std::{
    collections::HashSet,
    future::Future,
    hash::BuildHasher,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use tracing::warn;
use two_bot_core::self_roles::{
    event_order_from_snowflake, plan_select_delta, plan_self_role_change, PanelMode, PlanRejection,
    RoleOperation, SafeRefusal, SelfRolePanel, SelfRolePlan, SettledOutcome,
};
use two_bot_cutover::self_role_store::{
    AuditEffects, EventClaim, ExchangeIntent, ExchangeReceipt, ExchangeTicket, PanelClaim,
    PanelClaimResult, PanelKey, RecoverableAudit, SelfRoleAudit, SelfRoleStore, StoreError,
    SupersededClaim,
};
use two_bot_discord::{
    executor::self_roles::{RoleExchange, SelfRoleRestError, SelfRoleSnapshot},
    ActionExecutor,
};

#[cfg(not(test))]
const STORE_TIMEOUT: Duration = Duration::from_secs(5);
// Shared CI databases can stall for seconds; fixtures assert state, not latency.
#[cfg(test)]
const STORE_TIMEOUT: Duration = Duration::from_secs(60);
const LANE_WAIT: Duration = Duration::from_secs(20);
const LANE_BACKOFF: Duration = Duration::from_millis(100);

/// Process-wide contention sequence: every Busy sleep draws a fresh seed so
/// simultaneous contenders — and consecutive retries of one claimant — spread
/// across the jitter window instead of retrying in lockstep.
static CONTENTION_SEED_SEQ: AtomicU64 = AtomicU64::new(0x9E3779B97F4A7C15);

/// Fresh seed for one Busy sleep on `key` at contention `retry`.
///
/// Mixes the panel identity (contenders for different panels differ), the
/// retry count (one claimant's consecutive sleeps differ), a process-wide
/// sequence (simultaneous contenders differ) and fresh `RandomState` keys
/// (processes differ). Call sites must pass the result straight through —
/// never a fixed seed, or the lockstep returns.
fn contention_seed(key: &PanelKey, retry: u32) -> u64 {
    let seq = CONTENTION_SEED_SEQ.fetch_add(1, Ordering::Relaxed);
    std::collections::hash_map::RandomState::new().hash_one((
        &key.guild_id,
        &key.member_id,
        &key.panel_id,
        retry,
        seq,
    ))
}

#[derive(Debug, Clone)]
pub(crate) enum Selection {
    Button { option_key: String },
    Select { option_keys: Vec<String> },
    Reaction { option_key: String, remove: bool },
}

impl Selection {
    fn source(&self) -> PanelMode {
        match self {
            Self::Button { .. } => PanelMode::Button,
            Self::Select { .. } => PanelMode::Select,
            Self::Reaction { .. } => PanelMode::Reaction,
        }
    }

    fn option_key(&self) -> Option<&str> {
        match self {
            Self::Button { option_key } | Self::Reaction { option_key, .. } => Some(option_key),
            Self::Select { option_keys } => option_keys.first().map(String::as_str),
        }
    }

    fn operation(&self, exclusive: bool) -> RoleOperation {
        match self {
            Self::Reaction { remove: true, .. } => RoleOperation::Remove,
            Self::Button { .. } | Self::Reaction { .. } if !exclusive => RoleOperation::Add,
            _ => RoleOperation::Replace,
        }
    }

    fn plan(
        &self,
        panel: &SelfRolePanel,
        held: &HashSet<String>,
    ) -> Result<SelfRolePlan, PlanRejection> {
        if self.source() != panel.mode {
            return Err(PlanRejection::WrongSource {
                panel_id: panel.id.clone(),
                expected: panel.mode,
                received: self.source(),
            });
        }
        match self {
            Self::Button { option_key } => {
                plan_self_role_change(panel, option_key, held, PanelMode::Button, false)
            }
            Self::Reaction { option_key, remove } => {
                plan_self_role_change(panel, option_key, held, PanelMode::Reaction, *remove)
            }
            Self::Select { option_keys } => {
                let desired = option_keys
                    .iter()
                    .map(|key| {
                        panel
                            .options
                            .iter()
                            .find(|option| &option.key == key)
                            .map(|option| option.role_id.clone())
                            .ok_or_else(|| PlanRejection::UnknownOption {
                                panel_id: panel.id.clone(),
                                option_key: key.clone(),
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                plan_select_delta(panel, held, &desired)
            }
        }
    }
}

/// The adapter mints a reaction delivery id/order once, before detached work.
/// A retry must reuse both; interaction orders come from the signed snowflake.
#[derive(Debug, Clone)]
pub(crate) struct SelfRoleRequest {
    pub event_id: String,
    pub event_order: String,
    pub guild_id: String,
    pub member_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub selection: Selection,
}

/// Scalar diagnostics only. Store/provider detail and claim tokens never escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreErrorKind {
    Timeout,
    Database,
    /// Receipt completion matched zero rows: the database answered
    /// successfully but token, generation or disposition did not match.
    /// Deliberately not `Stale` and not `Database`.
    UnmatchedReceipt,
}

#[derive(Debug)]
pub(crate) enum RuntimeError {
    Store(StoreErrorKind),
    Rest(SelfRoleRestError),
    CatalogueChanged,
    Stale,
    InvalidSnapshot,
    PendingExchange,
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Store(_) => "self-role store operation failed",
            Self::Rest(_) => "self-role REST operation failed",
            Self::CatalogueChanged => "self-role catalogue changed",
            Self::Stale => "self-role claim is stale",
            Self::InvalidSnapshot => "self-role snapshot is invalid",
            Self::PendingExchange => "self-role exchange is pending",
        })
    }
}

impl std::error::Error for RuntimeError {}

async fn store_io<T>(
    operation: impl Future<Output = Result<T, StoreError>>,
) -> Result<T, RuntimeError> {
    tokio::time::timeout(STORE_TIMEOUT, operation)
        .await
        .map_err(|_| RuntimeError::Store(StoreErrorKind::Timeout))?
        .map_err(|error| match error {
            StoreError::CatalogueChanged => RuntimeError::CatalogueChanged,
            StoreError::StaleClaim => RuntimeError::Stale,
            StoreError::PendingExchange => RuntimeError::PendingExchange,
            _ => RuntimeError::Store(StoreErrorKind::Database),
        })
}

async fn release_lane_or_warn(store: &SelfRoleStore, lane: &PanelClaim, event_id: &str) {
    match store_io(store.release_panel_claim(lane)).await {
        Ok(true) => {}
        Ok(false) => warn!(
            event_id = %event_id,
            "self-role panel claim release matched no current claim"
        ),
        Err(error) => warn!(?error, event_id = %event_id, "self-role panel claim release failed"),
    }
}

/// Renewal is concurrent with REST/pacing/pool waits. Failure latches a shared
/// stop flag; it does not cancel an in-flight remote mutation or invent success.
/// Drop aborts the task, including on cancellation of the surrounding operation.
struct LeaseKeeper(RenewalTask);

// Preserve explicit aborts by settlement/repair owners, including inert keepers.
struct RenewalTask(Option<tokio::task::JoinHandle<()>>);

impl RenewalTask {
    fn abort(&self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

#[derive(Debug)]
pub(crate) struct KeeperClaimError;

impl std::fmt::Display for KeeperClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a renewal keeper requires exactly one claim")
    }
}

impl std::error::Error for KeeperClaimError {}

impl LeaseKeeper {
    fn terminal(store: SelfRoleStore, claim: SupersededClaim, lost: Arc<AtomicBool>) -> Self {
        Self(RenewalTask(Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(claim.renew_after_ms())).await;
                if !matches!(
                    store_io(store.renew_superseded_claim(&claim)).await,
                    Ok(true)
                ) {
                    lost.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }))))
    }

    fn start(
        store: SelfRoleStore,
        event: Option<EventClaim>,
        panel: Option<PanelClaim>,
        lost: Arc<AtomicBool>,
    ) -> Self {
        match Self::try_start(store, event, panel, lost.clone()) {
            Ok(keeper) => keeper,
            Err(_) => {
                // Legacy callers cannot return a construction error. Fail closed
                // synchronously, without spawning an unobserved renewal task.
                lost.store(true, Ordering::SeqCst);
                Self(RenewalTask(None))
            }
        }
    }

    pub(crate) fn try_start(
        store: SelfRoleStore,
        event: Option<EventClaim>,
        panel: Option<PanelClaim>,
        lost: Arc<AtomicBool>,
    ) -> Result<Self, KeeperClaimError> {
        enum Claim {
            Event(EventClaim),
            Panel(PanelClaim),
        }
        let (claim, renew_after_ms) = match (event, panel) {
            (Some(event), None) => {
                let interval = event.renew_after_ms;
                (Claim::Event(event), interval)
            }
            (None, Some(panel)) => {
                let interval = panel.renew_after_ms;
                (Claim::Panel(panel), interval)
            }
            _ => return Err(KeeperClaimError),
        };
        Ok(Self(RenewalTask(Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(renew_after_ms)).await;
                let result = match &claim {
                    Claim::Event(event) => store_io(store.renew_claim(event)).await,
                    Claim::Panel(panel) => store_io(store.renew_panel_claim(panel)).await,
                };
                if !matches!(result, Ok(true)) {
                    lost.store(true, Ordering::SeqCst);
                    return;
                }
            }
        })))))
    }
}

impl Drop for LeaseKeeper {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) enum Admission {
    Duplicate,
    Ignored,
    Rejected(&'static str),
    Ready(Box<PreparedSelfRole>),
}

/// Retained through execution and final settlement. Neither lease renewal task
/// can outlive this owner. Remaining mutations are computed against the fresh
/// member, while the intended outcome is computed against the immutable before.
pub(crate) struct PreparedSelfRole {
    pub audit: SelfRoleAudit,
    pub event: EventClaim,
    pub panel: Option<PanelClaim>,
    pub plan: SelfRolePlan,
    pub remaining: SelfRolePlan,
    pub snapshot: SelfRoleSnapshot,
    store: SelfRoleStore,
    lost: Arc<AtomicBool>,
    _event_keeper: LeaseKeeper,
    _panel_keeper: Option<LeaseKeeper>,
}

impl PreparedSelfRole {
    pub async fn owns(&self) -> Result<bool, RuntimeError> {
        if self.lost.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if !store_io(self.store.owns_claim(&self.event)).await? {
            return Ok(false);
        }
        if let Some(panel) = &self.panel {
            if !store_io(self.store.owns_panel_claim(panel)).await? {
                return Ok(false);
            }
        }
        Ok(!self.lost.load(Ordering::SeqCst))
    }
}

/// Execution alone is not settlement. The caller must still atomically publish
/// the final audit/target, or reconcile a stale exclusive worker before replying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Execution {
    Applied,
    Compensated,
}

/// Stale-worker repair is authorized by a NEW maintenance lane, never by the
/// expired event or its old panel fence. It retains the committed chronology.
struct RepairLease {
    claim: PanelClaim,
    lost: Arc<AtomicBool>,
    _keeper: LeaseKeeper,
}

/// Restarted terminal repair is not a fabricated successful-change plan. The
/// rejected audit only supplies evidence; the fresh lane supplies its target.
struct TerminalRepair {
    claim: SupersededClaim,
    effects: AuditEffects,
    pending: bool,
    lost: Arc<AtomicBool>,
    _keeper: LeaseKeeper,
}

impl TerminalRepair {
    async fn owns(&self, store: &SelfRoleStore, lane: &RepairLease) -> Result<bool, RuntimeError> {
        if self.lost.load(Ordering::SeqCst) || lane.lost.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let owned = store_io(store.owns_superseded_repair(&self.claim, &lane.claim)).await?;
        Ok(owned && !self.lost.load(Ordering::SeqCst) && !lane.lost.load(Ordering::SeqCst))
    }

    fn observe(&mut self, held: &HashSet<String>) {
        let added = self.effects.unresolved_added_role_ids.clone();
        let removed = self.effects.unresolved_removed_role_ids.clone();
        observe_effects(
            &mut self.effects,
            &self.claim.audit().pre_mutation_role_ids,
            held,
        );
        if self.pending {
            self.effects.unresolved_added_role_ids = added;
            self.effects.unresolved_removed_role_ids = removed;
        }
    }
}

struct PreparedPlans {
    snapshot: SelfRoleSnapshot,
    original: SelfRolePlan,
    remaining: SelfRolePlan,
}

pub(crate) struct SelfRoleRuntime {
    pub store: SelfRoleStore,
    pub executor: ActionExecutor,
    pub guild_id: String,
    pub bot_id: String,
}

impl SelfRoleRuntime {
    /// Bounded convergence using singular operations. All reads and sends share
    /// the existing executor. A recovered rollback never resumes the old target.
    /// Keep processing claims on infrastructure/stale failures for recovery.
    pub async fn execute(
        &self,
        prepared: &mut PreparedSelfRole,
        panel: &SelfRolePanel,
    ) -> Result<Execution, RuntimeError> {
        if prepared.audit.guild_id != self.guild_id
            || prepared.audit.panel_id != panel.id
            || prepared.audit.source_id != panel.message_id
            || !prepared.event.intent_initialized
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        if prepared.event.exchange_pending {
            // A crashed/timeout exchange must not resume the original intention
            // or become settled success just because a later read looks right.
            prepared.event.compensating = true;
            self.checkpoint(prepared).await?;
        }
        // At most one remove and add per option in each phase. A moving external
        // target cannot keep an event in an unbounded mutation/retry loop.
        for _ in 0..(panel.options.len() * 4 + 2) {
            if !prepared.owns().await? {
                return Err(RuntimeError::Stale);
            }
            let snapshot = self
                .executor
                .fetch_self_role_snapshot(&self.guild_id, &prepared.audit.member_id, &self.bot_id)
                .await
                .map_err(RuntimeError::Rest)?;
            if !prepared.owns().await? {
                return Err(RuntimeError::Stale);
            }
            observe_prepared(prepared, &snapshot.member_role_ids);
            self.checkpoint(prepared).await?;
            let offered: Vec<_> = panel.options.iter().map(|o| o.role_id.clone()).collect();
            if snapshot.member_is_bot
                || snapshot.validate(&self.guild_id, panel, &offered).is_some()
            {
                prepared.event.compensating = true;
                self.checkpoint(prepared).await?;
                return Err(RuntimeError::Rest(SelfRoleRestError::Snapshot));
            }
            let target = if prepared.event.compensating {
                &prepared.event.pre_mutation_role_ids
            } else {
                &prepared.event.desired_role_ids
            };
            if target.iter().any(|id| !offered.contains(id)) {
                return Err(RuntimeError::InvalidSnapshot);
            }
            let remaining =
                convergence_plan(panel, &prepared.audit, &snapshot.member_role_ids, target)?;
            prepared.remaining = remaining;
            prepared.snapshot = snapshot;
            let next = prepared
                .remaining
                .remove_role_ids
                .first()
                .map(|id| (id.clone(), false))
                .or_else(|| {
                    prepared
                        .remaining
                        .add_role_ids
                        .first()
                        .map(|id| (id.clone(), true))
                });
            let Some((role, add)) = next else {
                return Ok(if prepared.event.compensating {
                    Execution::Compensated
                } else {
                    Execution::Applied
                });
            };
            self.execute_step(prepared, &role, add).await?;
        }
        prepared.event.compensating = true;
        self.checkpoint(prepared).await?;
        Err(RuntimeError::Rest(SelfRoleRestError::Ambiguous))
    }

    async fn checkpoint(&self, prepared: &mut PreparedSelfRole) -> Result<(), RuntimeError> {
        let stored = store_io(self.store.checkpoint_exchange(
            &prepared.event,
            &prepared.audit.effects,
            prepared.event.compensating,
            Some(prepared.event.exchange_pending),
        ))
        .await?;
        if !stored {
            // A later panel event may have rejected this audit while its remote
            // exchange was in flight. Evidence is allowed; more sends are not.
            store_io(self.store.record_superseded_exchange(
                &prepared.event,
                &prepared.audit.effects,
                Some(prepared.event.exchange_pending),
            ))
            .await?;
            return Err(RuntimeError::Stale);
        }
        let evidence = store_io(
            self.store
                .retire_role_receipts(&prepared.event, prepared.panel.as_ref()),
        )
        .await?
        .ok_or(RuntimeError::Stale)?;
        prepared.audit.effects = evidence.effects;
        prepared.event.effects = prepared.audit.effects.clone();
        prepared.event.exchange_pending = evidence.exchange_pending;
        Ok(())
    }

    async fn record_evidence(
        &self,
        event: &EventClaim,
        effects: &AuditEffects,
        compensating: bool,
        pending: bool,
    ) -> Result<bool, RuntimeError> {
        if store_io(
            self.store
                .checkpoint_exchange(event, effects, compensating, Some(pending)),
        )
        .await?
        {
            return Ok(true);
        }
        store_io(
            self.store
                .record_superseded_exchange(event, effects, Some(pending)),
        )
        .await
    }

    /// A receipt is a sender fact, not current ownership. Persist it before any
    /// aggregate checkpoint can fail after generation transfer. Cancellation or
    /// receipt-write failure leaves the durable ticket unresolved, never no-send.
    /// A journaled send with no received response (timeout/transport loss) is
    /// not a receipt, but the timeout is recorded so the pending ticket stops
    /// being invisible. A lost race (a receipt landed first), an already
    /// settled ticket, or a pre-migration database simply records nothing.
    async fn complete_step_receipt(
        &self,
        ticket: &ExchangeTicket,
        exchange: &Result<RoleExchange, SelfRoleRestError>,
    ) -> Result<(), RuntimeError> {
        if let Some(receipt) = step_receipt(exchange) {
            if !store_io(self.store.complete_role_exchange(ticket, receipt)).await? {
                return Err(RuntimeError::Store(StoreErrorKind::UnmatchedReceipt));
            }
        } else if exchange.is_ok() {
            if let Err(error) = store_io(
                self.store
                    .note_ambiguous_outcome(ticket, "timeout_no_response"),
            )
            .await
            {
                // The journaled ticket already records pending uncertainty.
                warn!(?error, "self-role timeout outcome note failed");
            }
        }
        Ok(())
    }

    async fn execute_step(
        &self,
        prepared: &mut PreparedSelfRole,
        role: &str,
        add: bool,
    ) -> Result<(), RuntimeError> {
        let compensating = prepared.event.compensating;
        let prior_pending = prepared.event.exchange_pending;
        let prior_effects = prepared.audit.effects.clone();
        let mut attempted = prior_effects.clone();
        mark_attempt(&mut attempted, role, add);
        let journaled = AtomicBool::new(false);
        let ticket = tokio::sync::OnceCell::new();
        // Journal AFTER pacing; fence again after the database wait. A crash
        // after journal cannot be distinguished from an unknown in-flight send.
        let exchange = self
            .executor
            .self_role_step_journaled(
                &self.guild_id,
                &prepared.audit.member_id,
                role,
                add,
                || async {
                    prepared
                        .owns()
                        .await
                        .map_err(|_| SelfRoleRestError::StaleClaim)
                },
                || async {
                    let intent = ExchangeIntent {
                        role_id: role.into(),
                        adding: add,
                        compensating,
                    };
                    let receipt = store_io(self.store.journal_role_exchange(
                        &prepared.event,
                        prepared.panel.as_ref(),
                        &intent,
                    ))
                    .await
                    .map_err(|_| SelfRoleRestError::StaleClaim)?
                    .ok_or(SelfRoleRestError::StaleClaim)?;
                    ticket
                        .set(receipt)
                        .map_err(|_| SelfRoleRestError::StaleClaim)?;
                    journaled.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await;
        if let Some(ticket) = ticket.get() {
            self.complete_step_receipt(ticket, &exchange).await?;
        }
        let exchange = match exchange {
            Ok(exchange) => exchange,
            Err(error) => {
                if journaled.load(Ordering::SeqCst) {
                    // The shared step returns Err only BEFORE send. Retain send
                    // intent history but do not invent remote uncertainty here.
                    resolve_attempt(
                        &mut attempted,
                        &prepared.audit.effects,
                        prior_pending,
                        role,
                        add,
                    );
                    prepared.audit.effects = attempted;
                    self.record_evidence(
                        &prepared.event,
                        &prepared.audit.effects,
                        compensating,
                        prior_pending,
                    )
                    .await?;
                }
                return Err(if error == SelfRoleRestError::StaleClaim {
                    RuntimeError::Stale
                } else {
                    RuntimeError::Rest(error)
                });
            }
        };
        prepared.audit.effects = attempted;
        // A later acknowledged rollback cannot erase an earlier unknown send.
        prepared.event.exchange_pending = prior_pending || !exchange.response_received;
        match exchange.result {
            Ok(()) => {
                resolve_attempt(
                    &mut prepared.audit.effects,
                    &prior_effects,
                    prior_pending,
                    role,
                    add,
                );
                if add {
                    prepared.snapshot.member_role_ids.insert(role.into());
                } else {
                    prepared.snapshot.member_role_ids.remove(role);
                }
                let held = prepared.snapshot.member_role_ids.clone();
                observe_prepared(prepared, &held);
                if compensating {
                    let restored = if add {
                        &mut prepared.audit.effects.compensated_added_role_ids
                    } else {
                        &mut prepared.audit.effects.compensated_removed_role_ids
                    };
                    push_role(restored, role);
                }
            }
            Err(SelfRoleRestError::Ambiguous) => {} // retain unresolved intent
            Err(_) => resolve_attempt(
                &mut prepared.audit.effects,
                &prior_effects,
                prior_pending,
                role,
                add,
            ),
        }
        if exchange.owned_after && exchange.result.is_err() {
            prepared.event.compensating = true;
        }
        self.checkpoint(prepared).await?;
        if !exchange.owned_after || !prepared.owns().await? {
            return Err(RuntimeError::Stale);
        }
        if compensating {
            exchange.result.map_err(RuntimeError::Rest)?;
        }
        Ok(())
    }

    /// Verify observed convergence again, then publish audit and exclusive
    /// target in one live, locked transaction. A provisional result is not a
    /// reply, and no snapshot can clear an interrupted exchange's uncertainty.
    pub async fn settle(
        &self,
        prepared: &mut PreparedSelfRole,
        panel: &SelfRolePanel,
        execution: Execution,
    ) -> Result<SettledOutcome, RuntimeError> {
        if prepared.audit.guild_id != self.guild_id
            || prepared.audit.panel_id != panel.id
            || prepared.audit.source_id != panel.message_id
            || !prepared.event.intent_initialized
            || (prepared.event.compensating != (execution == Execution::Compensated))
            || (panel.exclusive != prepared.panel.is_some())
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        if prepared.event.exchange_pending {
            return Err(RuntimeError::PendingExchange);
        }
        if !prepared.owns().await? {
            return Err(RuntimeError::Stale);
        }
        let snapshot = self
            .executor
            .fetch_self_role_snapshot(&self.guild_id, &prepared.audit.member_id, &self.bot_id)
            .await
            .map_err(RuntimeError::Rest)?;
        if !prepared.owns().await? {
            return Err(RuntimeError::Stale);
        }
        let offered: Vec<_> = panel.options.iter().map(|o| o.role_id.clone()).collect();
        let target = if prepared.event.compensating {
            &prepared.event.pre_mutation_role_ids
        } else {
            &prepared.event.desired_role_ids
        };
        if snapshot.member_is_bot || snapshot.validate(&self.guild_id, panel, &offered).is_some() {
            return Err(RuntimeError::InvalidSnapshot);
        }
        let remaining =
            convergence_plan(panel, &prepared.audit, &snapshot.member_role_ids, target)?;
        if !remaining.add_role_ids.is_empty() || !remaining.remove_role_ids.is_empty() {
            return Err(RuntimeError::InvalidSnapshot);
        }
        let option = if panel.exclusive {
            match target.as_slice() {
                [] => None,
                [role] => Some(
                    panel
                        .options
                        .iter()
                        .find(|o| &o.role_id == role)
                        .ok_or(RuntimeError::InvalidSnapshot)?
                        .key
                        .clone(),
                ),
                _ => return Err(RuntimeError::InvalidSnapshot),
            }
        } else {
            None
        };
        observe_prepared(prepared, &snapshot.member_role_ids);
        let outcome = if execution == Execution::Compensated {
            prepared.audit.code = Some("compensated".into());
            SettledOutcome::Rejected
        } else {
            prepared.plan.outcome
        };
        prepared.audit.outcome = outcome;
        let settled = if let Some(lane) = &mut prepared.panel {
            store_io(self.store.finish_audit_and_set_panel_option(
                &prepared.audit,
                &prepared.event,
                lane,
                option.as_deref(),
            ))
            .await?
        } else {
            store_io(
                self.store
                    .finish_owned_audit(&prepared.audit, &prepared.event),
            )
            .await?;
            true
        };
        if !settled {
            return Err(RuntimeError::Stale);
        }
        // The write above is authoritative. Release failure must not falsely
        // turn an already committed success into a rejected audit/user reply.
        if let Some(lane) = &prepared.panel {
            release_lane_or_warn(&self.store, lane, &prepared.audit.event_id).await;
        }
        prepared._event_keeper.0.abort();
        prepared._panel_keeper.take();
        Ok(outcome)
    }

    /// Audit a simulation without executing or committing the proposed target.
    /// A recovered mutation must never be disguised as a fresh dry run.
    pub async fn settle_dry_run(
        &self,
        prepared: &mut PreparedSelfRole,
        panel: &SelfRolePanel,
    ) -> Result<(), RuntimeError> {
        if prepared.audit.guild_id != self.guild_id
            || prepared.audit.panel_id != panel.id
            || prepared.audit.source_id != panel.message_id
            || !prepared.event.intent_initialized
            || (panel.exclusive != prepared.panel.is_some())
            || prepared.event.compensating
            || prepared.audit.effects != AuditEffects::default()
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        if prepared.event.exchange_pending {
            return Err(RuntimeError::PendingExchange);
        }
        if !prepared.owns().await? {
            return Err(RuntimeError::Stale);
        }
        prepared.audit.outcome = SettledOutcome::Rejected;
        prepared.audit.code = Some("dry_run".into());
        store_io(
            self.store
                .finish_owned_audit(&prepared.audit, &prepared.event),
        )
        .await?;
        // Keep the last actual committed target, not the simulated intention.
        if let Some(lane) = &prepared.panel {
            release_lane_or_warn(&self.store, lane, &prepared.audit.event_id).await;
        }
        prepared._event_keeper.0.abort();
        prepared._panel_keeper.take();
        Ok(())
    }

    /// Stop this owner without settling unresolved work. Fenced lane release
    /// cannot retire a different worker; the processing audit remains durable.
    pub async fn park(&self, prepared: &mut PreparedSelfRole) {
        prepared._event_keeper.0.abort();
        prepared._panel_keeper.take();
        if let Some(lane) = &prepared.panel {
            release_lane_or_warn(&self.store, lane, &prepared.audit.event_id).await;
        }
    }

    /// Hand stale work to a freshly claimed terminal evidence owner and a new
    /// maintenance lane. Never borrow old processing authority/volatile effects,
    /// restore obsolete intent, or reinterpret an uncommitted null as empty.
    pub async fn reconcile_stale(
        &self,
        prepared: &mut PreparedSelfRole,
        panel: &SelfRolePanel,
    ) -> Result<(), RuntimeError> {
        if !panel.exclusive
            || prepared.audit.guild_id != self.guild_id
            || prepared.audit.panel_id != panel.id
            || prepared.audit.source_id != panel.message_id
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        if prepared.owns().await? {
            return Err(RuntimeError::InvalidSnapshot);
        }
        // Stop the old keepers before safely releasing only our old fence.
        prepared._event_keeper.0.abort();
        prepared._panel_keeper.take();
        let old = prepared
            .panel
            .as_ref()
            .ok_or(RuntimeError::InvalidSnapshot)?;
        store_io(self.store.release_panel_claim(old)).await?;
        // Only immutable metadata crosses this handoff. The typed acquisition
        // reloads persisted evidence and rotates ownership; the old event/lane
        // cannot journal a repair or clear its own completed receipt provenance.
        let candidate = RecoverableAudit {
            event_id: prepared.audit.event_id.clone(),
            event_order: prepared.audit.event_order.clone(),
            guild_id: prepared.audit.guild_id.clone(),
            member_id: prepared.audit.member_id.clone(),
            panel_id: prepared.audit.panel_id.clone(),
            source_id: prepared.audit.source_id.clone(),
            option_key: prepared.audit.option_key.clone(),
            role_id: prepared.audit.role_id.clone(),
            source: prepared.audit.source,
            operation: prepared.audit.operation,
        };
        if self.recover_terminal(&candidate, panel).await? {
            Ok(())
        } else {
            // Processing, already-owned and completed rows grant no fresh repair
            // authority. Leave them to their existing owner/discovery lifecycle.
            Err(RuntimeError::Stale)
        }
    }

    pub async fn terminal_candidates(
        &self,
        panel: &SelfRolePanel,
        limit: usize,
    ) -> Result<Vec<RecoverableAudit>, RuntimeError> {
        if !panel.exclusive {
            return Ok(vec![]);
        }
        store_io(self.store.superseded_audits(
            &self.guild_id,
            &panel.id,
            &panel.message_id,
            panel.mode,
            limit,
        ))
        .await
    }

    /// Terminal repair never executes the superseded input, replies success, or
    /// publishes a target. Dry-run callers must not enter this mutation path.
    /// Both renewal tasks are retained by this awaited owner; cancellation leaves
    /// journaled uncertainty intact and falls back to lease expiry.
    pub async fn recover_terminal(
        &self,
        candidate: &RecoverableAudit,
        panel: &SelfRolePanel,
    ) -> Result<bool, RuntimeError> {
        if !panel.exclusive
            || candidate.guild_id != self.guild_id
            || candidate.panel_id != panel.id
            || candidate.source_id != panel.message_id
            || candidate.source != panel.mode
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        let Some(claim) = store_io(self.store.claim_superseded_audit(candidate)).await? else {
            return Ok(false);
        };
        let offered: Vec<_> = panel.options.iter().map(|o| o.role_id.clone()).collect();
        let audit = claim.audit();
        if !claim.intent_initialized()
            || [
                &audit.desired_role_ids,
                &audit.pre_mutation_role_ids,
                &audit.effects.added_role_ids,
                &audit.effects.removed_role_ids,
                &audit.effects.attempted_added_role_ids,
                &audit.effects.attempted_removed_role_ids,
                &audit.effects.compensated_added_role_ids,
                &audit.effects.compensated_removed_role_ids,
                &audit.effects.unresolved_added_role_ids,
                &audit.effects.unresolved_removed_role_ids,
            ]
            .iter()
            .any(|ids| ids.iter().any(|id| !offered.contains(id)))
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        let lost = Arc::new(AtomicBool::new(false));
        let keeper = LeaseKeeper::terminal(self.store.clone(), claim.clone(), lost.clone());
        let mut owner = TerminalRepair {
            effects: claim.audit().effects.clone(),
            pending: claim.exchange_pending(),
            claim,
            lost: lost.clone(),
            _keeper: keeper,
        };
        let key = PanelKey {
            guild_id: candidate.guild_id.clone(),
            member_id: candidate.member_id.clone(),
            panel_id: panel.id.clone(),
        };
        let deadline = tokio::time::Instant::now() + LANE_WAIT;
        // The jittered sleeps stay within the local base; trip if the shared const drifts.
        debug_assert_eq!(two_bot::lane_jitter::LANE_BACKOFF_BASE, LANE_BACKOFF);
        let mut contention: u32 = 0;
        let lane = loop {
            if owner.lost.load(Ordering::SeqCst)
                || !store_io(self.store.owns_superseded_claim(&owner.claim)).await?
            {
                return Err(RuntimeError::Stale);
            }
            match store_io(self.store.claim_panel(&key, None)).await? {
                PanelClaimResult::Acquired(claim) => break claim,
                PanelClaimResult::Busy if tokio::time::Instant::now() < deadline => {
                    let backoff = two_bot::lane_jitter::lane_backoff_jittered(
                        contention,
                        contention_seed(&key, contention),
                    );
                    contention = contention.saturating_add(1);
                    tokio::time::sleep(backoff).await;
                }
                _ => return Err(RuntimeError::Stale),
            }
        };
        let keeper = LeaseKeeper::start(self.store.clone(), None, Some(lane.clone()), lost.clone());
        let lane = RepairLease {
            claim: lane,
            lost,
            _keeper: keeper,
        };
        let result = self.repair_terminal_owned(&mut owner, panel, &lane).await;
        release_lane_or_warn(&self.store, &lane.claim, &candidate.event_id).await;
        result
    }

    async fn repair_terminal_owned(
        &self,
        owner: &mut TerminalRepair,
        panel: &SelfRolePanel,
        lane: &RepairLease,
    ) -> Result<bool, RuntimeError> {
        let target = committed_target(panel, &lane.claim)?;
        let offered: Vec<_> = panel.options.iter().map(|o| o.role_id.clone()).collect();
        for _ in 0..(panel.options.len() * 2 + 1) {
            if !owner.owns(&self.store, lane).await? {
                return Err(RuntimeError::Stale);
            }
            let evidence = store_io(
                self.store
                    .retire_terminal_receipts(&mut owner.claim, &lane.claim),
            )
            .await?
            .ok_or(RuntimeError::Stale)?;
            if !effects_match_catalogue(&evidence.effects, &offered) {
                return Err(RuntimeError::InvalidSnapshot);
            }
            owner.effects = evidence.effects;
            owner.pending = evidence.exchange_pending;
            let mut snapshot = self
                .executor
                .fetch_self_role_snapshot(
                    &self.guild_id,
                    &owner.claim.audit().member_id,
                    &self.bot_id,
                )
                .await
                .map_err(RuntimeError::Rest)?;
            if !owner.owns(&self.store, lane).await? {
                return Err(RuntimeError::Stale);
            }
            owner.observe(&snapshot.member_role_ids);
            if !store_io(self.store.record_superseded_repair(
                &owner.claim,
                &owner.effects,
                owner.pending,
            ))
            .await?
            {
                return Err(RuntimeError::Stale);
            }
            if snapshot.member_is_bot
                || snapshot.validate(&self.guild_id, panel, &offered).is_some()
            {
                return Err(RuntimeError::Rest(SelfRoleRestError::Snapshot));
            }
            let plan = plan_select_delta(panel, &snapshot.member_role_ids, &target)
                .map_err(|_| RuntimeError::InvalidSnapshot)?;
            let next = plan
                .remove_role_ids
                .first()
                .map(|id| (id.clone(), false))
                .or_else(|| plan.add_role_ids.first().map(|id| (id.clone(), true)));
            let Some((role, add)) = next else {
                if owner.pending {
                    return Err(RuntimeError::PendingExchange);
                }
                // This receipt is not settlement of the superseded event. The
                // store rechecks both leases/target after panel -> audit waits.
                return if store_io(
                    self.store
                        .finish_superseded_repair(&owner.claim, &lane.claim),
                )
                .await?
                {
                    Ok(true)
                } else {
                    Err(RuntimeError::Stale)
                };
            };
            self.terminal_step(owner, lane, &mut snapshot, &role, add)
                .await?;
        }
        Err(RuntimeError::Rest(SelfRoleRestError::Ambiguous))
    }

    async fn terminal_step(
        &self,
        owner: &mut TerminalRepair,
        lane: &RepairLease,
        snapshot: &mut SelfRoleSnapshot,
        role: &str,
        add: bool,
    ) -> Result<(), RuntimeError> {
        let prior_pending = owner.pending;
        let prior_effects = owner.effects.clone();
        let mut attempted = prior_effects.clone();
        mark_attempt(&mut attempted, role, add);
        let ticket = tokio::sync::OnceCell::new();
        let exchange = self
            .executor
            .self_role_step_journaled(
                &self.guild_id,
                &owner.claim.audit().member_id,
                role,
                add,
                || async {
                    owner
                        .owns(&self.store, lane)
                        .await
                        .map_err(|_| SelfRoleRestError::StaleClaim)
                },
                || async {
                    let intent = ExchangeIntent {
                        role_id: role.into(),
                        adding: add,
                        compensating: true,
                    };
                    let receipt = store_io(self.store.journal_terminal_role_exchange(
                        &owner.claim,
                        &lane.claim,
                        &intent,
                    ))
                    .await
                    .map_err(|_| SelfRoleRestError::StaleClaim)?
                    .ok_or(SelfRoleRestError::StaleClaim)?;
                    ticket
                        .set(receipt)
                        .map_err(|_| SelfRoleRestError::StaleClaim)?;
                    Ok(())
                },
            )
            .await;
        if let Some(ticket) = ticket.get() {
            self.complete_step_receipt(ticket, &exchange).await?;
        }
        let exchange = match exchange {
            Ok(exchange) => exchange,
            Err(error) => {
                if ticket.initialized() {
                    // Shared Err means definite no-send. It resolves only this
                    // repair attempt, never inherited/earlier unknown work.
                    resolve_attempt(&mut attempted, &prior_effects, prior_pending, role, add);
                    owner.effects = attempted;
                    store_io(self.store.record_superseded_repair(
                        &owner.claim,
                        &owner.effects,
                        prior_pending,
                    ))
                    .await?;
                }
                return Err(if error == SelfRoleRestError::StaleClaim {
                    RuntimeError::Stale
                } else {
                    RuntimeError::Rest(error)
                });
            }
        };
        owner.effects = attempted;
        owner.pending = prior_pending || !exchange.response_received;
        match exchange.result {
            Ok(()) => {
                resolve_attempt(&mut owner.effects, &prior_effects, prior_pending, role, add);
                if add {
                    snapshot.member_role_ids.insert(role.into());
                } else {
                    snapshot.member_role_ids.remove(role);
                }
                owner.observe(&snapshot.member_role_ids);
                push_role(
                    if add {
                        &mut owner.effects.compensated_added_role_ids
                    } else {
                        &mut owner.effects.compensated_removed_role_ids
                    },
                    role,
                );
            }
            Err(SelfRoleRestError::Ambiguous) => {}
            Err(_) => resolve_attempt(&mut owner.effects, &prior_effects, prior_pending, role, add),
        }
        if !store_io(self.store.record_superseded_repair(
            &owner.claim,
            &owner.effects,
            owner.pending,
        ))
        .await?
        {
            return Err(RuntimeError::Stale);
        }
        if !exchange.owned_after || !owner.owns(&self.store, lane).await? {
            return Err(RuntimeError::Stale);
        }
        let evidence = store_io(
            self.store
                .retire_terminal_receipts(&mut owner.claim, &lane.claim),
        )
        .await?
        .ok_or(RuntimeError::Stale)?;
        owner.effects = evidence.effects;
        owner.pending = evidence.exchange_pending;
        exchange.result.map_err(RuntimeError::Rest)
    }

    /// Claim first, exclusive lane second, authoritative policy/member last.
    /// No gateway/cache role set or permission mask participates in planning.
    /// Use for an immutable boot catalogue that has no live settings revision.
    pub async fn prepare(
        &self,
        request: &SelfRoleRequest,
        panel: &SelfRolePanel,
    ) -> Result<Admission, RuntimeError> {
        self.prepare_with_revision(request, panel, None).await
    }

    pub async fn prepare_at_revision(
        &self,
        request: &SelfRoleRequest,
        panel: &SelfRolePanel,
        revision: i64,
    ) -> Result<Admission, RuntimeError> {
        self.prepare_with_revision(request, panel, Some(revision))
            .await
    }

    async fn prepare_with_revision(
        &self,
        request: &SelfRoleRequest,
        panel: &SelfRolePanel,
        revision: Option<i64>,
    ) -> Result<Admission, RuntimeError> {
        if request.guild_id != self.guild_id
            || request.channel_id != panel.channel_id
            || request.message_id != panel.message_id
        {
            return Ok(Admission::Ignored);
        }
        let audit = SelfRoleAudit {
            event_id: request.event_id.clone(),
            event_order: Some(request.event_order.clone()),
            guild_id: request.guild_id.clone(),
            member_id: request.member_id.clone(),
            panel_id: panel.id.clone(),
            source_id: request.message_id.clone(),
            option_key: request.selection.option_key().map(str::to_owned),
            role_id: request.selection.option_key().and_then(|key| {
                panel
                    .options
                    .iter()
                    .find(|option| option.key == key)
                    .map(|option| option.role_id.clone())
            }),
            source: request.selection.source(),
            operation: request.selection.operation(panel.exclusive),
            outcome: SettledOutcome::Rejected,
            code: None,
            reason: None,
            effects: AuditEffects::default(),
            desired_role_ids: vec![],
            pre_mutation_role_ids: vec![],
        };
        self.prepare_audit(audit, panel, Some(request.selection.clone()), revision)
            .await
    }

    /// Recovery is driven by durable discovery, not a retained gateway payload.
    /// Discovery grants no ownership: the claim reloads intent/effects and rotates
    /// the generation before reconstructing a surface against immutable intent.
    pub async fn recover(
        &self,
        candidate: &RecoverableAudit,
        panel: &SelfRolePanel,
    ) -> Result<Admission, RuntimeError> {
        if candidate.guild_id != self.guild_id
            || candidate.panel_id != panel.id
            || candidate.source_id != panel.message_id
            || candidate.source != panel.mode
        {
            return Ok(Admission::Ignored);
        }
        let audit = SelfRoleAudit {
            event_id: candidate.event_id.clone(),
            event_order: candidate.event_order.clone(),
            guild_id: candidate.guild_id.clone(),
            panel_id: candidate.panel_id.clone(),
            member_id: candidate.member_id.clone(),
            source_id: candidate.source_id.clone(),
            option_key: candidate.option_key.clone(),
            role_id: candidate.role_id.clone(),
            source: candidate.source,
            operation: candidate.operation,
            outcome: SettledOutcome::Rejected,
            code: None,
            reason: None,
            effects: AuditEffects::default(),
            desired_role_ids: vec![],
            pre_mutation_role_ids: vec![],
        };
        self.prepare_audit(audit, panel, None, None).await
    }

    pub async fn recovery_candidates(
        &self,
        panel: &SelfRolePanel,
        limit: usize,
    ) -> Result<Vec<RecoverableAudit>, RuntimeError> {
        store_io(self.store.recoverable_audits(
            &self.guild_id,
            &panel.id,
            &panel.message_id,
            panel.mode,
            limit,
        ))
        .await
    }

    async fn prepare_audit(
        &self,
        mut audit: SelfRoleAudit,
        panel: &SelfRolePanel,
        selection: Option<Selection>,
        revision: Option<i64>,
    ) -> Result<Admission, RuntimeError> {
        let claim = match revision {
            Some(revision) => {
                match store_io(self.store.claim_pending_audit_at_revision(&audit, revision)).await {
                    Err(RuntimeError::CatalogueChanged) => return Ok(Admission::Ignored),
                    result => result?,
                }
            }
            None => store_io(self.store.claim_pending_audit(&audit)).await?,
        };
        let Some(mut event) = claim else {
            return Ok(Admission::Duplicate);
        };
        let selection = match selection {
            Some(selection) => selection,
            None if !event.intent_initialized => {
                // The original multi-select input was not durably initialized.
                // Reject before REST, rather than inventing an empty selection.
                return self
                    .reject(audit, &event, None, "interrupted_before_intent")
                    .await;
            }
            None => recovery_selection(&audit, &event, panel)?,
        };
        let request = SelfRoleRequest {
            event_id: audit.event_id.clone(),
            event_order: audit
                .event_order
                .clone()
                .or_else(|| event_order_from_snowflake(&audit.event_id))
                .ok_or(RuntimeError::InvalidSnapshot)?,
            guild_id: audit.guild_id.clone(),
            member_id: audit.member_id.clone(),
            channel_id: panel.channel_id.clone(),
            message_id: audit.source_id.clone(),
            selection,
        };
        let lost = Arc::new(AtomicBool::new(false));
        let event_keeper =
            LeaseKeeper::start(self.store.clone(), Some(event.clone()), None, lost.clone());
        let mut lane = None;
        if panel.exclusive {
            let key = PanelKey {
                guild_id: request.guild_id.clone(),
                member_id: request.member_id.clone(),
                panel_id: panel.id.clone(),
            };
            let deadline = tokio::time::Instant::now() + LANE_WAIT;
            // The jittered sleeps stay within the local base; trip if the shared const drifts.
            debug_assert_eq!(two_bot::lane_jitter::LANE_BACKOFF_BASE, LANE_BACKOFF);
            let mut contention: u32 = 0;
            loop {
                if lost.load(Ordering::SeqCst) || !store_io(self.store.owns_claim(&event)).await? {
                    return Err(RuntimeError::Stale);
                }
                match store_io(
                    self.store
                        .claim_panel(&key, Some((&request.event_id, &request.event_order))),
                )
                .await?
                {
                    PanelClaimResult::Acquired(claim) => {
                        lane = Some(claim);
                        break;
                    }
                    PanelClaimResult::Superseded(_) => {
                        // No PreparedSelfRole exists yet. Preserve unfinished
                        // work while making it discoverable by the dedicated
                        // terminal repair path, never the generic settlement.
                        if !store_io(self.store.supersede_processing_audit(&event, &key)).await? {
                            return Err(RuntimeError::Stale);
                        }
                        // The audit is rejected, but unresolved effects still
                        // require a pending user result until separate repair.
                        if event.exchange_pending {
                            return Err(RuntimeError::PendingExchange);
                        }
                        if event.compensating || event.effects != AuditEffects::default() {
                            return Err(RuntimeError::Stale);
                        }
                        return Ok(Admission::Rejected("superseded_by_later_event"));
                    }
                    PanelClaimResult::Busy if tokio::time::Instant::now() < deadline => {
                        let backoff = two_bot::lane_jitter::lane_backoff_jittered(
                            contention,
                            contention_seed(&key, contention),
                        );
                        contention = contention.saturating_add(1);
                        tokio::time::sleep(backoff).await;
                    }
                    PanelClaimResult::Busy => {
                        return self.reject(audit, &event, None, "panel_busy").await;
                    }
                }
            }
        }
        let panel_keeper = lane.as_ref().map(|claim| {
            LeaseKeeper::start(self.store.clone(), None, Some(claim.clone()), lost.clone())
        });
        // All failure paths below release their lane. Infrastructure/stale errors
        // leave the processing audit recoverable rather than falsely settled.
        let result = self
            .prepare_owned(&request, panel, &mut audit, &mut event, &mut lane)
            .await;
        let PreparedPlans {
            snapshot,
            original: plan,
            remaining,
        } = match result {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(code)) => return self.reject(audit, &event, lane.as_ref(), code).await,
            Err(err) => {
                if let Some(lane) = &lane {
                    release_lane_or_warn(&self.store, lane, &request.event_id).await;
                }
                return Err(err);
            }
        };
        let prepared = PreparedSelfRole {
            audit,
            event,
            panel: lane,
            plan,
            remaining,
            snapshot,
            store: self.store.clone(),
            lost,
            _event_keeper: event_keeper,
            _panel_keeper: panel_keeper,
        };
        if !prepared.owns().await? {
            return Err(RuntimeError::Stale);
        }
        Ok(Admission::Ready(Box::new(prepared)))
    }

    async fn prepare_owned(
        &self,
        request: &SelfRoleRequest,
        panel: &SelfRolePanel,
        audit: &mut SelfRoleAudit,
        event: &mut EventClaim,
        lane: &mut Option<PanelClaim>,
    ) -> Result<Result<PreparedPlans, &'static str>, RuntimeError> {
        if event.recovered && event.intent_initialized {
            let evidence = store_io(self.store.retire_role_receipts(event, lane.as_ref()))
                .await?
                .ok_or(RuntimeError::Stale)?;
            event.effects = evidence.effects;
            event.exchange_pending = evidence.exchange_pending;
        }
        if request.selection.source() == PanelMode::Reaction {
            self.executor
                .fetch_self_role_message(&panel.channel_id, &panel.message_id)
                .await
                .map_err(RuntimeError::Rest)?;
        }
        let snapshot = self
            .executor
            .fetch_self_role_snapshot(&request.guild_id, &request.member_id, &self.bot_id)
            .await
            .map_err(RuntimeError::Rest)?;
        if snapshot.member_is_bot {
            return Ok(Err("bot_member"));
        }
        let offered: Vec<_> = panel
            .options
            .iter()
            .map(|option| option.role_id.clone())
            .collect();
        if let Some(failure) = snapshot.validate(&request.guild_id, panel, &offered) {
            // Only the closed, member-explainable categories keep their code;
            // every other failure stays the opaque generic one.
            return Ok(Err(failure
                .safe_refusal()
                .map_or("unsafe_live_roles", SafeRefusal::code)));
        }
        // Seed only from a verifiable exclusive selection, never from new
        // uncommitted input. A malformed/multiple initial selection stays unknown.
        if let Some(lane) = lane.as_mut().filter(|lane| !lane.target.committed) {
            let held: Vec<_> = panel
                .options
                .iter()
                .filter(|option| snapshot.member_role_ids.contains(&option.role_id))
                .collect();
            if held.len() <= 1
                && !store_io(
                    self.store.set_panel_claim_option(
                        lane,
                        held.first().map(|option| option.key.as_str()),
                    ),
                )
                .await?
            {
                return Err(RuntimeError::Stale);
            }
        }
        if !event.intent_initialized {
            let initial = match request.selection.plan(panel, &snapshot.member_role_ids) {
                Ok(plan) => plan,
                Err(rejection) => return Ok(Err(rejection.code())),
            };
            let before = panel_roles(panel, &snapshot.member_role_ids);
            let mut desired: HashSet<_> = before.iter().cloned().collect();
            for role in &initial.remove_role_ids {
                desired.remove(role);
            }
            desired.extend(initial.add_role_ids);
            let desired = panel_roles(panel, &desired);
            if !store_io(self.store.initialize_intent(event, &desired, &before)).await? {
                return Err(RuntimeError::Stale);
            }
        }
        // Fail closed on catalogue drift, not by filtering persisted intent away.
        if !effects_match_catalogue(&event.effects, &offered) {
            return Err(RuntimeError::InvalidSnapshot);
        }
        for ids in [&event.desired_role_ids, &event.pre_mutation_role_ids] {
            if ids.iter().any(|id| !offered.contains(id)) {
                return Err(RuntimeError::InvalidSnapshot);
            }
        }
        let before = event.pre_mutation_role_ids.iter().cloned().collect();
        // Decode the original surface against the IMMUTABLE before snapshot,
        // never against live roles. Require its target to match persisted intent.
        // This preserves explicit-remove no-op outcomes and the clicked option
        // on nonexclusive panels that already contain another held option.
        let plan = request
            .selection
            .plan(panel, &before)
            .map_err(|_| RuntimeError::InvalidSnapshot)?;
        let mut intended = before.clone();
        for role in &plan.remove_role_ids {
            intended.remove(role);
        }
        intended.extend(plan.add_role_ids.iter().cloned());
        if panel_roles(panel, &intended) != event.desired_role_ids {
            return Err(RuntimeError::InvalidSnapshot);
        }
        let recovery_target = if event.compensating || event.exchange_pending {
            &event.pre_mutation_role_ids
        } else {
            &event.desired_role_ids
        };
        audit.option_key = plan.option_key.clone();
        audit.role_id = plan.role_id.clone();
        audit.operation = plan.operation;
        let remaining = convergence_plan(panel, audit, &snapshot.member_role_ids, recovery_target)?;
        audit.effects = event.effects.clone();
        audit.desired_role_ids = event.desired_role_ids.clone();
        audit.pre_mutation_role_ids = event.pre_mutation_role_ids.clone();
        Ok(Ok(PreparedPlans {
            snapshot,
            original: plan,
            remaining,
        }))
    }

    async fn reject(
        &self,
        mut audit: SelfRoleAudit,
        event: &EventClaim,
        lane: Option<&PanelClaim>,
        code: &'static str,
    ) -> Result<Admission, RuntimeError> {
        if event.exchange_pending || event.compensating || event.effects != AuditEffects::default()
        {
            // Policy/refusal during recovery cannot silently settle unfinished
            // mutation or discard its pending remote work.
            if let Some(lane) = lane {
                store_io(self.store.release_panel_claim(lane)).await?;
            }
            return Err(if event.exchange_pending {
                RuntimeError::PendingExchange
            } else {
                RuntimeError::InvalidSnapshot
            });
        }
        audit.code = Some(code.into());
        // Recovery retains all cumulative and unresolved evidence on refusals.
        audit.effects = event.effects.clone();
        let result = store_io(self.store.finish_audit(&audit, event)).await;
        if let Some(lane) = lane {
            store_io(self.store.release_panel_claim(lane)).await?;
        }
        result?;
        Ok(Admission::Rejected(code))
    }
}

fn recovery_selection(
    audit: &SelfRoleAudit,
    event: &EventClaim,
    panel: &SelfRolePanel,
) -> Result<Selection, RuntimeError> {
    if !event.intent_initialized || audit.source != panel.mode {
        return Err(RuntimeError::InvalidSnapshot);
    }
    let offered: Vec<_> = panel.options.iter().map(|o| &o.role_id).collect();
    if [&event.desired_role_ids, &event.pre_mutation_role_ids]
        .iter()
        .any(|ids| ids.iter().any(|id| !offered.contains(&id)))
    {
        return Err(RuntimeError::InvalidSnapshot);
    }
    if audit.source == PanelMode::Select {
        // Initialized empty is meaningful. Before initialization, recovery must
        // refuse rather than interpreting the default arrays as empty input.
        let option_keys = event
            .desired_role_ids
            .iter()
            .map(|id| {
                panel
                    .options
                    .iter()
                    .find(|o| &o.role_id == id)
                    .map(|o| o.key.clone())
                    .ok_or(RuntimeError::InvalidSnapshot)
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Selection::Select { option_keys });
    }
    let key = audit
        .option_key
        .as_ref()
        .ok_or(RuntimeError::InvalidSnapshot)?;
    let option = panel
        .options
        .iter()
        .find(|o| &o.key == key)
        .ok_or(RuntimeError::InvalidSnapshot)?;
    if audit.role_id.as_ref() != Some(&option.role_id) {
        return Err(RuntimeError::InvalidSnapshot);
    }
    Ok(match audit.source {
        PanelMode::Button => Selection::Button {
            option_key: key.clone(),
        },
        PanelMode::Reaction => Selection::Reaction {
            option_key: key.clone(),
            remove: audit.operation == RoleOperation::Remove,
        },
        PanelMode::Select => unreachable!(),
    })
}

/// The outer shared-executor error is definite pre-send; an inner ambiguous
/// result may still carry received headers. Never infer completion from result,
/// elapsed time, a snapshot or a missing post-call ownership fence.
fn step_receipt(exchange: &Result<RoleExchange, SelfRoleRestError>) -> Option<ExchangeReceipt> {
    match exchange {
        Err(_) => Some(ExchangeReceipt::NoSend),
        Ok(exchange) => exchange
            .response_status
            .map(|status| ExchangeReceipt::Response { status }),
    }
}

fn push_role(ids: &mut Vec<String>, role: &str) {
    if !ids.iter().any(|id| id == role) {
        ids.push(role.into());
    }
}

fn effects_match_catalogue(effects: &AuditEffects, offered: &[String]) -> bool {
    [
        &effects.added_role_ids,
        &effects.removed_role_ids,
        &effects.attempted_added_role_ids,
        &effects.attempted_removed_role_ids,
        &effects.compensated_added_role_ids,
        &effects.compensated_removed_role_ids,
        &effects.unresolved_added_role_ids,
        &effects.unresolved_removed_role_ids,
    ]
    .iter()
    .all(|ids| ids.iter().all(|id| offered.contains(id)))
}

fn mark_attempt(effects: &mut AuditEffects, role: &str, add: bool) {
    let (attempts, unresolved) = if add {
        (
            &mut effects.attempted_added_role_ids,
            &mut effects.unresolved_added_role_ids,
        )
    } else {
        (
            &mut effects.attempted_removed_role_ids,
            &mut effects.unresolved_removed_role_ids,
        )
    };
    push_role(attempts, role);
    push_role(unresolved, role);
}

fn clear_unresolved(effects: &mut AuditEffects, role: &str, add: bool) {
    let unresolved = if add {
        &mut effects.unresolved_added_role_ids
    } else {
        &mut effects.unresolved_removed_role_ids
    };
    unresolved.retain(|id| id != role);
}

/// A definite response/no-send resolves this attempt, not an older send of
/// the same role in the same direction. Pending in the opposite direction or
/// for another role is unrelated evidence and must survive unchanged.
fn resolve_attempt(
    effects: &mut AuditEffects,
    prior: &AuditEffects,
    prior_pending: bool,
    role: &str,
    add: bool,
) {
    clear_unresolved(effects, role, add);
    let inherited = if add {
        &prior.unresolved_added_role_ids
    } else {
        &prior.unresolved_removed_role_ids
    };
    if prior_pending && inherited.iter().any(|id| id == role) {
        push_role(
            if add {
                &mut effects.unresolved_added_role_ids
            } else {
                &mut effects.unresolved_removed_role_ids
            },
            role,
        );
    }
}

/// Evidence is the net state of ATTEMPTED panel roles versus immutable before,
/// not a guess that every difference on Discord was caused by this event.
fn observe_effects(effects: &mut AuditEffects, before: &[String], held: &HashSet<String>) {
    effects.added_role_ids = effects
        .attempted_added_role_ids
        .iter()
        .filter(|id| !before.contains(id) && held.contains(*id))
        .cloned()
        .collect();
    effects.removed_role_ids = effects
        .attempted_removed_role_ids
        .iter()
        .filter(|id| before.contains(id) && !held.contains(*id))
        .cloned()
        .collect();
    effects.unresolved_added_role_ids.clear();
    effects.unresolved_removed_role_ids.clear();
}

/// Observation can replace net effects, but cannot clear unknown in-flight
/// work. Only the original completed response/no-send path clears pending.
fn observe_prepared(prepared: &mut PreparedSelfRole, held: &HashSet<String>) {
    let added = prepared.audit.effects.unresolved_added_role_ids.clone();
    let removed = prepared.audit.effects.unresolved_removed_role_ids.clone();
    observe_effects(
        &mut prepared.audit.effects,
        &prepared.event.pre_mutation_role_ids,
        held,
    );
    if prepared.event.exchange_pending {
        prepared.audit.effects.unresolved_added_role_ids = added;
        prepared.audit.effects.unresolved_removed_role_ids = removed;
    }
}

fn committed_target(
    panel: &SelfRolePanel,
    claim: &PanelClaim,
) -> Result<Vec<String>, RuntimeError> {
    if !claim.target.committed {
        return Err(RuntimeError::InvalidSnapshot);
    }
    match claim.target.option_key.as_deref() {
        None => Ok(vec![]),
        Some(key) => Ok(vec![panel
            .options
            .iter()
            .find(|o| o.key == key)
            .ok_or(RuntimeError::InvalidSnapshot)?
            .role_id
            .clone()]),
    }
}

/// Immutable intent records the whole panel, but independent button/reaction
/// events own only their audited option. Use the same scope for forward work,
/// rollback, replay and settlement without rewriting the admitted snapshots.
fn convergence_plan(
    panel: &SelfRolePanel,
    audit: &SelfRoleAudit,
    held: &HashSet<String>,
    target: &[String],
) -> Result<SelfRolePlan, RuntimeError> {
    let mut plan =
        plan_select_delta(panel, held, target).map_err(|_| RuntimeError::InvalidSnapshot)?;
    if !panel.exclusive && matches!(audit.source, PanelMode::Button | PanelMode::Reaction) {
        let role = audit
            .role_id
            .as_ref()
            .ok_or(RuntimeError::InvalidSnapshot)?;
        if !panel
            .options
            .iter()
            .any(|option| &option.role_id == role && audit.option_key.as_ref() == Some(&option.key))
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        plan.add_role_ids.retain(|id| id == role);
        plan.remove_role_ids.retain(|id| id == role);
    }
    Ok(plan)
}

fn panel_roles(panel: &SelfRolePanel, roles: &HashSet<String>) -> Vec<String> {
    panel
        .options
        .iter()
        .filter(|option| roles.contains(&option.role_id))
        .map(|option| option.role_id.clone())
        .collect()
}

#[cfg(test)]
#[path = "self_role_runtime_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "self_role_nonexclusive_acceptance_tests.rs"]
mod nonexclusive_acceptance_tests;

#[cfg(test)]
#[path = "self_role_keeper_claim_acceptance_tests.rs"]
mod keeper_claim_acceptance_tests;
