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

/// Message ID allowed in logs, held only when the author is on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoggedMessageId<'a>(Option<&'a str>);

impl<'a> LoggedMessageId<'a> {
    #[must_use]
    pub fn from_ledger<T: AutomodClaimLedger>(ledger: &T, subject: &'a MessageSubject) -> Self {
        Self(
            ledger
                .author_on_record(&subject.author_id)
                .then_some(subject.message_id.as_str()),
        )
    }

    #[must_use]
    pub const fn as_str(self) -> Option<&'a str> {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomodMatch {
    pub subject: MessageSubject,
    pub filter: AutomodFilter,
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
        self.repeats
            .preview_would_match(&message, &normalized, policy)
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

    /// Call only after winning the durable delivery claim. Retries must replay
    /// the stored outcome, not observe the repeat tracker or award the funnel.
    pub fn inspect(&mut self, delivery: &MessageDelivery) -> Inspection {
        self.inspect_with_history(delivery, false)
    }

    /// A replay can carry proof of a repeat from the original claim.
    pub fn inspect_with_history(
        &mut self,
        delivery: &MessageDelivery,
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
                RepeatObservation::Create
            }
            MessageDeliveryKind::Update if delivery.edited_timestamp_ms.is_some() => {
                RepeatObservation::Revision
            }
            MessageDeliveryKind::Update => RepeatObservation::UnstampedUpdate,
        };
        let Some(filter) = match_automod_with_clock(
            &message,
            &self.config.policy,
            &mut self.repeats,
            observation,
        )
        .or(repeated.then_some(AutomodFilter::RepeatedMessage)) else {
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
            funnel: delivery.kind.funnel(true),
        })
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

    fn resolve_target_gate<'a>(
        &self,
        matched: &AutomodMatch,
        facts: Option<&'a TargetFacts>,
    ) -> ResolvedTargetGate<'a> {
        if !self.scope.permits(&matched.subject.guild_id) || !self.config.enabled {
            return ResolvedTargetGate::Unavailable;
        }
        if self.config.dry_run {
            return ResolvedTargetGate::DryRun;
        }
        let Some(facts) = facts else {
            return ResolvedTargetGate::Unavailable;
        };
        if facts.target.user_id != matched.subject.author_id {
            return ResolvedTargetGate::Unavailable;
        }
        match moderation_target_protection(&facts.target, &facts.policy) {
            Some(reason) => ResolvedTargetGate::Protected(reason),
            None => ResolvedTargetGate::Allowed(facts),
        }
    }

    /// Resolve protection BEFORE recording a violation or executing any effect.
    /// Dry run deliberately needs no target fetch and never increments the ledger.
    #[must_use]
    pub fn target_gate(&self, matched: &AutomodMatch, facts: Option<&TargetFacts>) -> TargetGate {
        match self.resolve_target_gate(matched, facts) {
            ResolvedTargetGate::DryRun => TargetGate::DryRun,
            ResolvedTargetGate::Unavailable => TargetGate::Unavailable,
            ResolvedTargetGate::Protected(reason) => TargetGate::Protected(reason),
            ResolvedTargetGate::Allowed(_) => TargetGate::Allowed,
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
        let gate = self.resolve_target_gate(matched, facts);
        let sanction = sanction_for(violation_count, &self.config.policy.sanctions);
        let mut plan = EnforcementPlan {
            subject: matched.subject.clone(),
            filter: matched.filter,
            funnel: matched.funnel,
            sanction,
            violation_count: (!matches!(
                gate,
                ResolvedTargetGate::DryRun | ResolvedTargetGate::Unavailable
            ))
            .then_some(violation_count),
            outcome: PlanOutcome::Ready,
            effects: Vec::new(),
        };
        if matches!(
            gate,
            ResolvedTargetGate::Allowed(_) | ResolvedTargetGate::Protected(_)
        ) && !violation.inserted
        {
            plan.outcome = PlanOutcome::AlreadyProcessed;
            return plan;
        }
        if matches!(gate, ResolvedTargetGate::Allowed(_)) && violation_count == 0 {
            plan.outcome = PlanOutcome::Unavailable;
            plan.violation_count = None;
            return plan;
        }
        match gate {
            ResolvedTargetGate::DryRun => plan.outcome = PlanOutcome::DryRun,
            ResolvedTargetGate::Unavailable => plan.outcome = PlanOutcome::Unavailable,
            ResolvedTargetGate::Protected(reason) => plan.outcome = PlanOutcome::Protected(reason),
            ResolvedTargetGate::Allowed(facts) => {
                plan.effects.push(AutomodEffect::DeleteMessage);
                if sanction.action != SanctionAction::Delete {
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

enum ResolvedTargetGate<'a> {
    DryRun,
    Unavailable,
    Protected(TargetProtection),
    Allowed(&'a TargetFacts),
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

/// Claim-ledger seam for the shared activation orchestrator. One method per
/// durable store operation it needs. Implementations must honour the store
/// contract: claims fence stale completions, counting is insert-first
/// idempotent per message, only an active unmutated enforce claim can carry a
/// preserved decision, nothing releases a started or counted claim, and
/// nothing takes over a claim that has a live owner or a started mutation.
pub trait AutomodClaimLedger: Send + Sync {
    type Claim: Send + Sync;
    type Error: std::fmt::Display + Send;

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

    /// Whether this author is on record and may be identified via their
    /// message ID in stores or logs.
    fn author_on_record(&self, author_id: &str) -> bool;
}

#[cfg(test)]
mod tests {
    use std::future::{ready, Future};

    use super::*;

    struct StubLedger {
        recorded_author: &'static str,
    }

    impl AutomodClaimLedger for StubLedger {
        type Claim = ();
        type Error = &'static str;

        fn author_on_record(&self, author_id: &str) -> bool {
            author_id == self.recorded_author
        }

        fn ledger_claim(
            &self,
            _: &DeliveryKey,
        ) -> impl Future<Output = Result<LedgerClaim<()>, &'static str>> + Send {
            ready(Ok(LedgerClaim::Acquired(())))
        }

        fn ledger_preserve(
            &self,
            _: &(),
            _: &AutomodMatch,
        ) -> impl Future<Output = Result<bool, &'static str>> + Send {
            ready(Ok(true))
        }

        fn ledger_mark_started(
            &self,
            _: &(),
        ) -> impl Future<Output = Result<bool, &'static str>> + Send {
            ready(Ok(true))
        }

        fn ledger_complete(
            &self,
            _: &(),
            _: &StoredOutcome,
        ) -> impl Future<Output = Result<bool, &'static str>> + Send {
            ready(Ok(true))
        }

        fn ledger_release(
            &self,
            _: &(),
        ) -> impl Future<Output = Result<bool, &'static str>> + Send {
            ready(Ok(true))
        }

        fn ledger_record(
            &self,
            _: &(),
            _: &MessageSubject,
            _: AutomodFilter,
            _: &str,
        ) -> impl Future<Output = Result<ViolationRecord, &'static str>> + Send {
            ready(Ok(ViolationRecord {
                count: 1,
                inserted: true,
            }))
        }
    }

    #[test]
    fn logged_message_id_holds_id_only_for_on_record_authors() {
        let ledger = StubLedger {
            recorded_author: "1001",
        };
        let on_record = MessageSubject {
            guild_id: "1".into(),
            channel_id: "2".into(),
            message_id: "5001".into(),
            author_id: "1001".into(),
        };
        let unrecorded = MessageSubject {
            guild_id: "1".into(),
            channel_id: "2".into(),
            message_id: "5002".into(),
            author_id: "1002".into(),
        };
        let recorded_id = LoggedMessageId::from_ledger(&ledger, &on_record);
        assert_eq!(recorded_id.as_str(), Some("5001"));

        let omitted_id = LoggedMessageId::from_ledger(&ledger, &unrecorded);
        assert_eq!(omitted_id.as_str(), None);
        let debug = format!("{omitted_id:?}");
        assert!(!debug.contains("5002"), "{debug}");
        assert!(!debug.contains("1002"), "{debug}");
    }
}
