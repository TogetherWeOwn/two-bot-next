//! Shared automod activation: claim → inspect → dry-run/enforce → executor.
//!
//! The shared async gateway calls [`AutomodActivation::process`] once per
//! translated delivery, in gateway order, BEFORE the S3 funnel, then hands the
//! returned [`FunnelDisposition`] to `Pipeline::handle_with_message_disposition`.
//! Every Discord read and mutation goes through the shared [`ActionExecutor`];
//! there is no private client, dispatcher, router or timer here. The
//! synchronous runtime sits behind a mutex that is never held across an await.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use serde_json::Value;
use twilight_model::channel::Message;
use two_bot_core::automod_runtime::{
    AutomodClaimLedger, AutomodEffect, AutomodMatch, AutomodRuntime, CompletionKind, DeliveryKey,
    FunnelDisposition, Inspection, LedgerClaim, LoggedMessageId, MessageDelivery,
    MessageDeliveryKind, MessageSubject, PlanOutcome, StoredOutcome, TargetFacts, TargetGate,
    ViolationRecord,
};
use two_bot_core::containment::DANGEROUS_PERMISSIONS;
use two_bot_core::{ModerationPolicy, ModerationTarget};

use crate::automod::with_fetched_message;
use crate::automod_lane::{LaneWait, Stuck};
use crate::executor::{timeout_until_iso, ActionExecutor, DiscordError};

const PERM_ADMINISTRATOR: u64 = 1 << 3;

/// Authoritative REST message plus its author's current guild role IDs.
#[derive(Debug, Clone)]
pub struct FetchedMessage {
    pub message: Message,
    pub author_role_ids: Vec<String>,
}

/// Fresh resolver facts for enrichment and target protection. `None` is a
/// failed or uncertain lookup, never an empty role list or an unprotected
/// target. A lookup that the busy send lane refuses waits as `lane` allows.
pub trait AutomodFacts: Send + Sync {
    /// The message as it is now, with its author's roles. They are read too,
    /// unless the caller has just read them.
    fn fetch_message(
        &self,
        lane: &LaneWait<'_>,
        guild_id: &str,
        channel_id: &str,
        message_id: &str,
        author_roles: Option<&[String]>,
    ) -> impl Future<Output = Option<FetchedMessage>> + Send;

    /// Whether Discord confirms that a message it could not return is deleted.
    fn is_gone(
        &self,
        _lane: &LaneWait<'_>,
        _channel_id: &str,
        _message_id: &str,
    ) -> impl Future<Output = bool> + Send {
        async { false }
    }

    fn target_facts(
        &self,
        lane: &LaneWait<'_>,
        subject: &MessageSubject,
    ) -> impl Future<Output = Option<TargetFacts>> + Send;
}

/// Why a claim was kept unsettled. Each case needs recorded reconciliation;
/// nothing here is resent automatically. Before the fence commits, another
/// delivery of the same message may still finish the claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainReason {
    /// The claim store failed after this delivery may have been counted.
    Ledger,
    /// An enforcing match could not be preserved before target resolution.
    PreserveRefused,
    /// The message of a recovered claim could not be read again.
    RecheckUnavailable,
    /// The counted delivery planned no executable outcome.
    PlanUnavailable,
    /// `mark_mutation_started` did not commit: nothing was sent.
    FenceRefused,
    /// The delete response was uncertain: no follow-up sanction was sent.
    UncertainDelete,
    /// The timeout response was uncertain after a confirmed delete.
    UncertainTimeout,
    /// The receipt could not be committed to the claim.
    CompletionRefused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationOutcome {
    /// Outside the activation fence: no claim, ordinary funnel path.
    Bypassed,
    /// An in-flight or settled delivery: nothing inspected, awarded or sent.
    /// A settled claim carries its stored receipt; an in-flight one has none.
    Duplicate(Option<StoredOutcome>),
    /// Enrichment, identity, claim or target facts were unavailable. Nothing
    /// was counted or sent; an unmutated claim was released.
    Unavailable,
    /// The typed receipt was committed. `deleted` is a confirmed REST result.
    Completed(StoredOutcome),
    Retained(RetainReason),
}

