//! Automod gateway decisions. No Discord client or private dispatcher lives here.
//!
//! The gateway claims a delivery before calling `inspect`, resolves a target
//! only for enforcing matches, then passes the planned effects to the shared
//! REST executor. Rejected creates go to raw capture only; edits never award XP
//! or advance the funnel. A failed/uncertain inspection must not be accepted.

use std::borrow::Cow;
use std::future::Future;

use time::OffsetDateTime;

use crate::automod::{
    has_bad_word, match_automod_with_clock, normalize_content, sanction_for, AutomodConfig,
    AutomodFilter, AutomodMessage, AutomodSanction, RepeatObservation, RepeatTracker,
    SanctionAction,
};
use crate::automod_preview::{preview_automod, PreviewResult, PreviewVerdict};
use crate::backup::guild_config::STAGING_BOT_APPLICATION_ID;
use crate::commands::PERM_MODERATE_MEMBERS;
use crate::moderation::{
    moderation_target_protection, ModerationPolicy, ModerationTarget, TargetProtection,
};

pub use crate::backup::guild_config::{LIVE_GUILD_ID, TWO_STAGING_GUILD_ID as STAGING_GUILD_ID};

/// Approval is supplied by the activation fence, never inferred from ENFORCE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomodScope {
    pub guild_id: String,
    pub live_approved: bool,
}

impl AutomodScope {
    #[must_use]
    pub fn permits(&self, guild_id: &str) -> bool {
        self.guild_id == guild_id
            && (guild_id == STAGING_GUILD_ID || (guild_id == LIVE_GUILD_ID && self.live_approved))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageDeliveryKind {
    Create,
    Update,
}

/// Absence of a complete snapshot requests a fetch through the shared executor.
/// The adapter must not turn missing update fields into empty content/roles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDelivery {
    pub kind: MessageDeliveryKind,
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub message_id: String,
    pub snapshot: Option<AutomodMessage>,
    /// Immutable CREATE facts awaiting authoritative member roles. Not an
    /// inspectable snapshot; enrichment may replace only its role IDs.
    pub create_pending_roles: Option<AutomodMessage>,
    /// Discord's stable edit timestamp, not the gateway receipt timestamp.
    pub edited_timestamp_ms: Option<u64>,
    pub observed_timestamp_ms: u64,
}

impl MessageDelivery {
    /// Probe and inspect the same repeat window, including on delayed edits.
    fn inspection_message(&self) -> Option<Cow<'_, AutomodMessage>> {
        let mut message = Cow::Borrowed(self.snapshot.as_ref()?);
        if self.kind == MessageDeliveryKind::Update {
            message.to_mut().observed_timestamp_ms = self
                .edited_timestamp_ms
                .unwrap_or(self.observed_timestamp_ms);
        }
        Some(message)
    }
}

/// Receipt timestamps are deliberately excluded: gateway retries must retain
/// identity. Creates key on message ID; edits key on stable revision + facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryKey {
    pub guild_id: String,
    pub message_id: String,
    pub kind: MessageDeliveryKind,
    pub dry_run: bool,
    pub request_hash: String,
}

impl DeliveryKey {
    #[must_use]
    pub fn from_delivery(delivery: &MessageDelivery, dry_run: bool) -> Option<Self> {
        use sha2::{Digest, Sha256};
        let message = delivery.snapshot.as_ref()?;
        let guild_id = delivery.guild_id.as_ref()?;
        if &message.guild_id != guild_id
            || message.channel_id != delivery.channel_id
            || message.message_id != delivery.message_id
        {
            return None;
        }
        let mut mentions = message.mentioned_user_ids.clone();
        let mut attachments = message.attachment_names.clone();
        mentions.sort();
        attachments.sort();
        let revision = match delivery.kind {
            MessageDeliveryKind::Create => {
                serde_json::json!(["create", guild_id, delivery.message_id])
            }
            MessageDeliveryKind::Update => serde_json::json!([
                "update",
                guild_id,
                delivery.message_id,
                delivery.channel_id,
                message.author_id,
                message.author_is_bot,
                mentions,
                attachments,
                message.content,
                delivery.edited_timestamp_ms,
            ]),
        };
        let request_hash = hex::encode(Sha256::digest(revision.to_string().as_bytes()));
        Some(Self {
            guild_id: guild_id.clone(),
            message_id: delivery.message_id.clone(),
            kind: delivery.kind,
            dry_run,
            request_hash,
        })
    }

