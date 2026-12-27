//! Pure anti-nuke decisions and quarantine planning (TOG-9809, slice 5).
//!
//! Ports legacy `two-bot` at `d5d1179348feb9157bcac8c875de9399d4f5c76a`:
//! `src/moderation/{containment,containmentStore,containmentDiscord}.ts`.
//! Inputs are explicit timestamps, claimed evidence, incidents and role snapshots.
//! This module neither claims durable records nor executes Discord requests;
//! `containment_store` serializes claims. The future adapter must enforce the
//! staging/identity fence before executing a plan.

use std::collections::{HashMap, HashSet};

use crate::onboarding::MentionPolicy;
use crate::raid::StaffAlertMessage;

pub const DEFAULT_CONTAINMENT_WINDOW_MS: i64 = 60_000;
pub const DEFAULT_CONTAINMENT_MAX_AGE_MS: i64 = 120_000;
pub const DEFAULT_CONTAINMENT_HEAT_THRESHOLD: u64 = 5;
pub const CONTAINMENT_FUTURE_SKEW_MS: i64 = 5_000;

pub const DANGEROUS_PERMISSIONS: u64 =
    (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 27) | (1 << 28) | (1 << 40);

/// Always-logged staff-alert event names (parity §8).
///
/// The adapter must log [`CONTAINMENT_ALERT_EVENT`] with the alert content for
/// every `Alert` signal, even when no staff channel is configured or delivery
/// fails — mirroring legacy `containmentAlert.post`, which logs before any
/// channel check. A `Suppressed` signal (repeat offence inside the
/// per-executor cooldown) must still be logged under
/// [`CONTAINMENT_SUPPRESSED_EVENT`] with guild/executor/heat/threshold fields,
/// but must not produce a second staff post. `Quiet` logs nothing.
pub const CONTAINMENT_ALERT_EVENT: &str = "containment_alert";
pub const CONTAINMENT_SUPPRESSED_EVENT: &str = "containment_alert_suppressed";
/// IDs listed inline in the staff text before `…and N more` truncation,
/// mirroring legacy `removedRoleIds.slice(0, 20)`.
pub const CONTAINMENT_ALERT_MAX_IDS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestructiveAction {
    MemberKick,
    MemberBan,
    ChannelDelete,
    RoleDelete,
    WebhookCreate,
    WebhookUpdate,
    WebhookDelete,
}