/// One processed delivery. `disposition` is handed once to the funnel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activation {
    pub disposition: FunnelDisposition,
    pub outcome: ActivationOutcome,
}

impl Activation {
    /// Funnel disposition for a dispatch whose checkpoint has NOT committed.
    ///
    /// The funnel's writes commit with the gateway checkpoint, so a dispatch
    /// that reaches `process` is by construction not yet in the funnel: it is
    /// either new, or a replay after a crash between the claim write and the
    /// checkpoint. A settled claim then restores the funnel exactly once from
    /// its stored receipt (matched → capture only, clean → accept); an
    /// in-flight claim has no verdict and captures facts only. Neither resends
    /// a Discord effect. An in-process redelivery must still use
    /// `disposition` (cache-only): it is already in the funnel.
    #[must_use]
    pub fn uncommitted_disposition(&self, kind: MessageDeliveryKind) -> FunnelDisposition {
        match &self.outcome {
            ActivationOutcome::Duplicate(Some(receipt)) => kind.funnel(receipt.matched),
            ActivationOutcome::Duplicate(None) => kind.funnel(true),
            _ => self.disposition,
        }
    }
}

pub struct AutomodActivation<L, F> {
    runtime: Mutex<AutomodRuntime>,
    ledger: L,
    facts: F,
    executor: ActionExecutor,
    lane_stuck: Stuck,
}

/// A match on its way to its effects.
struct Case<'a> {
    delivery: &'a MessageDelivery,
    matched: &'a AutomodMatch,
    at_iso: &'a str,
    /// Its claim was taken over from an owner that died.
    recovered: bool,
}

impl<L: AutomodClaimLedger, F: AutomodFacts> AutomodActivation<L, F> {
    #[must_use]
    pub fn new(runtime: AutomodRuntime, ledger: L, facts: F, executor: ActionExecutor) -> Self {
        Self {
            runtime: Mutex::new(runtime),
            ledger,
            facts,
            executor,
            lane_stuck: Stuck::default(),
        }
    }

    pub fn ledger(&self) -> &L {
        &self.ledger
    }

    /// Shared maintenance tick. Expires idle repeat history; no I/O.
    pub fn expire_repeat_history(&self, now_ms: u64) {
        self.runtime().expire_repeat_history(now_ms);
    }

    /// Hot-reload the content policy from a live-rebuilt config (TOG-19027).
    /// Only the policy and the enforce flag move; the boot-time enabled gate,
    /// guild scope and repeat history are preserved. Returns true on change.
    pub fn apply_live_config(&self, config: &two_bot_core::AutomodConfig) -> bool {
        self.runtime().apply_live_config(config)
    }

    /// Run one synchronous read against the shared runtime (automod preview
    /// spec §5.0): the closure sees the live config and repeat history under
    /// the same lock the gateway worker uses. The closure must be
    /// synchronous — the lock is released when it returns, before any audit
    /// I/O await, never held across one.
    pub fn preview<R>(&self, f: impl FnOnce(&AutomodRuntime) -> R) -> R {
        f(&self.runtime())
    }

    /// Process one delivery. Callers serialize deliveries in gateway order so
    /// repeat history observes creates in order. `at_iso` stamps the ledger.
    pub async fn process(&self, delivery: MessageDelivery, at_iso: &str) -> Activation {
        self.process_with(&self.ledger, delivery, at_iso).await
    }