    /// Whether `now`, the message as it was read later, was not edited after the delivery
    /// with this key.
    #[must_use]
    pub fn is_revision(&self, now: &MessageDelivery) -> bool {
        match self.kind {
            MessageDeliveryKind::Create => now.edited_timestamp_ms.is_none(),
            MessageDeliveryKind::Update => {
                Self::from_delivery(now, self.dry_run).as_ref() == Some(self)
            }
        }
    }

    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            MessageDeliveryKind::Create => "create",
            MessageDeliveryKind::Update => "update",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViolationRecord {
    pub count: u64,
    pub inserted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunnelDisposition {
    Accept,
    CaptureOnly,
    None,
}

impl MessageDeliveryKind {
    #[must_use]
    pub fn funnel(self, matched: bool) -> FunnelDisposition {
        match self {
            Self::Update => FunnelDisposition::None,
            Self::Create if matched => FunnelDisposition::CaptureOnly,
            Self::Create => FunnelDisposition::Accept,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSubject {
    pub guild_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub author_id: String,
}

impl MessageSubject {
    #[must_use]
    pub fn is_of(&self, message: &AutomodMessage) -> bool {
        message.guild_id == self.guild_id
            && message.channel_id == self.channel_id
            && message.message_id == self.message_id
            && message.author_id == self.author_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomodMatch {
    pub subject: MessageSubject,
    pub filter: AutomodFilter,
    /// For [`AutomodFilter::RepeatedMessage`]: how many milliseconds before this message
    /// its identical earlier ones came. A later look needs them to judge the repeat by the
    /// settings of that moment, because the history has moved on. Empty for other filters,
    /// and without copies that [`AutomodRuntime::inspect_unrecorded`] saw.
    pub earlier_copies_ms: Vec<u64>,
    pub funnel: FunnelDisposition,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inspection {
    Ignore,
    FetchMessage {
        guild_id: String,
        channel_id: String,
        message_id: String,
    },
    /// Identity mismatch or unavailable facts: no downstream award or mutation.
    Unavailable,
    Accepted(FunnelDisposition),
    Matched(AutomodMatch),
}

pub struct AutomodRuntime {
    config: AutomodConfig,
    scope: AutomodScope,
    staging_preview_until: Option<OffsetDateTime>,
    repeats: RepeatTracker,
    /// Newest message-clock observation. The maintenance tick never expires
    /// repeat history against a wall clock ahead of it, so a resumed batch
    /// of delayed creates keeps the history it still needs.
    newest_observation_ms: Option<u64>,
}

impl AutomodRuntime {
    #[must_use]
    pub fn new(config: AutomodConfig, scope: AutomodScope) -> Self {
        Self {
            config,
            scope,
            staging_preview_until: None,
            repeats: RepeatTracker::default(),
            newest_observation_ms: None,
        }
    }

    /// Construct the isolated runtime after protected staging admission.
    /// The caller must bind the supplied deadline to the authenticated lease.
    #[must_use]
    pub fn new_staging_preview(
        mut config: AutomodConfig,
        application_id: &str,
        guild_id: &str,
        expires_at: OffsetDateTime,
    ) -> Option<Self> {
        if application_id != STAGING_BOT_APPLICATION_ID
            || guild_id != STAGING_GUILD_ID
            || !config.enabled
            || expires_at <= OffsetDateTime::now_utc()
        {
            return None;
        }
        config.dry_run = true;
        let mut runtime = Self::new(
            config,
            AutomodScope {
                guild_id: guild_id.to_owned(),
                live_approved: false,
            },
        );
        runtime.staging_preview_until = Some(expires_at);
        Some(runtime)
    }

    /// The protected preview mode remains in force after expiry.
    #[must_use]
    pub fn is_staging_preview(&self) -> bool {
        self.staging_preview_until.is_some()
    }

    #[must_use]
    pub fn dry_run(&self) -> bool {
        self.config.dry_run
    }

    /// Hot-reload the content policy without a restart (TOG-19027): the live
    /// settings snapshot rebuilds the policy and the enforce flag, while the
    /// boot-time `enabled` gate, guild scope and repeat history are preserved.
    /// Returns true when anything observable changed.
    pub fn apply_live_config(&mut self, config: &AutomodConfig) -> bool {
        let dry_run = self.is_staging_preview() || config.dry_run;
        if self.config.policy == config.policy && self.config.dry_run == dry_run {
            return false;
        }
        self.config.policy = config.policy.clone();
        self.config.dry_run = dry_run;
        true
    }

    #[must_use]
    #[cfg(test)]
    pub fn policy(&self) -> &crate::automod::AutomodPolicy {
        &self.config.policy
    }

    /// Activation fence applied BEFORE any claim, fetch or inspection: a
    /// guild delivery inside the approved scope with automod enabled. DMs,
    /// other guilds and a disabled config take the ordinary funnel path.
    #[must_use]
    pub fn admits(&self, guild_id: Option<&str>) -> bool {
        self.config.enabled
            && guild_id.is_some_and(|guild_id| self.scope.permits(guild_id))
            && self
                .staging_preview_until
                .is_none_or(|end| OffsetDateTime::now_utc() < end)
    }

    /// Clone the live effective config for one preview evaluation (automod
    /// preview spec §5.0). The handler calls this under the runtime lock so
    /// one evaluation sees one config; it must never call
    /// `AutomodConfig::from_env` itself, which would miss live-snapshot
    /// overlays and last-good-policy fallback and could contradict the next
    /// real message.
    #[must_use]
    pub fn effective_config(&self) -> AutomodConfig {
        self.config.clone()
    }

    /// Evaluate one synthetic preview message read-only (automod preview
    /// spec §5.1): first-match verdict over the invoker's own live repeat
    /// history, exactly as [`preview_automod`]. Never expires rows, never
    /// advances `newest_observation_ms`, never inspects, claims, or plans —
    /// the tracker is byte-identical afterwards, so a preview can neither
    /// build nor break a real streak.
    #[must_use]
    pub fn preview(&self, message: &AutomodMessage, mention_count: usize) -> PreviewVerdict {
        preview_automod(message, mention_count, &self.config, &self.repeats)
    }

    /// Only the repeat rule depends on history that dies with this worker.
    /// Probe it without advancing the tracker before we own the delivery.
    #[must_use]
    pub fn would_repeat(&self, delivery: &MessageDelivery) -> bool {
        let Some(message) = delivery.inspection_message() else {
            return false;
        };
        let policy = &self.config.policy;
        if policy.is_exempt(&message) {
            return false;
        }
        let normalized = normalize_content(&message.content);
        !normalized.is_empty()
            && policy.is_repeat(&self.repeats.copy_ages(&message, &normalized, policy, true))
            && !has_bad_word(&normalized, &policy.bad_words)
    }

    /// Whether a match that another process decided still holds. `delivery` is
    /// the claimed one and `now` the same message as Discord shows it now.
    /// Read-only, like [`Self::preview`]. Any rule keeps the match. A repeat
    /// needs no second proof while the message is unedited, because a restart
    /// loses the history that proved it.
    #[must_use]
    pub fn still_matches(
        &self,
        matched: &AutomodMatch,
        delivery: &MessageDelivery,
        now: &MessageDelivery,
    ) -> bool {
        let Some(message) = &now.snapshot else {
            return false;
        };
        match self
            .preview(message, message.mentioned_user_ids.len())
            .result
        {
            PreviewResult::Matched => true,
            PreviewResult::NoMatch => {
                matched.filter == AutomodFilter::RepeatedMessage
                    && now.edited_timestamp_ms == delivery.edited_timestamp_ms
            }
            PreviewResult::Exempt | PreviewResult::Partial => false,
        }
    }

    /// The shared maintenance tick can expire idle authors without receiving
    /// another message. This does not inspect content or create any effects.
    pub fn expire_repeat_history(&mut self, now_ms: u64) {
        let now_ms = match self.newest_observation_ms {
            Some(newest) if now_ms > newest => newest,
            _ => now_ms,
        };
        self.repeats
            .expire(now_ms, self.config.policy.repeated_message_window_seconds);
    }

    #[must_use]
    pub fn guild_id(&self) -> &str {
        &self.scope.guild_id
    }

    /// Call only after winning the durable delivery claim. Retries must replay
    /// the stored outcome, not observe the repeat tracker or award the funnel.
    pub fn inspect(&mut self, delivery: &MessageDelivery) -> Inspection {
        self.inspect_as(delivery, RepeatObservation::Create, false)
    }

    /// [`Self::inspect`] for a delivery of which nothing may be stored. Its content counts
    /// for later repeats, but no later match says when it came.
    pub fn inspect_unrecorded(&mut self, delivery: &MessageDelivery) -> Inspection {
        self.inspect_as(delivery, RepeatObservation::UnrecordedCreate, false)
    }

    /// Capture the live history before inserting this delivery can evict an older copy.
    /// Only the inspection may go to the ledger. The second result stays with the worker.
    pub fn inspect_for_lane(
        &mut self,
        delivery: &MessageDelivery,
        on_record: bool,
        repeated: bool,
    ) -> (Inspection, Vec<u64>) {
        let ages = delivery
            .inspection_message()
            .map_or_else(Vec::new, |message| {
                self.repeats.copy_ages(
                    &message,
                    &normalize_content(&message.content),
                    &self.config.policy,
                    false,
                )
            });
        let observation = if on_record {
            RepeatObservation::Create
        } else {
            RepeatObservation::UnrecordedCreate
        };
        (self.inspect_as(delivery, observation, repeated), ages)
    }

    fn inspect_as(
        &mut self,
        delivery: &MessageDelivery,
        create: RepeatObservation,
        repeated: bool,
    ) -> Inspection {
        let Some(guild_id) = delivery.guild_id.as_deref() else {
            return Inspection::Ignore;
        };
        if self.is_staging_preview() || !self.scope.permits(guild_id) {
            return Inspection::Ignore;
        }
        if !self.config.enabled {
            return Inspection::Accepted(delivery.kind.funnel(false));
        }
        let Some(message) = delivery.inspection_message() else {
            return Inspection::FetchMessage {
                guild_id: guild_id.to_owned(),
                channel_id: delivery.channel_id.clone(),
                message_id: delivery.message_id.clone(),
            };
        };
        if message.guild_id != guild_id
            || message.channel_id != delivery.channel_id
            || message.message_id != delivery.message_id
        {
            return Inspection::Unavailable;
        }
        if self.config.policy.is_exempt(&message) {
            return Inspection::Accepted(delivery.kind.funnel(false));
        }
        let observation = match delivery.kind {
            MessageDeliveryKind::Create => {
                self.repeats.expire(
                    message.observed_timestamp_ms,
                    self.config.policy.repeated_message_window_seconds,
                );
                self.newest_observation_ms = Some(
                    self.newest_observation_ms
                        .map_or(message.observed_timestamp_ms, |newest| {
                            newest.max(message.observed_timestamp_ms)
                        }),
                );
                create
            }
            MessageDeliveryKind::Update if delivery.edited_timestamp_ms.is_some() => {
                RepeatObservation::Revision
            }
            MessageDeliveryKind::Update => RepeatObservation::UnstampedUpdate,
        };
        let Some((filter, earlier_copies_ms)) = match_automod_with_clock(
            &message,
            &self.config.policy,
            &mut self.repeats,
            observation,
        )
        .or_else(|| repeated.then(|| (AutomodFilter::RepeatedMessage, Vec::new()))) else {
            return Inspection::Accepted(delivery.kind.funnel(false));
        };
        let message = message.into_owned();
        Inspection::Matched(AutomodMatch {
            subject: MessageSubject {
                guild_id: message.guild_id,
                channel_id: message.channel_id,
                message_id: message.message_id,
                author_id: message.author_id,
            },
            filter,
            earlier_copies_ms,
            funnel: delivery.kind.funnel(true),
        })
    }

    /// The filter that a matched message breaks as it is now, under the current policy.
    /// `None` when it breaks none. The earlier copies that were found with the match
    /// count too, unless the message was `edited` since. Records nothing.
    pub fn filter_now(
        &mut self,
        matched: &AutomodMatch,
        now: &AutomodMessage,
        edited: bool,
    ) -> Option<AutomodFilter> {
        if !matched.subject.is_of(now) || self.config.policy.is_exempt(now) {
            return None;
        }
        let repeated = !edited
            && matched.filter == AutomodFilter::RepeatedMessage
            && self.config.policy.is_repeat(&matched.earlier_copies_ms);
        let by_itself = match_automod_with_clock(
            now,
            &self.config.policy,
            &mut self.repeats,
            RepeatObservation::UnstampedUpdate,
        )
        .map(|(filter, _)| filter);
        // Only a bad word comes before a repeat.
        if repeated && by_itself != Some(AutomodFilter::BadWords) {
            return Some(AutomodFilter::RepeatedMessage);
        }
        by_itself
    }

    /// The current settings without repeat history.
    #[must_use]
    pub fn without_repeat_history(&self) -> Self {
        Self::new(self.config.clone(), self.scope.clone())
    }

    /// Recovery reads membership again during target resolution. A bypass
    /// granted since the message lookup still exempts this author.
    #[must_use]
    pub fn bypasses_automod(&self, facts: &TargetFacts) -> bool {
        facts
            .target
            .role_ids
            .iter()
            .any(|id| self.config.policy.bypass_role_ids.contains(id))
    }

    /// Resolve protection BEFORE recording a violation or executing any effect.
    /// Dry run deliberately needs no target fetch and never increments the ledger.
    #[must_use]
    pub fn target_gate(&self, matched: &AutomodMatch, facts: Option<&TargetFacts>) -> TargetGate {
        if !self.scope.permits(&matched.subject.guild_id) || !self.config.enabled {
            return TargetGate::Unavailable;
        }
        if self.config.dry_run {
            return TargetGate::DryRun;
        }
        let Some(facts) = facts else {
            return TargetGate::Unavailable;
        };
        if facts.target.user_id != matched.subject.author_id {
            return TargetGate::Unavailable;
        }
        match moderation_target_protection(&facts.target, &facts.policy) {
            Some(reason) => TargetGate::Protected(reason),
            None => TargetGate::Allowed,
        }
    }

    /// Plans only: the shared executor owns deletion, warning and timeout I/O.
    /// `violation_count` comes from the atomic store; protected matches still
    /// count, as in legacy, but an unresolved target is safe to retry and counts
    /// nothing. Warn/timeout hierarchy refusal does not undo the exact deletion.
    #[must_use]
    pub fn plan(
        &self,
        matched: &AutomodMatch,
        violation: ViolationRecord,
        facts: Option<&TargetFacts>,
    ) -> EnforcementPlan {
        let violation_count = violation.count;
        let gate = self.target_gate(matched, facts);
        let sanction = sanction_for(violation_count, &self.config.policy.sanctions);
        let mut plan = EnforcementPlan {
            subject: matched.subject.clone(),
            filter: matched.filter,
            funnel: matched.funnel,
            sanction,
            violation_count: (!matches!(gate, TargetGate::DryRun | TargetGate::Unavailable))
                .then_some(violation_count),
            outcome: PlanOutcome::Ready,
            effects: Vec::new(),
        };
        if matches!(gate, TargetGate::Allowed | TargetGate::Protected(_)) && !violation.inserted {
            plan.outcome = PlanOutcome::AlreadyProcessed;
            return plan;
        }
        if gate == TargetGate::Allowed && violation_count == 0 {
            plan.outcome = PlanOutcome::Unavailable;
            plan.violation_count = None;
            return plan;
        }
        match gate {
            TargetGate::DryRun => plan.outcome = PlanOutcome::DryRun,
            TargetGate::Unavailable => plan.outcome = PlanOutcome::Unavailable,
            TargetGate::Protected(reason) => plan.outcome = PlanOutcome::Protected(reason),
            TargetGate::Allowed => {
                plan.effects.push(AutomodEffect::DeleteMessage);
                if sanction.action != SanctionAction::Delete {
                    let facts = facts.expect("allowed gate has target facts");
                    if facts.bot_permissions & PERM_MODERATE_MEMBERS == 0
                        || facts.bot_highest_role_position <= facts.target.highest_role_position
                    {
                        plan.outcome = PlanOutcome::SanctionRefused;
                    } else {
                        match sanction.action {
                            SanctionAction::Warn => plan.effects.push(AutomodEffect::WarnMember),
                            SanctionAction::Timeout => {
                                plan.effects.push(AutomodEffect::TimeoutMember {
                                    seconds: sanction.timeout_seconds.unwrap_or(600),
                                })
                            }
                            SanctionAction::Delete => unreachable!(),
                        }
                    }
                }
            }
        }
        plan
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFacts {
    pub target: ModerationTarget,
    pub policy: ModerationPolicy,
    pub bot_highest_role_position: i64,
    pub bot_permissions: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetGate {
    DryRun,
    Unavailable,
    Protected(TargetProtection),
    Allowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomodEffect {
    DeleteMessage,
    WarnMember,
    TimeoutMember { seconds: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanOutcome {
    AlreadyProcessed,
    DryRun,
    Unavailable,
    Protected(TargetProtection),
    SanctionRefused,
    Ready,
}

/// IDs and reason code only; never persist message content or matched excerpts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcementPlan {
    pub subject: MessageSubject,
    pub filter: AutomodFilter,
    pub funnel: FunnelDisposition,
    pub sanction: AutomodSanction,
    pub violation_count: Option<u64>,
    pub outcome: PlanOutcome,
    pub effects: Vec<AutomodEffect>,
}

/// Execution receipt, not a plan: `deleted` is true only after confirmed REST
/// success. Completion has no arbitrary metadata field to smuggle message text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredOutcome {
    pub matched: bool,
    pub deleted: bool,
    pub outcome: CompletionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionKind {
    Accepted,
    AlreadyProcessed,
    DryRun,
    Protected,
    Deleted,
    Warned,
    TimedOut,
    SanctionRefused,
}

impl CompletionKind {
    /// Fixed 8-value outcome vocabulary for metrics labels. No message text,
    /// excerpts or user IDs ever become labels; callers pass only this.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::AlreadyProcessed => "already_processed",
            Self::DryRun => "dry_run",
            Self::Protected => "protected",
            Self::Deleted => "deleted",
            Self::Warned => "warned",
            Self::TimedOut => "timed_out",
            Self::SanctionRefused => "sanction_refused",
        }
    }
}

/// Store-agnostic arbitration outcome, mirroring the durable store's claim
/// result so the shared activation orchestrator (TOG-10261) runs against
/// `AutomodStore` in production and an in-memory ledger in fast tests.
#[derive(Debug)]
pub enum LedgerClaim<C> {
    Acquired(C),
    InFlight,
    Replayed(StoredOutcome),
    /// Released pre-count claim with its preserved decision: replay these
    /// IDs/reason code without re-running the mutable repeat tracker.
    Preserved(C, AutomodMatch),
    /// Claim of an owner that died before it sent anything, with the match it
    /// had decided, if any, and whether the original repeat probe matched.
    /// Time has passed: check the message again first.
    Recovered(C, Option<AutomodMatch>, bool),
}

/// A stored match that no process owns: nothing is counted and nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingMatch {
    pub key: DeliveryKey,
    pub matched: AutomodMatch,
    /// When the delivery was first claimed.
    pub claimed_at_iso: String,
}

/// Claim-ledger seam for the shared activation orchestrator. One method per
/// durable store operation it needs. Implementations must honour the store
/// contract: claims fence stale completions, counting is insert-first
/// idempotent per message, only an active unmutated enforce claim can carry a
/// preserved decision, nothing releases a started or counted claim, and
/// nothing takes over a claim that has a live owner or a started mutation.
pub trait AutomodClaimLedger: Send + Sync + 'static {
    type Claim: Send + Sync;
    /// It goes to the log, so its text must hold no credential.
    type Error: std::fmt::Display + Send;
    /// Whether anything about a delivery on this ledger may be stored.
    const ON_RECORD: bool = true;

    fn ledger_claim(
        &self,
        key: &DeliveryKey,
    ) -> impl Future<Output = Result<LedgerClaim<Self::Claim>, Self::Error>> + Send;
    /// Durable ledgers save the read-only repeat verdict with the initial claim.
    fn ledger_claim_with_repeat(
        &self,
        key: &DeliveryKey,
        _repeated: bool,
    ) -> impl Future<Output = Result<LedgerClaim<Self::Claim>, Self::Error>> + Send {
        self.ledger_claim(key)
    }
    fn ledger_preserve(
        &self,
        claim: &Self::Claim,
        matched: &AutomodMatch,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
    fn ledger_mark_started(
        &self,
        claim: &Self::Claim,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
    fn ledger_complete(
        &self,
        claim: &Self::Claim,
        outcome: &StoredOutcome,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
    fn ledger_release(
        &self,
        claim: &Self::Claim,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
    fn ledger_record(
        &self,
        claim: &Self::Claim,
        subject: &MessageSubject,
        filter: AutomodFilter,
        at_iso: &str,
    ) -> impl Future<Output = Result<ViolationRecord, Self::Error>> + Send;
    /// The recent matches that no process owns, oldest first. Takes no claim, so a
    /// process that still works on one keeps it. A ledger that does not outlive its
    /// process has none.
    fn ledger_waiting(
        &self,
        _guild_id: &str,
    ) -> impl Future<Output = Result<Vec<WaitingMatch>, Self::Error>> + Send {
        std::future::ready(Ok(Vec::new()))
    }
}