impl DestructiveAction {
    /// Legacy wire name (`member.kick`, `channel.delete`, …). Used in the
    /// staff alert only; never free user text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MemberKick => "member.kick",
            Self::MemberBan => "member.ban",
            Self::ChannelDelete => "channel.delete",
            Self::RoleDelete => "role.delete",
            Self::WebhookCreate => "webhook.create",
            Self::WebhookUpdate => "webhook.update",
            Self::WebhookDelete => "webhook.delete",
        }
    }

    /// Unsupported actions never acquire a destructive weight.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "member.kick" => Some(Self::MemberKick),
            "member.ban" => Some(Self::MemberBan),
            "channel.delete" => Some(Self::ChannelDelete),
            "role.delete" => Some(Self::RoleDelete),
            "webhook.create" => Some(Self::WebhookCreate),
            "webhook.update" => Some(Self::WebhookUpdate),
            "webhook.delete" => Some(Self::WebhookDelete),
            _ => None,
        }
    }

    #[must_use]
    pub fn weight(self) -> u64 {
        match self {
            Self::ChannelDelete | Self::RoleDelete => 3,
            _ => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestructiveAuditEvent {
    pub audit_entry_id: String,
    pub guild_id: String,
    pub executor_id: Option<String>,
    pub action: DestructiveAction,
    pub target_id: Option<String>,
    /// `None` represents an invalid timestamp; it is classified as stale.
    pub occurred_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainmentEventState {
    Observe,
    Contain,
    Ignored,
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainmentReason {
    Counted,
    Stale,
    MissingExecutor,
    TrustedExecutor,
    ProtectedExecutor,
    Future,
}

impl ContainmentReason {
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::Counted => "counted toward destructive-action heat",
            Self::Stale => "audit entry is too old to trigger a fresh incident",
            Self::MissingExecutor => "audit entry has no executor; refusing to guess",
            Self::TrustedExecutor => "executor is explicitly trusted",
            Self::ProtectedExecutor => "executor is protected from automatic containment",
            Self::Future => {
                "audit entry is more than 5 seconds in the future; refusing to count it"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainmentDisposition {
    pub state: ContainmentEventState,
    pub reason: ContainmentReason,
}

/// Evidence already accepted by the caller's durable audit-ID claim.
/// Preserve its recorded state: an ignored future entry must never become heat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedContainmentEvent {
    pub event: DestructiveAuditEvent,
    pub state: ContainmentEventState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ContainmentPolicyError {
    #[error("containment window must be positive")]
    Window,
    #[error("containment maximum event age must be positive")]
    MaxAge,
    #[error("containment heat threshold must be positive")]
    Threshold,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainmentPolicy {
    window_ms: i64,
    max_age_ms: i64,
    heat_threshold: u64,
    pub bot_user_id: Option<String>,
    pub protected_user_ids: HashSet<String>,
    pub trusted_user_ids: HashSet<String>,
}

impl Default for ContainmentPolicy {
    fn default() -> Self {
        Self {
            window_ms: DEFAULT_CONTAINMENT_WINDOW_MS,
            max_age_ms: DEFAULT_CONTAINMENT_MAX_AGE_MS,
            heat_threshold: DEFAULT_CONTAINMENT_HEAT_THRESHOLD,
            bot_user_id: None,
            protected_user_ids: HashSet::new(),
            trusted_user_ids: HashSet::new(),
        }
    }
}

impl ContainmentPolicy {
    pub fn new(
        window_ms: i64,
        max_age_ms: i64,
        heat_threshold: u64,
    ) -> Result<Self, ContainmentPolicyError> {
        if window_ms <= 0 {
            return Err(ContainmentPolicyError::Window);
        }
        if max_age_ms <= 0 {
            return Err(ContainmentPolicyError::MaxAge);
        }
        if heat_threshold == 0 {
            return Err(ContainmentPolicyError::Threshold);
        }
        Ok(Self {
            window_ms,
            max_age_ms,
            heat_threshold,
            ..Self::default()
        })
    }

    /// Occurrence-heat window; also the incident cooldown from processing time.
    #[must_use]
    pub fn window_ms(&self) -> i64 {
        self.window_ms
    }

    #[must_use]
    pub fn max_age_ms(&self) -> i64 {
        self.max_age_ms
    }

    #[must_use]
    pub fn heat_threshold(&self) -> u64 {
        self.heat_threshold
    }

    /// How long an observed event can still affect a non-stale trigger's
    /// [`Self::occurrence_heat`]: maximum event age plus one window.
    #[must_use]
    pub fn evidence_retention_ms(&self) -> i128 {
        -self.evidence_cutoff_exclusive(0)
    }

    fn oldest_fresh_at(&self, now_ms: i64) -> i128 {
        i128::from(now_ms) - i128::from(self.max_age_ms)
    }

    fn heat_lower_exclusive(&self, trigger_at_ms: i128) -> i128 {
        trigger_at_ms - i128::from(self.window_ms)
    }

    fn evidence_cutoff_exclusive(&self, now_ms: i64) -> i128 {
        self.heat_lower_exclusive(self.oldest_fresh_at(now_ms))
    }

    /// Whether an observed event at `occurred_at_ms` can still contribute to
    /// [`Self::occurrence_heat`] for a non-stale trigger at `now_ms` or later.
    #[must_use]
    pub fn retains_evidence(&self, occurred_at_ms: i64, now_ms: i64) -> bool {
        i128::from(occurred_at_ms) > self.evidence_cutoff_exclusive(now_ms)
    }

    #[must_use]
    pub fn disposition(
        &self,
        event: &DestructiveAuditEvent,
        now_ms: i64,
    ) -> ContainmentDisposition {
        use ContainmentReason as Reason;
        let reason = match event.occurred_at_ms {
            None => Reason::Stale,
            Some(at) if i128::from(at) < self.oldest_fresh_at(now_ms) => Reason::Stale,
            Some(_) => match event.executor_id.as_deref() {
                None => Reason::MissingExecutor,
                Some(id) if self.trusted_user_ids.contains(id) => Reason::TrustedExecutor,
                Some(id)
                    if self.protected_user_ids.contains(id)
                        || self.bot_user_id.as_deref() == Some(id) =>
                {
                    Reason::ProtectedExecutor
                }
                Some(_)
                    if event.occurred_at_ms.is_some_and(|at| {
                        i128::from(at) - i128::from(now_ms) > i128::from(CONTAINMENT_FUTURE_SKEW_MS)
                    }) =>
                {
                    Reason::Future
                }
                Some(_) => Reason::Counted,
            },
        };
        let state = match reason {
            Reason::Counted => ContainmentEventState::Observe,
            Reason::Stale => ContainmentEventState::Stale,
            _ => ContainmentEventState::Ignored,
        };
        ContainmentDisposition { state, reason }
    }

    /// Legacy `claimEvent` occurrence-time window, after a successful claim.
    /// `evidence` must include the newly claimed trigger and its recorded state.
    /// Duplicate IDs are counted once, but this is not a durable dedupe store.
    #[must_use]
    pub fn occurrence_heat(
        &self,
        trigger: &ClaimedContainmentEvent,
        evidence: &[ClaimedContainmentEvent],
        now_ms: i64,
    ) -> u64 {
        self.burst_from_rows(trigger, evidence.iter(), now_ms, None)
            .heat
    }

    fn burst_from_rows<'a>(
        &self,
        trigger: &ClaimedContainmentEvent,
        evidence: impl Iterator<Item = &'a ClaimedContainmentEvent>,
        now_ms: i64,
        handled: Option<&HashMap<String, HandledEntry>>,
    ) -> ContainmentBurst {
        if trigger.state != ContainmentEventState::Observe
            || handled.is_some_and(|ids| ids.contains_key(&trigger.event.audit_entry_id))
            || self.disposition(&trigger.event, now_ms).state != ContainmentEventState::Observe
        {
            return ContainmentBurst::default();
        }
        let (Some(at), Some(executor)) = (
            trigger.event.occurred_at_ms,
            trigger.event.executor_id.as_deref(),
        ) else {
            return ContainmentBurst::default();
        };
        let at = i128::from(at);
        let window = i128::from(self.window_ms);
        let lower = self.heat_lower_exclusive(at);
        let upper = (at + window).min(i128::from(now_ms) + i128::from(CONTAINMENT_FUTURE_SKEW_MS));
        let mut seen = HashSet::new();
        let mut events: Vec<_> = evidence
            .filter(|row| {
                matches!(
                    row.state,
                    ContainmentEventState::Observe | ContainmentEventState::Contain
                ) && row.event.guild_id == trigger.event.guild_id
                    && row.event.executor_id.as_deref() == Some(executor)
            })
            .filter_map(|row| {
                let occurred = row.event.occurred_at_ms?;
                (self.retains_evidence(occurred, now_ms)
                    && i128::from(occurred)
                        <= i128::from(now_ms) + i128::from(CONTAINMENT_FUTURE_SKEW_MS)
                    && seen.insert(row.event.audit_entry_id.as_str()))
                .then_some((
                    occurred,
                    row.event.audit_entry_id.as_str(),
                    row.event.action.weight(),
                ))
            })
            .collect();
        let intervention = handled.and_then(|ids| {
            events
                .iter()
                .filter_map(|&(_, id, _)| ids.get(id).map(|entry| entry.started_at))
                .max()
        });
        let prior = handled.filter(|_| intervention.is_some());
        let mut available: Vec<_> = events
            .iter()
            .copied()
            .filter(|&(time, id, _)| {
                i128::from(time) > lower
                    && i128::from(time) <= upper
                    && !prior.is_some_and(|ids| ids.contains_key(id))
            })
            .collect();
        available.sort_unstable_by_key(|(occurred, id, _)| (*occurred, *id));
        let peak_from = |mut left: usize| {
            let mut heat = 0;
            let mut max_heat = 0;
            let mut peak = 0..0;
            for (right, &(occurred, _, weight)) in available.iter().enumerate().skip(left) {
                heat += weight;
                while !self.fits_one_window(available[left].0, occurred) {
                    heat -= available[left].2;
                    left += 1;
                }
                if i128::from(occurred) >= at && heat > max_heat {
                    max_heat = heat;
                    peak = left..right + 1;
                }
            }
            (max_heat, peak)
        };
        // A late pre-intervention entry can inflate the peak while making
        // it overlap a handled window. Prefer a qualifying suffix on its own.
        if let Some(started) = intervention.filter(|&started| i128::from(started) < at) {
            let first_new = available.partition_point(|&(time, _, _)| time <= started);
            if first_new > 0 {
                let (heat, peak) = peak_from(first_new);
                if heat >= self.heat_threshold {
                    return ContainmentBurst {
                        heat,
                        windows: vec![AssignedWindow::new(&available[peak], now_ms)],
                        ..Default::default()
                    };
                }
            }
        }
        let (max_heat, peak) = peak_from(0);
        let mut burst = ContainmentBurst {
            heat: max_heat,
            ..Default::default()
        };
        if handled.is_some() && max_heat >= self.heat_threshold {
            let candidate = &available[peak];
            if !prior.is_some_and(|ids| self.shares_handled_window(&events, ids, candidate)) {
                burst.windows.push(AssignedWindow::new(candidate, now_ms));
                return burst;
            }
            burst.heat = 0;
        }
        if let Some(ids) = prior {
            events.retain(|&(_, id, _)| ids.get(id).is_none_or(|entry| entry.group.is_some()));
            events.sort_unstable();
            if let Some(reassigned) =
                self.regroup(&events, ids, &trigger.event.audit_entry_id, now_ms)
            {
                return reassigned;
            }
        }
        burst
    }

    fn shares_handled_window(
        &self,
        events: &[WeightedEntry<'_>],
        handled: &HashMap<String, HandledEntry>,
        candidate: &[WeightedEntry<'_>],
    ) -> bool {
        let mut bounds = HashMap::new();
        for &(time, id, _) in events {
            if let Some(group) = handled
                .get(id)
                .filter(|entry| candidate[0].0 <= entry.started_at)
                .and_then(|entry| entry.group)
            {
                let span = bounds
                    .entry(group)
                    .or_insert((candidate[0].0, candidate[candidate.len() - 1].0));
                span.0 = span.0.min(time);
                span.1 = span.1.max(time);
            }
        }
        bounds
            .values()
            .any(|&(first, last)| self.fits_one_window(first, last))
    }

    /// Distinct audit IDs can still describe a single occurrence window.
    fn fits_one_window(&self, first: i64, last: i64) -> bool {
        i128::from(last) - i128::from(first) < i128::from(self.window_ms)
    }

    /// Taking the earliest qualifying end leaves the longest possible suffix
    /// for the next burst. A late entry can move an earlier boundary.
    fn regroup(
        &self,
        events: &[WeightedEntry<'_>],
        handled: &HashMap<String, HandledEntry>,
        trigger: &str,
        now_ms: i64,
    ) -> Option<ContainmentBurst> {
        let replaced: HashSet<_> = events
            .iter()
            .filter_map(|&(_, id, _)| handled.get(id).and_then(|entry| entry.group))
            .collect();
        let mut reservations = Vec::new();
        let mut left = 0;
        let mut heat = 0;
        for (right, &(at, _, weight)) in events.iter().enumerate() {
            heat += weight;
            while !self.fits_one_window(events[left].0, at) {
                heat -= events[left].2;
                left += 1;
            }
            if heat >= self.heat_threshold {
                reservations.push(left..right + 1);
                left = right + 1;
                heat = 0;
            }
        }

        let assign = |ranges: &[std::ops::Range<usize>]| {
            self.assign_groups(events, handled, trigger, now_ms, &replaced, ranges)
        };
        if let Some(burst) = assign(&reservations) {
            return Some(burst);
        }
        if reservations.len() != replaced.len() + 1 {
            return None;
        }

        // A spare at the start of a window can hide a later qualifying end.
        // Work backwards so each window can release entries to its predecessor.
        let mut limit = events.len();
        for index in (1..reservations.len()).rev() {
            let previous = reservations[index - 1].start;
            let range = &reservations[index];
            let mut weight = 0;
            let mut end = limit;
            for start in (range.start + 1..limit).rev() {
                weight += events[start].2;
                while !self.fits_one_window(events[start].0, events[end - 1].0) {
                    end -= 1;
                    weight -= events[end].2;
                }
                if weight >= self.heat_threshold
                    && start < range.end
                    && self.fits_one_window(events[previous].0, events[start - 1].0)
                {
                    reservations[index] = start..end;
                    if let Some(burst) = assign(&reservations) {
                        return Some(burst);
                    }
                    break;
                }
            }
            limit = reservations[index].start;
        }
        None
    }

    fn assign_groups(
        &self,
        events: &[WeightedEntry<'_>],
        handled: &HashMap<String, HandledEntry>,
        trigger: &str,
        now_ms: i64,
        replaced: &HashSet<u64>,
        reservations: &[std::ops::Range<usize>],
    ) -> Option<ContainmentBurst> {
        // A correction must leave spare entries available for a future burst.
        // For an additional burst, include each qualifying end up to the next reservation.
        let mut groups = Vec::new();
        let mut trigger_group = None;
        for (index, range) in reservations.iter().enumerate() {
            let mut end = range.end;
            if reservations.len() > replaced.len() {
                let limit = reservations
                    .get(index + 1)
                    .map_or(events.len(), |next| next.start);
                while end < limit && self.fits_one_window(events[range.start].0, events[end].0) {
                    end += 1;
                }
            }
            let group = &events[range.start..end];
            if group.iter().any(|&(_, id, _)| id == trigger) {
                let heat = group.iter().map(|&(_, _, weight)| weight).sum();
                trigger_group = Some((groups.len(), heat));
                groups.push(group);
            } else if group.iter().any(|&(_, id, _)| handled.contains_key(id)) {
                groups.push(group);
            }
        }
        let (trigger_index, trigger_heat) = trigger_group?;
        let additional = groups.len() == replaced.len() + 1;
        if !additional && groups.len() != replaced.len() {
            return None;
        }
        let mut covered = HashSet::new();
        let mut windows = Vec::new();
        for (index, group) in groups.iter().enumerate() {
            let started_at = if additional && index == trigger_index {
                now_ms
            } else {
                let prior = group
                    .iter()
                    .filter_map(|&(_, id, _)| handled.get(id))
                    .find(|entry| entry.group.is_some_and(|id| covered.insert(id)))?;
                prior.started_at
            };
            windows.push(AssignedWindow::new(group, started_at));
        }
        if additional
            && windows.windows(2).any(|pair| {
                let (earlier, later) = (&pair[0], &pair[1]);
                later.entries[0].1 <= earlier.started_at
                    && self.fits_one_window(
                        earlier.entries[0].1,
                        later.entries[later.entries.len() - 1].1,
                    )
            })
        {
            return None;
        }
        Some(ContainmentBurst {
            heat: if additional { trigger_heat } else { 0 },
            windows,
            replaced: replaced.clone(),
        })
    }

    /// Propose, but do not claim, an incident. The adapter must recheck blockers
    /// and insert the incident atomically under a guild/executor lock.
    #[must_use]
    pub fn incident_candidate(
        &self,
        trigger: &ClaimedContainmentEvent,
        evidence: &[ClaimedContainmentEvent],
        incidents: &[ContainmentIncident],
        now_ms: i64,
    ) -> Option<ContainmentIncident> {
        match self.signal(trigger, evidence, incidents, now_ms) {
            ContainmentSignal::Alert(incident) => Some(incident),
            ContainmentSignal::Suppressed { .. } | ContainmentSignal::Quiet => None,
        }
    }

    /// Per-executor cooldown signal with a still-logged suppression proof.
    ///
    /// `Alert` carries the same proposal `incident_candidate` would return.
    /// `Suppressed` means heat reached threshold but a same-guild/executor
    /// incident is still blocking: the adapter must log (see
    /// [`CONTAINMENT_SUPPRESSED_EVENT`]) and must not post a second staff
    /// alert. `Quiet` means below threshold or unattributable: no log and no
    /// post. Cooldowns are isolated by guild *and* executor; expiry releases
    /// every state except `Uncertain` (see [`ContainmentIncident::blocks`]).
    #[must_use]
    pub fn signal(
        &self,
        trigger: &ClaimedContainmentEvent,
        evidence: &[ClaimedContainmentEvent],
        incidents: &[ContainmentIncident],
        now_ms: i64,
    ) -> ContainmentSignal {
        let heat = self.occurrence_heat(trigger, evidence, now_ms);
        if heat < self.heat_threshold {
            return ContainmentSignal::Quiet;
        }
        let Some(executor) = trigger.event.executor_id.as_deref() else {
            return ContainmentSignal::Quiet;
        };
        if incidents
            .iter()
            .any(|incident| incident.blocks(&trigger.event.guild_id, executor, now_ms))
        {
            return ContainmentSignal::Suppressed {
                guild_id: trigger.event.guild_id.clone(),
                executor_id: executor.to_owned(),
                heat,
                threshold: self.heat_threshold,
            };
        }
        ContainmentSignal::Alert(ContainmentIncident {
            id: trigger.event.audit_entry_id.clone(),
            guild_id: trigger.event.guild_id.clone(),
            executor_id: executor.to_owned(),
            heat,
            state: ContainmentIncidentState::Containing,
            cooldown_until_ms: now_ms.saturating_add(self.window_ms),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainmentIncidentState {
    Containing,
    Contained,
    DryRun,
    Refused,
    Uncertain,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainmentIncident {
    /// The triggering audit-entry ID, not a generated retry ID.
    pub id: String,
    pub guild_id: String,
    pub executor_id: String,
    pub heat: u64,
    pub state: ContainmentIncidentState,
    pub cooldown_until_ms: i64,
}

impl ContainmentIncidentState {
    /// Legacy `completeIncident` outcome spelling used in the staff alert head.
    #[must_use]
    pub fn outcome_label(self) -> &'static str {
        match self {
            Self::Containing => "containing",
            Self::Contained => "contained",
            Self::DryRun => "dry_run",
            Self::Refused => "refused",
            Self::Uncertain => "uncertain",
            Self::Failed => "failed",
        }
    }
}

impl ContainmentIncident {
    #[must_use]
    pub fn is_active(&self, now_ms: i64) -> bool {
        self.state == ContainmentIncidentState::Uncertain || self.cooldown_until_ms > now_ms
    }

    #[must_use]
    pub fn blocks(&self, guild_id: &str, executor_id: &str, now_ms: i64) -> bool {
        self.guild_id == guild_id && self.executor_id == executor_id && self.is_active(now_ms)
    }
}

/// Result of recording an unrecorded audit entry in [`UnrecordedContainment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnrecordedObservation {
    Observed(ClaimedContainmentEvent),
    Rejected(ContainmentDisposition),
    Duplicate,
}

type WeightedEntry<'a> = (i64, &'a str, u64);

#[derive(Debug, Clone, PartialEq, Eq)]
struct AssignedWindow {
    started_at: i64,
    entries: Vec<(String, i64)>,
}

impl AssignedWindow {
    fn new(rows: &[WeightedEntry<'_>], started_at: i64) -> Self {
        Self {
            started_at,
            entries: rows
                .iter()
                .map(|&(at, id, _)| (id.to_owned(), at))
                .collect(),
        }
    }
}

/// Heat and the evidence allocation for an incident or a correction to prior windows.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ContainmentBurst {
    pub heat: u64,
    windows: Vec<AssignedWindow>,
    replaced: HashSet<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HandledEntry {
    at: i64,
    started_at: i64,
    /// Once any member expires, the remaining IDs stay used but cannot be reassigned.
    group: Option<u64>,
}

/// Retained evidence from both storage paths and incidents that must not be persisted.
///
/// Retention derives from [`ContainmentPolicy::retains_evidence`] so no
/// observed entry is evicted while a non-stale late entry can still count it in
/// [`ContainmentPolicy::occurrence_heat`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UnrecordedContainment {
    events: Vec<ClaimedContainmentEvent>,
    incidents: Vec<ContainmentIncident>,
    handled: HashMap<String, HandledEntry>,
    next_group: u64,
}

impl UnrecordedContainment {
    pub fn prune(&mut self, policy: &ContainmentPolicy, now_ms: i64) {
        self.events.retain(|row| {
            row.event
                .occurred_at_ms
                .is_some_and(|at| policy.retains_evidence(at, now_ms))
        });
        self.incidents.retain(|incident| incident.is_active(now_ms));
        let mut incomplete = HashSet::<u64>::new();
        self.handled.retain(|_, entry| {
            let keep = policy.retains_evidence(entry.at, now_ms);
            if !keep {
                incomplete.extend(entry.group);
            }
            keep
        });
        if !incomplete.is_empty() {
            for entry in self.handled.values_mut() {
                entry.group = entry.group.filter(|group| !incomplete.contains(group));
            }
        }
    }

    /// Assign evidence to incidents that have already started.
    pub fn mark_handled(&mut self, burst: ContainmentBurst) {
        self.handled.retain(|_, entry| {
            entry
                .group
                .is_none_or(|group| !burst.replaced.contains(&group))
        });
        for window in burst.windows {
            self.next_group += 1;
            for (id, at) in window.entries {
                self.handled.insert(
                    id,
                    HandledEntry {
                        at,
                        started_at: window.started_at,
                        group: Some(self.next_group),
                    },
                );
            }
        }
    }

    /// The store reads only one window around a trigger. Retain the claimed
    /// row so an adjacent window can be reconstructed after a late delivery.
    pub fn remember_recorded(&mut self, trigger: &ClaimedContainmentEvent) {
        if trigger.state == ContainmentEventState::Observe {
            self.events.push(trigger.clone());
        }
    }

    pub fn observe(
        &mut self,
        policy: &ContainmentPolicy,
        event: DestructiveAuditEvent,
        now_ms: i64,
    ) -> UnrecordedObservation {
        self.prune(policy, now_ms);
        let disposition = policy.disposition(&event, now_ms);
        if disposition.state != ContainmentEventState::Observe {
            return UnrecordedObservation::Rejected(disposition);
        }
        if self
            .events
            .iter()
            .any(|row| row.event.audit_entry_id == event.audit_entry_id)
        {
            return UnrecordedObservation::Duplicate;
        }
        let claimed = ClaimedContainmentEvent {
            event,
            state: disposition.state,
        };
        self.events.push(claimed.clone());
        UnrecordedObservation::Observed(claimed)
    }

    pub fn record_incident(&mut self, incident: ContainmentIncident, now_ms: i64) {
        self.incidents.retain(|row| row.is_active(now_ms));
        if incident.is_active(now_ms) {
            self.incidents.push(incident);
        }
    }

    #[must_use]
    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    #[must_use]
    pub fn incident_count(&self) -> usize {
        self.incidents.len()
    }

    #[must_use]
    pub fn occurrence_heat(
        &self,
        policy: &ContainmentPolicy,
        trigger: &ClaimedContainmentEvent,
        stored_evidence: &[ClaimedContainmentEvent],
        now_ms: i64,
    ) -> u64 {
        self.candidate(policy, trigger, stored_evidence, now_ms)
            .heat
    }

    /// Save a correction to already handled windows before any of their IDs
    /// expire. A new incident still needs the worker's cooldown and store checks.
    #[must_use]
    pub fn burst(
        &mut self,
        policy: &ContainmentPolicy,
        trigger: &ClaimedContainmentEvent,
        stored_evidence: &[ClaimedContainmentEvent],
        now_ms: i64,
    ) -> ContainmentBurst {
        let candidate = self.candidate(policy, trigger, stored_evidence, now_ms);
        if !candidate.windows.is_empty() && candidate.windows.len() == candidate.replaced.len() {
            self.mark_handled(candidate);
            return ContainmentBurst::default();
        }
        candidate
    }

    fn candidate(
        &self,
        policy: &ContainmentPolicy,
        trigger: &ClaimedContainmentEvent,
        stored_evidence: &[ClaimedContainmentEvent],
        now_ms: i64,
    ) -> ContainmentBurst {
        policy.burst_from_rows(
            trigger,
            stored_evidence.iter().chain(&self.events),
            now_ms,
            Some(&self.handled),
        )
    }

    #[must_use]
    pub fn blocks(&self, guild_id: &str, executor_id: &str, now_ms: i64) -> bool {
        self.incidents
            .iter()
            .any(|incident| incident.blocks(guild_id, executor_id, now_ms))
    }
}

/// Per-executor cooldown signal. The adapter must log `Alert` under
/// [`CONTAINMENT_ALERT_EVENT`] (with the staff text) and `Suppressed` under
/// [`CONTAINMENT_SUPPRESSED_EVENT`]; `Quiet` logs nothing. Only `Alert`
/// authorizes a staff-channel post, and that post must use
/// [`ContainmentAlert::staff_message`] (`MentionPolicy::None`: empty parse,
/// no explicit recipients, no DMs/pings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainmentSignal {
    Alert(ContainmentIncident),
    Suppressed {
        guild_id: String,
        executor_id: String,
        heat: u64,
        threshold: u64,
    },
    Quiet,
}

/// Staff-alert proposal, not permission to post. Mirrors legacy
/// `formatContainmentAlert` (`src/discord/containmentAlert.ts`, blob
/// `b3a0e19e6a4230748459b962ae6efd5829005c78`): the head, executor/action/
/// target line, incident/audit-entry line, removed-role line (capped at
/// [`CONTAINMENT_ALERT_MAX_IDS`]), restore line, and flag-only footer. Only
/// snowflake IDs, the legacy wire action name, heat/threshold counters and the
/// outcome label appear here — never tokens, options, or user text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainmentAlert {
    pub guild_id: String,
    /// Triggering audit-entry ID; equals the [`ContainmentIncident`] `id` so
    /// staff can correlate the alert to the guild audit-log entry.
    pub incident_id: String,
    pub executor_id: Option<String>,
    pub action: DestructiveAction,
    pub target_id: Option<String>,
    pub heat: u64,
    pub threshold: u64,
    pub outcome: ContainmentIncidentState,
    pub removed_role_ids: Vec<String>,
}

impl ContainmentAlert {
    /// Build the proposal from the completed incident and its trigger. The
    /// adapter supplies the post-execution `outcome` and confirmed removals;
    /// `heat`/`threshold` come from the incident proposal.
    #[must_use]
    pub fn from_trigger(
        trigger: &DestructiveAuditEvent,
        heat: u64,
        threshold: u64,
        outcome: ContainmentIncidentState,
        removed_role_ids: Vec<String>,
    ) -> Self {
        Self {
            guild_id: trigger.guild_id.clone(),
            incident_id: trigger.audit_entry_id.clone(),
            executor_id: trigger.executor_id.clone(),
            action: trigger.action,
            target_id: trigger.target_id.clone(),
            heat,
            threshold,
            outcome,
            removed_role_ids,
        }
    }

    /// Pinned staff text with [`MentionPolicy::None`]. The executor must send
    /// with empty mention parsing and no explicit recipients.
    #[must_use]
    pub fn staff_message(&self) -> StaffAlertMessage {
        let executor = self.executor_id.as_deref().unwrap_or("unknown");
        let target = self.target_id.as_deref().unwrap_or("unknown");
        let removed = if self.removed_role_ids.is_empty() {
            "No role removal was confirmed.".to_owned()
        } else {
            let listed: Vec<String> = self
                .removed_role_ids
                .iter()
                .take(CONTAINMENT_ALERT_MAX_IDS)
                .map(|id| format!("`{id}`"))
                .collect();
            let extra = self
                .removed_role_ids
                .len()
                .saturating_sub(CONTAINMENT_ALERT_MAX_IDS);
            let suffix = if extra > 0 {
                format!(" …and {extra} more")
            } else {
                String::new()
            };
            format!(
                "Removed dangerous roles ({}): {}{}.",
                self.removed_role_ids.len(),
                listed.join(" "),
                suffix
            )
        };
        let content = [
            format!(
                "**Anti-nuke {}** — destructive heat {}/{}.",
                self.outcome.outcome_label(),
                self.heat,
                self.threshold
            ),
            format!(
                "Executor: `{executor}` · action: `{}` · target: `{target}`.",
                self.action.as_str()
            ),
            format!("Incident/audit entry: `{}`.", self.incident_id),
            removed,
            "Restore check: unavailable.".to_owned(),
            String::new(),
            "No member join was kicked or banned by this feature. Verify the executor and run the guarded staging restore procedure if drift is reported.".to_owned(),
        ]
        .join("\n");
        StaffAlertMessage {
            content,
            mentions: MentionPolicy::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainmentRole {
    pub id: String,
    pub position: i64,
    pub permissions: u64,
    pub managed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuarantineRefusal {
    InvalidEvidence,
    ManagedRole,
    Hierarchy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuarantinePlan {
    DryRun,
    Refused {
        reason: QuarantineRefusal,
        blocked_role_ids: Vec<String>,
    },
    /// Preserve guild-role snapshot order; remove sequentially, stopping on
    /// the first failure. Safe roles and @everyone are never included.
    RemoveRoles {
        role_ids: Vec<String>,
    },
}

/// Validate the whole observation before classifying any held role. Identity
/// strings must be canonical nonzero u64s so aliases cannot evade uniqueness.
fn quarantine_evidence_valid(
    guild_id: &str,
    executor_role_ids: &[String],
    bot_role_ids: &[String],
    roles: &[ContainmentRole],
) -> bool {
    let mut observed = HashSet::new();
    for role in roles {
        if !role
            .id
            .parse::<u64>()
            .is_ok_and(|id| id != 0 && id.to_string() == role.id)
            || role.position < 0
            || !observed.insert(role.id.as_str())
        {
            return false;
        }
    }
    let baseline_valid = roles
        .iter()
        .any(|role| role.id == guild_id && role.position == 0 && !role.managed);
    let held_valid = |held: &[String]| {
        let mut unique = HashSet::new();
        held.iter()
            .all(|id| observed.contains(id.as_str()) && unique.insert(id.as_str()))
    };
    baseline_valid && held_valid(executor_role_ids) && held_valid(bot_role_ids)
}

/// A plan is not authorization to execute it. Staging, identity, session-mode
/// and successful durable incident claims remain the runtime adapter's fences.
/// Incomplete or contradictory role evidence refuses before planning, including
/// an otherwise empty removal list; complete safe-only evidence still succeeds.
#[must_use]
pub fn plan_quarantine(
    guild_id: &str,
    executor_role_ids: &[String],
    bot_role_ids: &[String],
    roles: &[ContainmentRole],
    dry_run: bool,
) -> QuarantinePlan {
    if !quarantine_evidence_valid(guild_id, executor_role_ids, bot_role_ids, roles) {
        return QuarantinePlan::Refused {
            reason: QuarantineRefusal::InvalidEvidence,
            blocked_role_ids: Vec::new(),
        };
    }
    if dry_run {
        return QuarantinePlan::DryRun;
    }
    let bot_position = roles
        .iter()
        .filter(|role| bot_role_ids.contains(&role.id))
        .map(|role| role.position)
        .fold(0, i64::max);
    let dangerous: Vec<_> = roles
        .iter()
        .filter(|role| {
            executor_role_ids.contains(&role.id)
                && role.id != guild_id
                && role.permissions & DANGEROUS_PERMISSIONS != 0
        })
        .collect();
    let blocked: Vec<_> = dangerous
        .iter()
        .filter(|role| role.managed || role.position >= bot_position)
        .collect();
    if !blocked.is_empty() {
        return QuarantinePlan::Refused {
            reason: if blocked.iter().any(|role| role.managed) {
                QuarantineRefusal::ManagedRole
            } else {
                QuarantineRefusal::Hierarchy
            },
            blocked_role_ids: blocked.iter().map(|role| role.id.clone()).collect(),
        };
    }
    QuarantinePlan::RemoveRoles {
        role_ids: dangerous.iter().map(|role| role.id.clone()).collect(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuarantineFailure {
    Rejected,
    RateLimited,
    Unavailable,
    Timeout,
    Other,
    /// The service shutdown latch interrupted planning before the outcome was
    /// decided. Like a timeout, this is never a definitive rejection: the end
    /// state is unknown, so the incident stays uncertain (held, not released).
    Shutdown,
}

/// Interpret one role-removal response, without transport or retry machinery.
pub fn role_removal_status(status: u16) -> Result<(), QuarantineFailure> {
    match status {
        200 | 204 | 404 => Ok(()),
        429 => Err(QuarantineFailure::RateLimited),
        500.. => Err(QuarantineFailure::Unavailable),
        _ => Err(QuarantineFailure::Rejected),
    }
}

/// Confirmed removals survive a later failure; uncertainty never implies retry.
#[must_use]
pub fn quarantine_outcome(
    removed_role_ids: &[String],
    failure: Option<QuarantineFailure>,
) -> ContainmentIncidentState {
    match failure {
        None => ContainmentIncidentState::Contained,
        Some(
            QuarantineFailure::RateLimited
            | QuarantineFailure::Unavailable
            | QuarantineFailure::Timeout
            | QuarantineFailure::Shutdown,
        ) => ContainmentIncidentState::Uncertain,
        Some(_) if !removed_role_ids.is_empty() => ContainmentIncidentState::Uncertain,
        Some(_) => ContainmentIncidentState::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn event(id: &str, action: DestructiveAction, at: i64) -> DestructiveAuditEvent {
        DestructiveAuditEvent {
            audit_entry_id: id.into(),
            guild_id: "guild".into(),
            executor_id: Some("executor".into()),
            action,
            target_id: Some("target".into()),
            occurred_at_ms: Some(at),
        }
    }

    fn claimed(id: &str, action: DestructiveAction, at: i64) -> ClaimedContainmentEvent {
        ClaimedContainmentEvent {
            event: event(id, action, at),
            state: ContainmentEventState::Observe,
        }
    }

    fn role(id: &str, position: i64, permissions: u64, managed: bool) -> ContainmentRole {
        ContainmentRole {
            id: id.into(),
            position,
            permissions,
            managed,
        }
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    #[test]
    fn timestamp_extremes_do_not_overflow() {
        let policy = ContainmentPolicy::default();
        assert_eq!(
            policy
                .disposition(
                    &event("past", DestructiveAction::MemberKick, i64::MIN),
                    i64::MAX
                )
                .reason,
            ContainmentReason::Stale
        );
        assert_eq!(
            policy
                .disposition(
                    &event("future", DestructiveAction::MemberKick, i64::MAX),
                    i64::MIN
                )
                .reason,
            ContainmentReason::Future
        );
        let row = claimed("current", DestructiveAction::MemberKick, i64::MAX);
        assert_eq!(
            policy.occurrence_heat(&row, std::slice::from_ref(&row), i64::MAX),
            1
        );
    }

    #[test]
    fn unknown_trusted_protected_and_bot_executors_are_ignored() {
        let mut policy = ContainmentPolicy::default();
        policy.trusted_user_ids.insert("trusted".into());
        policy.protected_user_ids.insert("protected".into());
        policy.bot_user_id = Some("bot".into());
        for (executor, reason) in [
            (None, ContainmentReason::MissingExecutor),
            (Some("trusted"), ContainmentReason::TrustedExecutor),
            (Some("protected"), ContainmentReason::ProtectedExecutor),
            (Some("bot"), ContainmentReason::ProtectedExecutor),
        ] {
            let mut row = claimed("a", DestructiveAction::ChannelDelete, NOW);
            row.event.executor_id = executor.map(String::from);
            let disposition = policy.disposition(&row.event, NOW);
            assert_eq!(
                disposition,
                ContainmentDisposition {
                    state: ContainmentEventState::Ignored,
                    reason
                }
            );
            row.state = disposition.state;
            assert_eq!(
                policy.incident_candidate(&row, std::slice::from_ref(&row), &[], NOW),
                None
            );
        }
    }

    #[test]
    fn heat_four_observes_and_five_proposes_one_trigger_id() {
        let policy = ContainmentPolicy::default();
        let mut rows = vec![
            claimed("a", DestructiveAction::ChannelDelete, NOW - 1_000),
            claimed("b", DestructiveAction::MemberKick, NOW - 500),
        ];
        assert_eq!(policy.occurrence_heat(&rows[1], &rows, NOW), 4);
        assert_eq!(policy.incident_candidate(&rows[1], &rows, &[], NOW), None);
        rows.push(claimed("c", DestructiveAction::MemberKick, NOW));
        let incident = policy
            .incident_candidate(&rows[2], &rows, &[], NOW)
            .unwrap();
        assert_eq!(incident.id, "c");
        assert_eq!(incident.heat, 5);
        assert_eq!(incident.state, ContainmentIncidentState::Containing);
        assert_eq!(incident.cooldown_until_ms, NOW + 60_000);
        assert_eq!(
            policy.incident_candidate(&rows[2], &rows, &[incident], NOW),
            None
        );
    }

    #[test]
    fn heat_isolated_by_guild_executor_and_claimed_id() {
        let policy = ContainmentPolicy::default();
        let a = claimed("a", DestructiveAction::ChannelDelete, NOW);
        let mut other_executor = a.clone();
        other_executor.event.audit_entry_id = "b".into();
        other_executor.event.executor_id = Some("other".into());
        let mut other_guild = a.clone();
        other_guild.event.audit_entry_id = "c".into();
        other_guild.event.guild_id = "other".into();
        assert_eq!(
            policy.occurrence_heat(
                &a,
                &[a.clone(), a.clone(), other_executor, other_guild],
                NOW
            ),
            3
        );
    }

    #[test]
    fn cooldown_releases_at_expiry_except_uncertain() {
        let states = [
            ContainmentIncidentState::Containing,
            ContainmentIncidentState::Contained,
            ContainmentIncidentState::DryRun,
            ContainmentIncidentState::Refused,
            ContainmentIncidentState::Failed,
            ContainmentIncidentState::Uncertain,
        ];
        for state in states {
            let incident = ContainmentIncident {
                id: "a".into(),
                guild_id: "guild".into(),
                executor_id: "executor".into(),
                heat: 5,
                state,
                cooldown_until_ms: NOW + 60_000,
            };
            assert!(incident.blocks("guild", "executor", NOW + 59_999));
            assert_eq!(
                incident.blocks("guild", "executor", NOW + 60_000),
                state == ContainmentIncidentState::Uncertain
            );
            assert_eq!(
                incident.blocks("guild", "executor", NOW + 120_000),
                state == ContainmentIncidentState::Uncertain
            );
            assert!(!incident.blocks("other", "executor", NOW));
            assert!(!incident.blocks("guild", "other", NOW));
        }
    }

    #[test]
    fn one_blocked_role_refuses_the_entire_plan() {
        for (position, managed, reason) in [
            (2, true, QuarantineRefusal::ManagedRole),
            (10, false, QuarantineRefusal::Hierarchy),
            (11, false, QuarantineRefusal::Hierarchy),
        ] {
            let roles = [
                role("22", 0, 0, false),
                role("77", 1, 1 << 2, false),
                role("78", position, 1 << 3, managed),
                role("88", 10, 0, false),
            ];
            assert_eq!(
                plan_quarantine("22", &ids(&["77", "78"]), &ids(&["88"]), &roles, false),
                QuarantinePlan::Refused {
                    reason,
                    blocked_role_ids: ids(&["78"])
                }
            );
        }
    }

    #[test]
    fn absent_bot_hierarchy_does_not_permit_role_removal() {
        let roles = [role("22", 0, 0, false), role("77", 1, 1 << 28, false)];
        assert!(matches!(
            plan_quarantine("22", &ids(&["77"]), &[], &roles, false),
            QuarantinePlan::Refused {
                reason: QuarantineRefusal::Hierarchy,
                ..
            }
        ));
        assert!(matches!(
            plan_quarantine("22", &ids(&["77"]), &ids(&["99"]), &roles, false),
            QuarantinePlan::Refused {
                reason: QuarantineRefusal::InvalidEvidence,
                ..
            }
        ));
    }

    #[test]
    fn dry_run_has_no_role_removals_even_for_blocked_snapshots() {
        let roles = [role("22", 0, 0, false), role("77", 100, 1 << 3, true)];
        assert_eq!(
            plan_quarantine("22", &ids(&["77"]), &[], &roles, true),
            QuarantinePlan::DryRun
        );
    }

    #[test]
    fn evidence_refusal_has_a_fixed_reason_and_no_untrusted_role_ids() {
        let complete = [role("22", 0, 0, false), role("77", 1, 1 << 3, false)];
        let refused = QuarantinePlan::Refused {
            reason: QuarantineRefusal::InvalidEvidence,
            blocked_role_ids: vec![],
        };
        for malformed in [
            "",
            "0",
            "00",
            "077",
            "+77",
            "-77",
            "role",
            "18446744073709551616",
        ] {
            let roles = [complete[0].clone(), role(malformed, 1, 1 << 3, false)];
            for dry_run in [false, true] {
                assert_eq!(
                    plan_quarantine("22", &ids(&[malformed]), &[], &roles, dry_run),
                    refused,
                    "{malformed:?}, dry_run={dry_run}"
                );
            }
        }
        for baseline in [role("22", 1, 0, false), role("22", 0, 0, true)] {
            let roles = [baseline, complete[1].clone()];
            assert_eq!(
                plan_quarantine("22", &ids(&["77"]), &[], &roles, false),
                refused
            );
        }
        for (held, bot) in [
            (ids(&["77", "77"]), vec![]),
            (ids(&["77"]), ids(&["77", "77"])),
            (ids(&["0"]), vec![]),
            (vec![], ids(&["0"])),
        ] {
            assert_eq!(
                plan_quarantine("22", &held, &bot, &complete, false),
                refused
            );
        }
        for guild in ["", "0", "022", "+22", "guild"] {
            assert_eq!(plan_quarantine(guild, &[], &[], &complete, false), refused);
        }
        assert_eq!(
            plan_quarantine("22", &[], &[], &[complete[0].clone()], false),
            QuarantinePlan::RemoveRoles { role_ids: vec![] }
        );
        assert_eq!(
            plan_quarantine("22", &ids(&["22"]), &ids(&["22"]), &complete, false),
            QuarantinePlan::RemoveRoles { role_ids: vec![] }
        );
    }

    #[test]
    fn role_removal_statuses_preserve_404_success_and_transient_uncertainty() {
        for status in [200, 204, 404] {
            assert_eq!(role_removal_status(status), Ok(()));
        }
        for status in [400, 401, 403, 409] {
            assert_eq!(
                role_removal_status(status),
                Err(QuarantineFailure::Rejected)
            );
        }
        assert_eq!(
            role_removal_status(429),
            Err(QuarantineFailure::RateLimited)
        );
        for status in [500, 502, 503, 504] {
            assert_eq!(
                role_removal_status(status),
                Err(QuarantineFailure::Unavailable)
            );
        }
    }

    #[test]
    fn completion_retains_partial_removals_and_uncertain_failures() {
        for removed in [vec![], ids(&["confirmed"])] {
            assert_eq!(
                quarantine_outcome(&removed, None),
                ContainmentIncidentState::Contained
            );
            for error in [
                QuarantineFailure::RateLimited,
                QuarantineFailure::Unavailable,
                QuarantineFailure::Timeout,
                QuarantineFailure::Shutdown,
            ] {
                assert_eq!(
                    quarantine_outcome(&removed, Some(error)),
                    ContainmentIncidentState::Uncertain
                );
            }
        }
        for error in [QuarantineFailure::Rejected, QuarantineFailure::Other] {
            assert_eq!(
                quarantine_outcome(&[], Some(error)),
                ContainmentIncidentState::Refused
            );
            assert_eq!(
                quarantine_outcome(&ids(&["confirmed"]), Some(error)),
                ContainmentIncidentState::Uncertain
            );
        }
    }

    #[test]
    fn unrecorded_retention_derives_from_policy_and_bounds_memory() {
        let policy = ContainmentPolicy::default();
        assert_eq!(
            policy.evidence_retention_ms(),
            i128::from(policy.max_age_ms()) + i128::from(policy.window_ms())
        );
        let extreme = ContainmentPolicy::new(i64::MAX, i64::MAX, 1).unwrap();
        assert_eq!(
            extreme.evidence_retention_ms(),
            i128::from(i64::MAX) + i128::from(i64::MAX)
        );
        assert!(!extreme.retains_evidence(i64::MIN, i64::MAX));
        assert!(!extreme.retains_evidence(i64::MIN + 1, i64::MAX));
        assert!(extreme.retains_evidence(i64::MIN + 2, i64::MAX));
        let extreme_trigger = claimed("extreme-trigger", DestructiveAction::MemberBan, 0);
        assert_eq!(
            extreme.occurrence_heat(
                &extreme_trigger,
                &[
                    claimed("extreme-cutoff", DestructiveAction::MemberBan, i64::MIN + 1),
                    extreme_trigger.clone(),
                ],
                i64::MAX,
            ),
            1
        );
        assert_eq!(
            extreme.occurrence_heat(
                &extreme_trigger,
                &[
                    claimed("extreme-kept", DestructiveAction::MemberBan, i64::MIN + 2),
                    extreme_trigger.clone(),
                ],
                i64::MAX,
            ),
            2
        );

        let mut memory = UnrecordedContainment::default();
        let early = event("e1", DestructiveAction::MemberBan, 850_000);
        assert!(matches!(
            memory.observe(&policy, early.clone(), 950_000),
            UnrecordedObservation::Observed(_)
        ));
        assert_eq!(
            memory.observe(&policy, early, 950_000),
            UnrecordedObservation::Duplicate
        );
        assert_eq!(memory.event_count(), 1);

        let mut ignored = event("future", DestructiveAction::MemberBan, 10_000_000);
        assert!(matches!(
            memory.observe(&policy, ignored.clone(), 1_029_999),
            UnrecordedObservation::Rejected(ContainmentDisposition {
                state: ContainmentEventState::Ignored,
                reason: ContainmentReason::Future,
            })
        ));
        ignored.audit_entry_id = "stale".into();
        ignored.occurred_at_ms = Some(1_029_999 - policy.max_age_ms() - 1);
        assert!(matches!(
            memory.observe(&policy, ignored, 1_029_999),
            UnrecordedObservation::Rejected(ContainmentDisposition {
                state: ContainmentEventState::Stale,
                reason: ContainmentReason::Stale,
            })
        ));
        assert_eq!(memory.event_count(), 1);

        let mut other = event("other", DestructiveAction::MemberBan, 1_029_999);
        other.executor_id = Some("other-mod".into());
        assert!(matches!(
            memory.observe(&policy, other, 1_029_999),
            UnrecordedObservation::Observed(_)
        ));
        let late_at_edge = event("late-edge", DestructiveAction::MemberBan, 909_999);
        let UnrecordedObservation::Observed(claimed_edge) =
            memory.observe(&policy, late_at_edge, 1_029_999)
        else {
            panic!("late entry at exact max_age boundary must be observed");
        };
        assert_eq!(
            memory.occurrence_heat(&policy, &claimed_edge, &[], 1_029_999),
            2
        );

        let outside_window = event("outside", DestructiveAction::MemberBan, 909_999 + 60_000);
        let UnrecordedObservation::Observed(claimed_outside) =
            memory.observe(&policy, outside_window, 1_029_999)
        else {
            panic!("entry within max_age must be observed");
        };
        assert_eq!(
            memory.occurrence_heat(&policy, &claimed_outside, &[], 1_029_999),
            1
        );

        assert!(policy.retains_evidence(850_000, 1_029_999));
        assert!(!policy.retains_evidence(850_000, 1_030_000));
        memory.prune(&policy, 1_030_000);
        assert_eq!(memory.event_count(), 3);
        let past_edge = event("past-edge", DestructiveAction::MemberBan, 910_000);
        let UnrecordedObservation::Observed(claimed_past) =
            memory.observe(&policy, past_edge, 1_030_000)
        else {
            panic!("late entry at exact max_age boundary must be observed");
        };
        assert_eq!(
            memory.occurrence_heat(&policy, &claimed_past, &[], 1_030_000),
            2
        );

        memory.prune(
            &policy,
            1_030_000 + policy.max_age_ms() + policy.window_ms(),
        );
        assert_eq!(memory.event_count(), 0);

        memory.record_incident(
            ContainmentIncident {
                id: "contained".into(),
                guild_id: "guild".into(),
                executor_id: "exec-a".into(),
                heat: 5,
                state: ContainmentIncidentState::Contained,
                cooldown_until_ms: NOW + 60_000,
            },
            NOW,
        );
        memory.record_incident(
            ContainmentIncident {
                id: "uncertain".into(),
                guild_id: "guild".into(),
                executor_id: "exec-b".into(),
                heat: 5,
                state: ContainmentIncidentState::Uncertain,
                cooldown_until_ms: NOW + 60_000,
            },
            NOW,
        );
        assert_eq!(memory.incident_count(), 2);
        memory.prune(&policy, NOW + 60_000);
        assert_eq!(memory.incident_count(), 1);
        assert!(!memory.blocks("guild", "exec-a", NOW + 60_000));
        assert!(memory.blocks("guild", "exec-b", NOW + 60_000));
    }

    #[test]
    fn handled_burst_consumes_only_the_qualifying_window() {
        let policy = ContainmentPolicy::default();
        for order in [[1, 2, 3, 4, 5], [2, 3, 4, 5, 1], [5, 4, 3, 2, 1]] {
            let mut memory = UnrecordedContainment::default();
            let ban = |at: i64| claimed(&at.to_string(), DestructiveAction::MemberBan, NOW + at);
            let mut rows: Vec<_> = (0..5).map(|i| ban(i * 100)).collect();
            let first = memory.burst(&policy, &rows[4], &rows, NOW + 1_000);
            assert_eq!(first.heat, 5);
            memory.mark_handled(first);
            memory.prune(&policy, NOW + 63_000);
            for (index, offset) in order.into_iter().enumerate() {
                let trigger = ban(60_000 + offset * 100);
                rows.push(trigger.clone());
                let burst = memory.burst(&policy, &trigger, &rows, NOW + 63_000);
                assert_eq!(burst.heat, index as u64 + 1);
            }
            memory.prune(&policy, NOW + 180_400);
            assert!(memory.handled.is_empty());
        }
    }

    #[test]
    fn swapping_deliveries_preserves_two_bursts_across_storage_splits() {
        for pair in [[0, 60_100], [60_100, 0]] {
            check_two_bursts(
                [
                    200, 300, 400, 500, pair[0], pair[1], 60_200, 60_300, 60_400, 60_500,
                ],
                123_000,
            );
        }
    }

    #[test]
    fn late_reassignment_survives_first_entry_expiry() {
        for pair in [[4_000, 59_000], [59_000, 4_000]] {
            for now in [179_999, 180_000] {
                check_two_bursts(
                    [
                        0, 1_000, 2_000, 3_000, pair[0], pair[1], 61_000, 62_000, 63_000, 64_000,
                    ],
                    now,
                );
            }
        }
    }

    fn check_two_bursts(times: [i64; 10], final_delivery: i64) {
        let policy = ContainmentPolicy::default();
        for split in 0..1024 {
            let mut memory = UnrecordedContainment::default();
            let mut stored = Vec::new();
            let mut starts = Vec::new();
            for (i, at) in times.into_iter().enumerate() {
                let now = match i {
                    0..=4 => 61_000,
                    5 => 62_000,
                    _ => final_delivery,
                };
                let row = claimed(&at.to_string(), DestructiveAction::MemberBan, at);
                memory.prune(&policy, now);
                if split & (1 << i) == 0 {
                    memory.observe(&policy, row.event.clone(), now);
                } else {
                    memory.remember_recorded(&row);
                    stored.push(row.clone());
                }
                let nearby: Vec<_> = stored
                    .iter()
                    .filter(|entry| {
                        entry
                            .event
                            .occurred_at_ms
                            .is_some_and(|time| time > at - 60_000 && time <= at + 60_000)
                    })
                    .cloned()
                    .collect();
                let burst = memory.burst(&policy, &row, &nearby, now);
                if burst.heat >= policy.heat_threshold() {
                    starts.push(i);
                    memory.mark_handled(burst);
                }
            }
            assert_eq!(
                starts,
                [4, 9],
                "split {split}, times {times:?}, final {final_delivery}"
            );
        }
    }

    #[test]
    fn partial_expiry_does_not_block_two_later_bursts() {
        let policy = ContainmentPolicy::default();
        for last in [3_000, 3_001] {
            for pair in [[60_000, 120_100], [120_100, 60_000]] {
                let mut memory = UnrecordedContainment::default();
                let mut starts = Vec::new();
                for (now, times) in [
                    (5_000, &[2_996, 2_997, 2_998, 2_999, last][..]),
                    (121_000, &[60_200, 60_300, 60_400, 60_500, pair[0]]),
                    (122_000, &[pair[1]]),
                    (183_000, &[120_200, 120_300, 120_400, 120_500]),
                ] {
                    if now == 121_000 {
                        let mut other = event("other", DestructiveAction::MemberBan, now);
                        other.executor_id = Some("other".into());
                        memory.observe(&policy, other, now);
                    }
                    for &at in times {
                        let ban = event(&at.to_string(), DestructiveAction::MemberBan, at);
                        let UnrecordedObservation::Observed(trigger) =
                            memory.observe(&policy, ban, now)
                        else {
                            panic!("expected fresh ban at {at}");
                        };
                        let burst = memory.burst(&policy, &trigger, &[], now);
                        if burst.heat >= policy.heat_threshold() {
                            starts.push(at);
                            memory.mark_handled(burst);
                        }
                    }
                }
                assert_eq!(
                    starts,
                    [last, pair[0], 120_500],
                    "last={last}, pair={pair:?}"
                );
            }
        }
    }

    #[test]
    fn surviving_entry_cannot_count_toward_a_new_incident() {
        let policy = ContainmentPolicy::default();
        let mut memory = UnrecordedContainment::default();
        for at in [
            2_996_i64, 2_997, 2_998, 2_999, 3_001, 62_997, 62_998, 62_999, 63_000,
        ] {
            let now = if at < 5_000 { 5_000 } else { at + 120_000 };
            let ban = event(&at.to_string(), DestructiveAction::MemberBan, at);
            let UnrecordedObservation::Observed(trigger) = memory.observe(&policy, ban, now) else {
                panic!("expected fresh ban at {at}");
            };
            let burst = memory.burst(&policy, &trigger, &[], now);
            if at == 3_001 {
                assert_eq!(burst.heat, 5);
                memory.mark_handled(burst);
            } else if at == 63_000 {
                assert_eq!(burst.heat, 4);
            }
        }
    }

    #[test]
    fn tenth_ban_does_not_reopen_one_pre_intervention_burst() {
        let policy = ContainmentPolicy::default();
        for delayed in [false, true] {
            let mut memory = UnrecordedContainment::default();
            let mut starts = Vec::new();
            for index in 0..=10 {
                let now = if index == 10 { 121_700 } else { 61_600 };
                let other = index == if delayed { 9 } else { 10 };
                let at = if other { 61_600 } else { index.min(9) * 200 };
                let mut ban = event(&at.to_string(), DestructiveAction::MemberBan, at);
                if other {
                    ban.executor_id = Some("other".into());
                }
                let UnrecordedObservation::Observed(trigger) = memory.observe(&policy, ban, now)
                else {
                    panic!("expected fresh ban at {at}");
                };
                let burst = memory.burst(&policy, &trigger, &[], now);
                if burst.heat >= policy.heat_threshold()
                    && starts
                        .last()
                        .is_none_or(|last| now - last >= policy.window_ms())
                {
                    starts.push(now);
                    memory.mark_handled(burst);
                }
            }
            assert_eq!(starts, [61_600], "delayed={delayed}");
        }
    }

    #[test]
    fn disjoint_ids_still_need_separate_occurrence_windows() {
        let policy = ContainmentPolicy::default();
        for (last, expected) in [(59_999, 1), (60_000, 2)] {
            for reversed in [false, true] {
                let mut memory = UnrecordedContainment::default();
                let mut starts = 0;
                let mut times: [i64; 10] = [0, 100, 200, 300, 400, 500, 600, 700, 800, last];
                if reversed {
                    times.reverse();
                }
                for (i, at) in times.into_iter().enumerate() {
                    let now = if i < 5 { 60_000 } else { 120_000 };
                    let row = claimed(&at.to_string(), DestructiveAction::MemberBan, at);
                    memory.remember_recorded(&row);
                    let burst = memory.burst(&policy, &row, &[], now);
                    if burst.heat >= policy.heat_threshold() {
                        starts += 1;
                        memory.mark_handled(burst);
                    }
                }
                assert_eq!(starts, expected, "last={last}, reversed={reversed}");
            }
        }
    }

    #[test]
    fn pre_intervention_ban_cannot_hide_a_later_qualifying_subset() {
        let policy = ContainmentPolicy::default();
        for slot in 0..=5 {
            let mut times = vec![
                0_i64, 1_000, 2_000, 3_000, 4_000, 20_000, 21_000, 22_000, 23_000, 24_000,
            ];
            times.insert(5 + slot, 4_500);
            for split in 0..2048 {
                let mut memory = UnrecordedContainment::default();
                let mut starts = Vec::new();
                for (i, &at) in times.iter().enumerate() {
                    let now = if i < 5 { 5_000 } else { 70_000 };
                    let row = claimed(&at.to_string(), DestructiveAction::MemberBan, at);
                    memory.prune(&policy, now);
                    if split & (1 << i) == 0 {
                        memory.observe(&policy, row.event.clone(), now);
                    } else {
                        memory.remember_recorded(&row);
                    }
                    let burst = memory.burst(&policy, &row, &[], now);
                    if burst.heat >= policy.heat_threshold() {
                        starts.push((at, burst.heat));
                        memory.mark_handled(burst);
                    }
                }
                assert_eq!(
                    starts,
                    [(4_000, 5), (24_000, 5)],
                    "slot {slot}, split {split}"
                );
            }
        }
    }

    #[test]
    fn spare_ban_does_not_hide_the_later_qualifying_end() {
        let policy = ContainmentPolicy::new(30_000, 120_000, 5).unwrap();
        for end in [30_500, 30_001, 30_000, 29_999] {
            for initial in 0..=1 {
                for slot in 0..=5 {
                    let mut times: Vec<i64> = (initial..initial + 5).map(|i| i * 1_000).collect();
                    times.extend([26_500, 27_500, 28_500, 29_500, end]);
                    times.insert(5 + slot, if initial == 0 { 5_000 } else { 0 });
                    let mut memory = UnrecordedContainment::default();
                    let mut starts = Vec::new();
                    for (i, &at) in times.iter().enumerate() {
                        let now = if i < 5 { 40_000 } else { 71_000 };
                        let ban = event(&at.to_string(), DestructiveAction::MemberBan, at);
                        let UnrecordedObservation::Observed(trigger) =
                            memory.observe(&policy, ban, now)
                        else {
                            panic!("fresh ban")
                        };
                        let burst = memory.burst(&policy, &trigger, &[], now);
                        if burst.heat >= policy.heat_threshold() {
                            starts.push(now);
                            memory.mark_handled(burst);
                        }
                    }
                    let expected = if end < 30_000 {
                        vec![40_000]
                    } else {
                        vec![40_000, 71_000]
                    };
                    assert_eq!(starts, expected, "times={times:?}");
                }
            }
        }
    }

    #[test]
    fn spare_bans_cannot_hide_a_late_fifth_ban_in_a_distinct_window() {
        let policy = ContainmentPolicy::default();
        // The window ending at 59 ties or outweighs the one ending at 66.
        // Only the latter extends beyond the first burst's 60 seconds.
        for spares in [1, 2] {
            let mut memory = UnrecordedContainment::default();
            let mut starts = Vec::new();
            for second in (0..5 + spares).chain([56, 57, 58, 66, 59]) {
                let now = if second == 59 { 128_000 } else { 67_000 };
                let ban = event(
                    &second.to_string(),
                    DestructiveAction::MemberBan,
                    second * 1_000,
                );
                let UnrecordedObservation::Observed(trigger) = memory.observe(&policy, ban, now)
                else {
                    panic!("expected fresh ban at {second}");
                };
                let burst = memory.burst(&policy, &trigger, &[], now);
                if burst.heat >= policy.heat_threshold() {
                    starts.push((second, burst.heat));
                    memory.mark_handled(burst);
                }
            }
            assert_eq!(starts, [(4, 5), (59, 5)], "spares={spares}");
        }
    }

    #[test]
    fn intermediate_group_keeps_its_qualifying_end() {
        let policy = ContainmentPolicy::new(20_000, 120_000, 5).unwrap();
        for latest in [41_000, 40_500, 40_499, 40_200, 40_199, 40_001, 40_000] {
            for end in [20_500, 20_001, 20_000, 19_999] {
                for initial in 0..=1 {
                    for slot in 0..=5 {
                        let mut later = vec![16_500, 17_500, 18_500, 19_500, end];
                        later.insert(slot, if initial == 0 { 5_000 } else { 0 });
                        let deliveries = (0..5)
                            .map(|i| (latest + i * 100, 42_000))
                            .chain((initial..initial + 5).map(|i| (i * 1_000, 63_000)))
                            .chain(later.iter().map(|&at| (at, 84_000)));
                        let mut memory = UnrecordedContainment::default();
                        let mut starts = Vec::new();
                        for (at, now) in deliveries {
                            let ban = event(&at.to_string(), DestructiveAction::MemberBan, at);
                            let UnrecordedObservation::Observed(trigger) =
                                memory.observe(&policy, ban, now)
                            else {
                                panic!("fresh ban")
                            };
                            let burst = memory.burst(&policy, &trigger, &[], now);
                            if burst.heat >= policy.heat_threshold() {
                                starts.push(now);
                                memory.mark_handled(burst);
                            }
                        }
                        let mut expected = vec![42_000, 63_000];
                        if end >= 20_000 {
                            expected.push(84_000);
                        }
                        assert_eq!(
                            starts, expected,
                            "latest={latest}, initial={initial}, later={later:?}"
                        );
                    }
                }
            }
        }
    }

    mod proptest_unrecorded {
        use std::cmp::Reverse;
        use std::collections::HashMap;

        use proptest::prelude::*;

        use super::*;

        fn action_from(kind: u8) -> DestructiveAction {
            match kind % 3 {
                0 => DestructiveAction::MemberBan,
                1 => DestructiveAction::MemberKick,
                _ => DestructiveAction::ChannelDelete,
            }
        }

        fn executor_from(kind: u8) -> Option<String> {
            match kind % 4 {
                0 => Some("exec-a".into()),
                1 => Some("exec-b".into()),
                2 => Some("exec-c".into()),
                _ => None,
            }
        }

        fn replay_peak_heat(
            policy: &ContainmentPolicy,
            ordered: &[DestructiveAuditEvent],
            now_ms: i64,
        ) -> (HashMap<String, u64>, UnrecordedContainment) {
            let mut memory = UnrecordedContainment::default();
            let mut peaks: HashMap<String, u64> = HashMap::new();
            for item in ordered {
                if let UnrecordedObservation::Observed(claimed) =
                    memory.observe(policy, item.clone(), now_ms)
                {
                    let heat = memory.occurrence_heat(policy, &claimed, &[], now_ms);
                    if let Some(executor) = claimed.event.executor_id.as_deref() {
                        peaks
                            .entry(executor.to_owned())
                            .and_modify(|peak| *peak = (*peak).max(heat))
                            .or_insert(heat);
                    }
                }
            }
            (peaks, memory)
        }

        fn reference_peak_heat(
            policy: &ContainmentPolicy,
            items: &[DestructiveAuditEvent],
            now_ms: i64,
        ) -> (HashMap<String, u64>, usize) {
            let mut per_executor: HashMap<String, Vec<(i64, u64)>> = HashMap::new();
            let mut observed_count = 0usize;
            for item in items {
                if policy.disposition(item, now_ms).state != ContainmentEventState::Observe {
                    continue;
                }
                let (Some(at), Some(executor)) = (item.occurred_at_ms, item.executor_id.as_deref())
                else {
                    continue;
                };
                observed_count += 1;
                per_executor
                    .entry(executor.to_owned())
                    .or_default()
                    .push((at, item.action.weight()));
            }
            let mut peaks = HashMap::new();
            let window = i128::from(policy.window_ms());
            for (executor, mut rows) in per_executor {
                rows.sort_unstable_by_key(|&(at, _)| at);
                let mut best = 0u64;
                for (left, &(start, _)) in rows.iter().enumerate() {
                    let mut sum = 0u64;
                    for &(at, weight) in &rows[left..] {
                        if i128::from(at) - i128::from(start) < window {
                            sum += weight;
                        } else {
                            break;
                        }
                    }
                    best = best.max(sum);
                }
                peaks.insert(executor, best);
            }
            (peaks, observed_count)
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            #[test]
            fn property_unrecorded_delivery_order_gives_same_peak_heat(
                window_ms in 1_000i64..120_000,
                max_age_ms in 1_000i64..240_000,
                specs in proptest::collection::vec(
                    (-(300_000i64)..20_000i64, 0u8..4, 0u8..3, any::<u64>(), any::<u64>()),
                    1..16
                ),
            ) {
                let policy = ContainmentPolicy::new(window_ms, max_age_ms, 5).unwrap();
                let base: Vec<(DestructiveAuditEvent, u64, u64)> = specs
                    .into_iter()
                    .enumerate()
                    .map(|(index, (offset, exec_kind, act_kind, key_a, key_b))| {
                        let ev = DestructiveAuditEvent {
                            audit_entry_id: format!("e-{index}"),
                            guild_id: "guild".into(),
                            executor_id: executor_from(exec_kind),
                            action: action_from(act_kind),
                            target_id: Some(format!("t-{index}")),
                            occurred_at_ms: Some(NOW + offset),
                        };
                        (ev, key_a, key_b)
                    })
                    .collect();

                let raw_events: Vec<_> = base.iter().map(|(ev, _, _)| ev.clone()).collect();
                let (expected_peaks, expected_observed) =
                    reference_peak_heat(&policy, &raw_events, NOW);

                let mut chronological = raw_events.clone();
                chronological.sort_by_key(|ev| (ev.occurred_at_ms, ev.audit_entry_id.clone()));

                let mut reverse_chronological = raw_events.clone();
                reverse_chronological
                    .sort_by_key(|ev| (Reverse(ev.occurred_at_ms), ev.audit_entry_id.clone()));

                let mut order_a = base.clone();
                order_a.sort_by_key(|(ev, key_a, _)| (*key_a, ev.audit_entry_id.clone()));
                let order_a: Vec<_> = order_a.into_iter().map(|(ev, _, _)| ev).collect();

                let mut order_b = base;
                order_b.sort_by_key(|(ev, _, key_b)| (*key_b, ev.audit_entry_id.clone()));
                let order_b: Vec<_> = order_b.into_iter().map(|(ev, _, _)| ev).collect();

                for ordered in [chronological, reverse_chronological, order_a, order_b] {
                    let (peaks, mut memory) = replay_peak_heat(&policy, &ordered, NOW);
                    prop_assert_eq!(&peaks, &expected_peaks);
                    prop_assert_eq!(memory.event_count(), expected_observed);

                    let expired_now =
                        NOW + max_age_ms + window_ms + CONTAINMENT_FUTURE_SKEW_MS;
                    memory.prune(&policy, expired_now);
                    prop_assert_eq!(memory.event_count(), 0);
                }
            }

            #[test]
            fn property_unrecorded_retention_matches_unpruned_oracle_across_clock_advance(
                window_ms in 1_000i64..120_000,
                max_age_ms in 1_000i64..240_000,
                initial_offsets in proptest::collection::vec(-(180_000i64)..10_000i64, 1..10),
                advance_ms in 0i64..400_000,
                interrupter_offset in -(300_000i64)..100_000i64,
                late_offset in -(200_000i64)..10_000i64,
            ) {
                let policy = ContainmentPolicy::new(window_ms, max_age_ms, 5).unwrap();
                let mut memory = UnrecordedContainment::default();
                let mut oracle = Vec::new();

                for (index, offset) in initial_offsets.into_iter().enumerate() {
                    let ev = event(
                        &format!("init-{index}"),
                        DestructiveAction::MemberBan,
                        NOW + offset,
                    );
                    let _ = memory.observe(&policy, ev.clone(), NOW);
                    let state = policy.disposition(&ev, NOW).state;
                    oracle.push(ClaimedContainmentEvent { event: ev, state });
                }

                let t1 = NOW + advance_ms;
                let mut interrupter = event(
                    "interrupter",
                    DestructiveAction::MemberBan,
                    t1 + interrupter_offset,
                );
                interrupter.executor_id = Some("other-mod".into());
                let _ = memory.observe(&policy, interrupter.clone(), t1);
                let interrupter_state = policy.disposition(&interrupter, t1).state;
                oracle.push(ClaimedContainmentEvent {
                    event: interrupter,
                    state: interrupter_state,
                });

                let late = event("late", DestructiveAction::MemberBan, t1 + late_offset);
                let actual_heat = match memory.observe(&policy, late.clone(), t1) {
                    UnrecordedObservation::Observed(claimed) => {
                        memory.occurrence_heat(&policy, &claimed, &[], t1)
                    }
                    UnrecordedObservation::Rejected(_) | UnrecordedObservation::Duplicate => 0,
                };
                let late_claimed = ClaimedContainmentEvent {
                    state: policy.disposition(&late, t1).state,
                    event: late,
                };
                oracle.push(late_claimed.clone());
                let oracle_heat = policy.occurrence_heat(&late_claimed, &oracle, t1);
                prop_assert_eq!(actual_heat, oracle_heat);

                let t2 = t1 + max_age_ms + window_ms + CONTAINMENT_FUTURE_SKEW_MS;
                memory.prune(&policy, t2);
                prop_assert_eq!(memory.event_count(), 0);
            }
        }
    }
}