    /// [`Self::process`] with another ledger, for a delivery that must not be stored.
    pub async fn process_with<T: AutomodClaimLedger>(
        &self,
        ledger: &T,
        delivery: MessageDelivery,
        at_iso: &str,
    ) -> Activation {
        let kind = delivery.kind;
        let (admitted, dry_run) = {
            let runtime = self.runtime();
            if runtime.is_staging_preview() {
                return activation(FunnelDisposition::None, ActivationOutcome::Bypassed);
            }
            (
                runtime.admits(delivery.guild_id.as_deref()),
                runtime.dry_run(),
            )
        };
        if !admitted {
            return activation(kind.funnel(false), ActivationOutcome::Bypassed);
        }
        let unavailable = activation(kind.funnel(true), ActivationOutcome::Unavailable);
        let lane = LaneWait::new(&self.lane_stuck);
        let Some(delivery) = self.enrich(&lane, delivery).await else {
            return unavailable;
        };
        let Some(key) = DeliveryKey::from_delivery(&delivery, dry_run) else {
            return unavailable;
        };
        let repeated = self.runtime().would_repeat(&delivery);
        let claim = match ledger.ledger_claim_with_repeat(&key, repeated).await {
            Ok(claim) => claim,
            Err(error) => {
                tracing::warn!(%error, "automod claim unavailable");
                return unavailable;
            }
        };
        let recovered = matches!(claim, LedgerClaim::Recovered(..));
        let repeated = matches!(claim, LedgerClaim::Recovered(_, None, true));
        let (claim, matched) = match claim {
            LedgerClaim::InFlight => {
                return activation(FunnelDisposition::None, ActivationOutcome::Duplicate(None));
            }
            LedgerClaim::Replayed(stored) => {
                return activation(
                    FunnelDisposition::None,
                    ActivationOutcome::Duplicate(Some(stored)),
                );
            }
            LedgerClaim::Preserved(claim, matched)
            | LedgerClaim::Recovered(claim, Some(matched), _) => (claim, matched),
            LedgerClaim::Acquired(claim) | LedgerClaim::Recovered(claim, None, _) => {
                let inspection = self.runtime().inspect_with_history(&delivery, repeated);
                match inspection {
                    Inspection::Accepted(funnel) => {
                        let receipt = receipt(false, false, CompletionKind::Accepted);
                        return self.settle(ledger, &claim, funnel, receipt).await;
                    }
                    Inspection::Matched(matched) if dry_run => {
                        return self.dry_run(ledger, &claim, &matched).await;
                    }
                    Inspection::Matched(matched) => {
                        match ledger.ledger_preserve(&claim, &matched).await {
                            Ok(true) => (claim, matched),
                            // Fail closed: never release an undecided match.
                            _ => return retain(ledger, &matched, RetainReason::PreserveRefused),
                        }
                    }
                    Inspection::Ignore
                    | Inspection::FetchMessage { .. }
                    | Inspection::Unavailable => {
                        self.release(ledger, &claim).await;
                        return unavailable;
                    }
                }
            }
        };
        if recovered {
            match self.still_matches(&lane, &delivery, &matched, None).await {
                Some(true) => {}
                Some(false) => {
                    let receipt = receipt(true, false, CompletionKind::AlreadyProcessed);
                    return self.settle(ledger, &claim, matched.funnel, receipt).await;
                }
                None => return retain(ledger, &matched, RetainReason::RecheckUnavailable),
            }
        }
        let case = Case {
            delivery: &delivery,
            matched: &matched,
            at_iso,
            recovered,
        };
        self.enforce(ledger, &claim, &case, &lane).await
    }

    fn runtime(&self) -> MutexGuard<'_, AutomodRuntime> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Partial updates and role-less creates need the authoritative message
    /// and its author's roles. A failed lookup is not an empty snapshot.
    async fn enrich(
        &self,
        lane: &LaneWait<'_>,
        delivery: MessageDelivery,
    ) -> Option<MessageDelivery> {
        if delivery.snapshot.is_some() {
            return Some(delivery);
        }
        let guild_id = delivery.guild_id.as_deref()?;
        let fetched = self
            .facts
            .fetch_message(
                lane,
                guild_id,
                &delivery.channel_id,
                &delivery.message_id,
                None,
            )
            .await?;
        with_fetched_message(&delivery, &fetched.message, &fetched.author_role_ids)
    }

    /// Whether a match still stands after time has passed: a moderator may have
    /// removed the message, or its author may have cleaned it. `None` when
    /// Discord cannot say.
    async fn still_matches(
        &self,
        lane: &LaneWait<'_>,
        delivery: &MessageDelivery,
        matched: &AutomodMatch,
        author_roles: Option<&[String]>,
    ) -> Option<bool> {
        let subject = &matched.subject;
        let (channel_id, message_id) = (&subject.channel_id, &subject.message_id);
        let Some(current) = self
            .facts
            .fetch_message(
                lane,
                &subject.guild_id,
                channel_id,
                message_id,
                author_roles,
            )
            .await
        else {
            let gone = self.facts.is_gone(lane, channel_id, message_id).await;
            return gone.then_some(false);
        };
        let revision = MessageDelivery {
            kind: MessageDeliveryKind::Update,
            ..delivery.clone()
        };
        let now = with_fetched_message(&revision, &current.message, &current.author_role_ids)?;
        Some(self.runtime().still_matches(matched, delivery, &now))
    }

    /// Whether the author is protected, and after a wait also whether the match
    /// still stands, because the message may have changed. `None` when Discord
    /// cannot say. No wait lies between the answers: if the lane refuses a call
    /// in between, everything is read again.
    async fn look(
        &self,
        lane: &LaneWait<'_>,
        case: &Case<'_>,
    ) -> (Option<TargetFacts>, TargetGate, Option<bool>) {
        let matched = case.matched;
        loop {
            let facts = self.facts.target_facts(lane, &matched.subject).await;
            let refusals = lane.refusals();
            let gate = self.runtime().target_gate(matched, facts.as_ref());
            let stands = match gate {
                TargetGate::Allowed | TargetGate::Protected(_) if lane.has_waited() => {
                    let roles = facts
                        .as_ref()
                        .map(|facts| explicit_roles(facts, &matched.subject.guild_id));
                    self.still_matches(lane, case.delivery, matched, roles.as_deref())
                        .await
                }
                TargetGate::Allowed | TargetGate::Protected(_) => Some(true),
                _ => None,
            };
            if stands != Some(true) || lane.refusals() == refusals {
                return (facts, gate, stands);
            }
        }
    }

    /// Delete the message. A delete that the busy lane refused was never sent. It is
    /// sent again only right after another look at the message and its author. `None`:
    /// the match does not stand any more, or the author is protected now.
    async fn delete(
        &self,
        lane: &LaneWait<'_>,
        case: &Case<'_>,
        reason: &str,
    ) -> Option<Result<(), DiscordError>> {
        let subject = &case.matched.subject;
        loop {
            let deleted = lane
                .limits(&self.executor)
                .delete_message(&subject.channel_id, &subject.message_id, reason)
                .await;
            if !lane.tries_again(&deleted) {
                return Some(deleted);
            }
            match self.look(lane, case).await {
                (_, TargetGate::Allowed, Some(true)) => {}
                (_, _, None) => return Some(deleted),
                _ => return None,
            }
        }
    }

    /// Capture only: no preservation, target fetch, count or mutation.
    async fn dry_run<T: AutomodClaimLedger>(
        &self,
        ledger: &T,
        claim: &T::Claim,
        matched: &AutomodMatch,
    ) -> Activation {
        let plan = self.runtime().plan(
            matched,
            ViolationRecord {
                count: 0,
                inserted: false,
            },
            None,
        );
        if plan.outcome != PlanOutcome::DryRun || !plan.effects.is_empty() {
            self.release(ledger, claim).await;
            return activation(matched.funnel, ActivationOutcome::Unavailable);
        }
        let receipt = receipt(true, false, CompletionKind::DryRun);
        self.settle(ledger, claim, plan.funnel, receipt).await
    }

    /// Protection before counting; count once; delete first, then the ladder.
    async fn enforce<T: AutomodClaimLedger>(
        &self,
        ledger: &T,
        claim: &T::Claim,
        case: &Case<'_>,
        lane: &LaneWait<'_>,
    ) -> Activation {
        let (matched, recovered) = (case.matched, case.recovered);
        let (facts, _, stands) = self.look(lane, case).await;
        if stands.is_none() || (stands == Some(true) && !lane.may_count()) {
            // A released claim skips the message recheck on its next delivery.
            if recovered {
                return retain(ledger, matched, RetainReason::RecheckUnavailable);
            }
            self.release(ledger, claim).await;
            return activation(matched.funnel, ActivationOutcome::Unavailable);
        }
        if stands == Some(false)
            || recovered
                && facts.as_ref().is_some_and(|facts| {
                    let mut target_facts = facts.clone();
                    target_facts.target.role_ids = explicit_roles(facts, &matched.subject.guild_id);
                    self.runtime().bypasses_automod(&target_facts)
                })
        {
            let receipt = receipt(true, false, CompletionKind::AlreadyProcessed);
            return self.settle(ledger, claim, matched.funnel, receipt).await;
        }
        let violation = match ledger
            .ledger_record(claim, &matched.subject, matched.filter, case.at_iso)
            .await
        {
            Ok(violation) => violation,
            Err(error) => {
                tracing::warn!(%error, "automod violation ledger failed");
                // Release refuses a counted claim, so an ambiguous commit
                // stays as reconciliation evidence.
                if !recovered && self.release(ledger, claim).await {
                    return activation(matched.funnel, ActivationOutcome::Unavailable);
                }
                return retain(ledger, matched, RetainReason::Ledger);
            }
        };
        let plan = self.runtime().plan(matched, violation, facts.as_ref());
        let refused = match plan.outcome {
            PlanOutcome::AlreadyProcessed => {
                let receipt = receipt(true, false, CompletionKind::AlreadyProcessed);
                return self.settle(ledger, claim, plan.funnel, receipt).await;
            }
            PlanOutcome::Protected(_) => {
                let receipt = receipt(true, false, CompletionKind::Protected);
                return self.settle(ledger, claim, plan.funnel, receipt).await;
            }
            PlanOutcome::DryRun | PlanOutcome::Unavailable => {
                return retain(ledger, matched, RetainReason::PlanUnavailable);
            }
            PlanOutcome::Ready => false,
            PlanOutcome::SanctionRefused => true,
        };
        if !matches!(ledger.ledger_mark_started(claim).await, Ok(true)) {
            return retain(ledger, matched, RetainReason::FenceRefused);
        }
        let subject = &plan.subject;
        let reason = format!("automod: {}", plan.filter);
        let lane = lane.for_delete();
        match self.delete(&lane, case, &reason).await {
            Some(Ok(())) => {}
            None => {
                let receipt = receipt(true, false, CompletionKind::AlreadyProcessed);
                return self.settle(ledger, claim, plan.funnel, receipt).await;
            }
            Some(Err(error)) if error.is_safe_pre_mutation() => {
                let receipt = receipt(true, false, CompletionKind::SanctionRefused);
                return self.settle(ledger, claim, plan.funnel, receipt).await;
            }
            Some(Err(_)) => return retain(ledger, matched, RetainReason::UncertainDelete),
        }
        let outcome = if refused {
            CompletionKind::SanctionRefused
        } else {
            match plan.effects.get(1) {
                None => CompletionKind::Deleted,
                Some(AutomodEffect::WarnMember) => CompletionKind::Warned,
                Some(AutomodEffect::TimeoutMember { seconds }) => {
                    let until = timeout_until_iso(*seconds);
                    match lane
                        .limits(&self.executor)
                        .timeout_member(
                            &subject.guild_id,
                            &subject.author_id,
                            Some(&until),
                            &reason,
                        )
                        .await
                    {
                        Ok(()) => CompletionKind::TimedOut,
                        Err(error) if error.is_safe_pre_mutation() => {
                            CompletionKind::SanctionRefused
                        }
                        Err(_) => return retain(ledger, matched, RetainReason::UncertainTimeout),
                    }
                }
                Some(AutomodEffect::DeleteMessage) => CompletionKind::Deleted,
            }
        };
        self.settle(ledger, claim, plan.funnel, receipt(true, true, outcome))
            .await
    }

    async fn settle<T: AutomodClaimLedger>(
        &self,
        ledger: &T,
        claim: &T::Claim,
        funnel: FunnelDisposition,
        receipt: StoredOutcome,
    ) -> Activation {
        match ledger.ledger_complete(claim, &receipt).await {
            Ok(true) => {
                two_bot_core::metrics::global().automod_decision(receipt.outcome.as_str());
                activation(funnel, ActivationOutcome::Completed(receipt))
            }
            Ok(false) => activation(
                funnel,
                ActivationOutcome::Retained(RetainReason::CompletionRefused),
            ),
            Err(error) => {
                tracing::warn!(%error, "automod completion failed");
                activation(
                    funnel,
                    ActivationOutcome::Retained(RetainReason::CompletionRefused),
                )
            }
        }
    }

    /// True only when the store released the unmutated, uncounted claim.
    async fn release<T: AutomodClaimLedger>(&self, ledger: &T, claim: &T::Claim) -> bool {
        match ledger.ledger_release(claim).await {
            Ok(released) => released,
            Err(error) => {
                tracing::warn!(%error, "automod claim release failed");
                false
            }
        }
    }
}

fn activation(disposition: FunnelDisposition, outcome: ActivationOutcome) -> Activation {
    Activation {
        disposition,
        outcome,
    }
}

fn receipt(matched: bool, deleted: bool, outcome: CompletionKind) -> StoredOutcome {
    StoredOutcome {
        matched,
        deleted,
        outcome,
    }
}

fn retain<T: AutomodClaimLedger>(
    ledger: &T,
    matched: &AutomodMatch,
    reason: RetainReason,
) -> Activation {
    let message_id = LoggedMessageId::from_ledger(ledger, &matched.subject);
    tracing::warn!(
        guild_id = %matched.subject.guild_id,
        message_id = message_id.as_str(),
        ?reason,
        "automod claim retained for reconciliation"
    );
    activation(matched.funnel, ActivationOutcome::Retained(reason))
}

/// Production facts over the shared executor's strict reads. Owen and the
/// configured protected roles come from authoritative configuration; roles
/// carrying dangerous staff permissions are protected even when unlisted.
pub struct RestAutomodFacts {
    executor: ActionExecutor,
    owen_user_id: String,
    protected_role_ids: HashSet<String>,
    bot_user_id: OnceLock<String>,
    last_read_warning: Mutex<Option<tokio::time::Instant>>,
}

impl RestAutomodFacts {
    #[must_use]
    pub fn new(
        executor: ActionExecutor,
        owen_user_id: String,
        protected_role_ids: HashSet<String>,
    ) -> Self {
        Self {
            executor,
            owen_user_id,
            protected_role_ids,
            bot_user_id: OnceLock::new(),
            last_read_warning: Mutex::new(None),
        }
    }

    async fn get(&self, lane: &LaneWait<'_>, path: &str, step: &'static str) -> Option<Value> {
        let read = || self.executor.get_json_strict_until(path, lane.read_by());
        match lane.call(read).await {
            Ok(value) => value,
            Err(error) => {
                let warn = {
                    let mut last = self
                        .last_read_warning
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let now = tokio::time::Instant::now();
                    if last.is_none_or(|last| {
                        now.duration_since(last) >= std::time::Duration::from_secs(60)
                    }) {
                        *last = Some(now);
                        true
                    } else {
                        false
                    }
                };
                if warn {
                    tracing::warn!(step, cause = error.cause(), "automod_facts_read_failed");
                }
                None
            }
        }
    }

    async fn bot_user_id(&self, lane: &LaneWait<'_>) -> Option<String> {
        if let Some(id) = self.bot_user_id.get() {
            return Some(id.clone());
        }
        let read = || self.executor.current_bot_user_id_until(lane.read_by());
        let id = lane.call(read).await.ok()?.to_string();
        Some(self.bot_user_id.get_or_init(|| id).clone())
    }

    async fn resolve_target(
        &self,
        lane: &LaneWait<'_>,
        subject: &MessageSubject,
    ) -> Option<TargetFacts> {
        let guild_id = subject.guild_id.as_str();
        let author = format!("/guilds/{guild_id}/members/{}", subject.author_id);
        let (guild, bot_id, bot_member, member) = loop {
            let guild = self
                .get(lane, &format!("/guilds/{guild_id}"), "guild")
                .await?;
            let refusals = lane.refusals();
            let bot_id = self.bot_user_id(lane).await?;
            let bot = format!("/guilds/{guild_id}/members/{bot_id}");
            let bot_member = self.get(lane, &bot, "bot_member").await?;
            let member = self.get(lane, &author, "target_member").await?;
            // Otherwise the server may have changed while a later read waited.
            if lane.refusals() == refusals {
                break (guild, bot_id, bot_member, member);
            }
        };
        let owner_id = text(&guild, "owner_id")?;
        let user = member.get("user")?;
        if text(user, "id")? != subject.author_id || text(bot_member.get("user")?, "id")? != bot_id
        {
            return None;
        }
        let is_bot = user.get("bot").and_then(Value::as_bool).unwrap_or(false);
        let target_roles = member_roles(&member)?;
        let bot_roles = member_roles(&bot_member)?;
        let mut protected = self.protected_role_ids.clone();
        let mut known = HashSet::new();
        let (mut target_top, mut bot_top, mut bot_permissions) = (0_i64, 0_i64, 0_u64);
        for role in guild.get("roles")?.as_array()? {
            let id = text(role, "id")?;
            let position = role.get("position").and_then(Value::as_i64)?;
            let permissions: u64 = text(role, "permissions")?.parse().ok()?;
            known.insert(id.to_owned());
            if permissions & DANGEROUS_PERMISSIONS != 0 {
                protected.insert(id.to_owned());
            }
            if id == guild_id || target_roles.iter().any(|held| held == id) {
                target_top = target_top.max(position);
            }
            if id == guild_id || bot_roles.iter().any(|held| held == id) {
                bot_top = bot_top.max(position);
                bot_permissions |= permissions;
            }
        }
        if !known.contains(guild_id)
            || target_roles
                .iter()
                .chain(&bot_roles)
                .any(|role| !known.contains(role))
        {
            return None;
        }
        if bot_permissions & PERM_ADMINISTRATOR != 0 {
            bot_permissions = u64::MAX;
        }
        let mut role_ids = target_roles;
        role_ids.push(guild_id.to_owned());
        Some(TargetFacts {
            target: ModerationTarget {
                user_id: subject.author_id.clone(),
                role_ids,
                highest_role_position: target_top,
                is_bot,
                is_guild_owner: subject.author_id == owner_id,
            },
            policy: ModerationPolicy {
                owen_user_id: self.owen_user_id.clone(),
                protected_role_ids: protected,
                bot_user_id: Some(bot_id),
            },
            bot_highest_role_position: bot_top,
            bot_permissions,
        })
    }
}

impl AutomodFacts for RestAutomodFacts {
    async fn fetch_message(
        &self,
        lane: &LaneWait<'_>,
        guild_id: &str,
        channel_id: &str,
        message_id: &str,
        author_roles: Option<&[String]>,
    ) -> Option<FetchedMessage> {
        let value = self
            .get(
                lane,
                &format!("/channels/{channel_id}/messages/{message_id}"),
                "message",
            )
            .await?;
        let message: Message = serde_json::from_value(value).ok()?;
        if let Some(roles) = author_roles {
            return Some(FetchedMessage {
                message,
                author_role_ids: roles.to_vec(),
            });
        }
        let author_id = message.author.id.to_string();
        let member = self
            .get(
                lane,
                &format!("/guilds/{guild_id}/members/{author_id}"),
                "target_member",
            )
            .await?;
        if text(member.get("user")?, "id")? != author_id {
            return None;
        }
        let author_role_ids = member_roles(&member)?;
        Some(FetchedMessage {
            message,
            author_role_ids,
        })
    }

    async fn is_gone(&self, lane: &LaneWait<'_>, channel_id: &str, message_id: &str) -> bool {
        let path = format!("/channels/{channel_id}/messages/{message_id}");
        let read = || self.executor.get_json_strict_until(&path, lane.read_by());
        let found = lane.call(read).await;
        matches!(found, Ok(None))
    }

    fn target_facts(
        &self,
        lane: &LaneWait<'_>,
        subject: &MessageSubject,
    ) -> impl Future<Output = Option<TargetFacts>> + Send {
        self.resolve_target(lane, subject)
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

/// Target role IDs without the implicit `@everyone` role (equal to `guild_id`),
/// matching Gateway `MESSAGE_CREATE` and REST member payloads so bypass checks
/// give the same answer with and without a wait.
fn explicit_roles(facts: &TargetFacts, guild_id: &str) -> Vec<String> {
    facts
        .target
        .role_ids
        .iter()
        .filter(|id| id.as_str() != guild_id)
        .cloned()
        .collect()
}

fn member_roles(member: &Value) -> Option<Vec<String>> {
    member
        .get("roles")?
        .as_array()?
        .iter()
        .map(|role| role.as_str().map(str::to_owned))
        .collect()
}
