//! Shared automod activation: claim → inspect → dry-run/enforce → executor.
//!
//! The shared async gateway calls [`AutomodActivation::process`] once per
//! translated delivery, in gateway order, BEFORE the S3 funnel, then hands the
//! returned [`FunnelDisposition`] to `Pipeline::handle_with_message_disposition`.
//! Every Discord read and mutation goes through the shared [`ActionExecutor`];
//! there is no private client, dispatcher, router or timer here. The
//! synchronous runtime sits behind a mutex that is never held across an await.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;
use twilight_model::channel::Message;
use two_bot_core::automod_runtime::{
    AutomodClaimLedger, AutomodEffect, AutomodMatch, AutomodRuntime, CompletionKind, DeliveryKey,
    FunnelDisposition, Inspection, LedgerClaim, MessageDelivery, MessageDeliveryKind,
    MessageSubject, PlanOutcome, StoredOutcome, TargetFacts, TargetGate, ViolationRecord,
    WaitingMatch,
};
use two_bot_core::containment::DANGEROUS_PERMISSIONS;
use two_bot_core::{AutomodFilter, ModerationPolicy, ModerationTarget};

use crate::automod::{current_delivery, with_fetched_message};
use crate::automod_lane::{
    Lane, LaneUse, Next, Queue, Stored, Trouble, Turn, Unsettled, Waiting, WhenBusy,
    CHECKS_AGAIN_UNTIL, LANE_RETRY, LANE_WAIT, RECOVERY_RETRY, ROOM_WAIT,
};
use crate::executor::{
    timeout_until_iso, ActionExecutor, DiscordError, HELD_LANE_GUARD, MODERATION_TIMEOUT_MS,
    READ_SETTLEMENT_GRACE_MS,
};

const PERM_ADMINISTRATOR: u64 = 1 << 3;
const STUCK_AFTER: Duration = Duration::from_secs(120);
const _: () = {
    let (reads, delete, timeout) = (8, 1, 1);
    let call = LANE_WAIT.as_millis() as u64 + MODERATION_TIMEOUT_MS + READ_SETTLEMENT_GRACE_MS;
    let server_lookups = 4 * MODERATION_TIMEOUT_MS;
    assert!(
        (reads + delete + timeout) * call + server_lookups < STUCK_AFTER.as_millis() as u64,
        "a delivery on a slow Discord would count as stuck"
    );
    let reads_again = 4 * (HELD_LANE_GUARD.as_millis() as u64 + call);
    assert!(
        CHECKS_AGAIN_UNTIL.as_millis() as u64 + reads_again + (delete + timeout) * call
            < STUCK_AFTER.as_millis() as u64,
        "a late check on a slow Discord would count as stuck"
    );
};
const LAST_CALL_MAX: Duration = Duration::from_millis(2 * MODERATION_TIMEOUT_MS);
const WAITING_LIST_MAX: Duration = Duration::from_secs(30);
/// How long the background task uses the bot's own roles again while it works through a
/// backlog. They decide about a warning and a timeout, never about a delete.
const OWN_ROLES_FOR: Duration = Duration::from_secs(2);
const UNREADABLE_AGAIN_AFTER: Duration = Duration::from_secs(60 * 60);
const UNREADABLE_CHANNELS_MAX: usize = 100;

/// Authoritative REST message plus its author's current guild role IDs.
#[derive(Debug, Clone)]
pub struct FetchedMessage {
    pub message: Message,
    pub author_role_ids: Vec<String>,
}

/// Fresh resolver facts for enrichment and target protection. `None` is a
/// failed or uncertain lookup, never an empty role list or an unprotected
/// target. Discord calls go through `lane`, which decides about a busy lane.
pub trait AutomodFacts: Send + Sync + 'static {
    fn fetch_message(
        &self,
        guild_id: &str,
        channel_id: &str,
        message_id: &str,
        lane: &LaneUse<'_>,
    ) -> impl Future<Output = Option<FetchedMessage>> + Send;

    fn target_facts(
        &self,
        subject: &MessageSubject,
        lane: &LaneUse<'_>,
    ) -> impl Future<Output = Option<TargetFacts>> + Send;

    /// The message as it is now. `Ok(None)`: Discord says that it is gone.
    fn current_message(
        &self,
        subject: &MessageSubject,
        lane: &LaneUse<'_>,
    ) -> impl Future<Output = Result<Option<Message>, DiscordError>> + Send;
}

type LiveConfig = Box<dyn Fn() -> Option<two_bot_core::AutomodConfig> + Send + Sync>;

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
    /// The send lane was busy or a read failed, so the delivery waits behind the
    /// gateway worker. Nothing was counted or sent yet; an unmutated claim was
    /// released.
    Waiting,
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

pub struct AutomodActivation<L, F>(Arc<Shared<L, F>>);

struct Shared<L, F> {
    runtime: Mutex<AutomodRuntime>,
    ledger: L,
    facts: F,
    executor: ActionExecutor,
    live_config: OnceLock<LiveConfig>,
    lane: Lane,
}

impl<L: AutomodClaimLedger, F: AutomodFacts> AutomodActivation<L, F> {
    #[must_use]
    pub fn new(runtime: AutomodRuntime, ledger: L, facts: F, executor: ActionExecutor) -> Self {
        let lane = Lane::new(executor.lookup_turns());
        Self(Arc::new(Shared {
            runtime: Mutex::new(runtime),
            ledger,
            facts,
            executor,
            live_config: OnceLock::new(),
            lane,
        }))
    }

    /// Where the background task reads the settings that apply now. The gateway
    /// worker brings its own through [`Self::apply_live_config`].
    #[must_use]
    pub fn with_live_config(
        self,
        live: impl Fn() -> Option<two_bot_core::AutomodConfig> + Send + Sync + 'static,
    ) -> Self {
        let _ = self.0.live_config.set(Box::new(live));
        self
    }

    /// While `events_wait` says yes, [`Self::process`] makes no further Discord call for a
    /// stored match and does not wait for room in the queue. The background task handles
    /// the match. The first `events_wait` stays.
    pub fn hand_off_while(&self, events_wait: impl Fn() -> bool + Send + Sync + 'static) {
        self.0
            .lane
            .events_wait
            .get_or_init(|| Box::new(events_wait));
    }

    pub fn ledger(&self) -> &L {
        &self.0.ledger
    }

    /// Shared maintenance tick. Expires idle repeat history; no I/O.
    pub fn expire_repeat_history(&self, now_ms: u64) {
        self.0.runtime().expire_repeat_history(now_ms);
    }

    /// Hot-reload the content policy from a live-rebuilt config (TOG-19027).
    /// Only the policy and the enforce flag move; the boot-time enabled gate,
    /// guild scope and repeat history are preserved. Returns true on change.
    pub fn apply_live_config(&self, config: &two_bot_core::AutomodConfig) -> bool {
        self.0.runtime().apply_live_config(config)
    }

    /// Run one synchronous read against the shared runtime (automod preview
    /// spec §5.0): the closure sees the live config and repeat history under
    /// the same lock the gateway worker uses. The closure must be
    /// synchronous — the lock is released when it returns, before any audit
    /// I/O await, never held across one.
    pub fn preview<R>(&self, f: impl FnOnce(&AutomodRuntime) -> R) -> R {
        f(&self.0.runtime())
    }

    /// Process one delivery. Callers serialize deliveries in gateway order so
    /// repeat history observes creates in order. `at_iso` stamps the ledger.
    ///
    /// A busy send lane does not delay the caller while the queue has room: the
    /// result is then [`ActivationOutcome::Waiting`], with the disposition the
    /// delivery would have had without Discord facts, and the background task
    /// handles it later. The same goes for a stored match after a failed read, and while
    /// [other events wait](Self::hand_off_while). When the queue is full, the caller waits
    /// up to [`ROOM_WAIT`] for room, but not on a lane that other calls have kept busy for
    /// so long that the task gives up too, not while reads fail, and not with a stored
    /// match while other events wait. A read still waits for a lookup about the bot's
    /// servers, as every read does. After [`Self::finish`] nothing can wait for the lane
    /// any more: such a call never returns, so that its caller cannot save the event as
    /// handled.
    pub async fn process(&self, delivery: MessageDelivery, at_iso: &str) -> Activation {
        let when_busy = if self.0.lane.queue().active() {
            WhenBusy::WorkerBehindQueue
        } else {
            WhenBusy::WorkerTriesOnce
        };
        let arrived = Instant::now();
        let trouble = Trouble::default();
        let lane = LaneUse::new(&self.0.lane, when_busy, arrived, &trouble);
        let mut stored = None;
        let result = self
            .0
            .run(&self.0.ledger, &delivery, at_iso, &lane, &mut stored)
            .await;
        if !lane.was_refused() && !lane.read_failed() {
            return result;
        }
        let waiting = Waiting {
            delivery,
            at_iso: at_iso.to_owned(),
            arrived,
            stored,
        };
        let waits = if lane.was_refused() {
            self.enqueue(waiting).await
        } else {
            let mut queue = self.0.lane.queue();
            let waits = queue.look_again(waiting);
            if waits {
                queue.rest_after(arrived.elapsed());
                self.wake(&mut queue);
            }
            waits
        };
        let outcome = if waits {
            ActivationOutcome::Waiting
        } else {
            ActivationOutcome::Unavailable
        };
        activation(result.disposition, outcome)
    }

    /// [`Self::process`] with another ledger, for a delivery that must not be stored.
    /// Nothing of it goes to the background task, so the caller waits for a busy lane.
    pub async fn process_with<T: AutomodClaimLedger>(
        &self,
        ledger: &T,
        delivery: MessageDelivery,
        at_iso: &str,
    ) -> Activation {
        let trouble = Trouble::default();
        let lane = LaneUse::new(
            &self.0.lane,
            WhenBusy::WorkerWaits,
            Instant::now(),
            &trouble,
        );
        let result = self
            .0
            .run(ledger, &delivery, at_iso, &lane, &mut None)
            .await;
        if lane.was_refused() {
            tracing::warn!("automod gave up on a delivery that it may not store: send lane busy");
        }
        result
    }

    /// Queue the matches that earlier processes stored and never got to. Discord may
    /// never send their events again, because the gateway has saved them.
    ///
    /// The list is read at once, before this process stores matches of its own. The
    /// task gets it after `settings_known`, because until then nobody can tell
    /// whether automod still enforces. It looks at each message again before it
    /// claims the match, so a process that still works on one keeps it.
    pub async fn recover(&self, settings_known: impl Future<Output = ()>) {
        let guild_id = self.0.runtime().guild_id().to_owned();
        let list = self.0.ledger.ledger_waiting(&guild_id);
        let found = match tokio::time::timeout(WAITING_LIST_MAX, list).await {
            Ok(Ok(found)) => found,
            Ok(Err(error)) => {
                tracing::warn!(%error, "automod stored matches unavailable; left for the next start");
                return;
            }
            Err(_) => {
                tracing::warn!("automod stored matches timed out; left for the next start");
                return;
            }
        };
        if found.is_empty() {
            return;
        }
        self.0.lane.queue().found = found;
        settings_known.await;
        let mut queue = self.0.lane.queue();
        let found = std::mem::take(&mut queue.found);
        tracing::info!(
            matches = found.len(),
            "automod looks at stored matches again"
        );
        let now = Instant::now();
        queue.add_unsettled(found.into_iter().map(|found| Unsettled::new(found, now)));
        self.wake(&mut queue);
    }

    /// Let the background task work through its queue for up to `grace`. After
    /// that, only a delivery past its last look at the message goes on. What is
    /// left stays up, uncounted. One warning says how many deliveries that is, and
    /// how many of them have a stored match, which [`Self::recover`] finds.
    pub async fn finish(&self, grace: Duration) {
        let stop_at = Instant::now() + grace;
        self.0.lane.queue().stop_at = Some(stop_at);
        while self.0.lane.queue().active() && Instant::now() < stop_at + LAST_CALL_MAX {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (waiting, stored) = self.0.lane.queue().leave();
        if waiting > 0 {
            tracing::warn!(waiting, stored, "automod stopped with waiting deliveries");
        }
    }

    async fn enqueue(&self, waiting: Waiting) -> bool {
        let room_by = waiting.arrived + ROOM_WAIT;
        loop {
            {
                let mut queue = self.0.lane.queue();
                if !queue.stopped() {
                    if queue.has_room(waiting.stored.is_some()) {
                        queue.items.push_back(Box::new(waiting));
                        self.wake(&mut queue);
                        return true;
                    }
                    self.wake(&mut queue);
                    let no_room_soon = self.0.lane.is_lost() || queue.reads_fail();
                    let hands_off = waiting.stored.is_some() && self.0.lane.events_wait();
                    if no_room_soon || hands_off || Instant::now() >= room_by {
                        let waits = queue.look_again(waiting);
                        if !waits {
                            tracing::warn!(
                                "automod waiting queue full; delivery left for reconciliation"
                            );
                        }
                        return waits;
                    }
                }
            }
            tokio::time::sleep(LANE_RETRY).await;
        }
    }

    fn wake(&self, queue: &mut Queue) {
        if !queue.active() {
            queue.task = Some(tokio::spawn(Arc::clone(&self.0).drain()));
        }
    }
}

impl<L: AutomodClaimLedger, F: AutomodFacts> Shared<L, F> {
    async fn drain(self: Arc<Self>) {
        loop {
            let next = {
                let mut queue = self.lane.queue();
                let next = queue.next();
                if matches!(next, Next::End) {
                    queue.task = None;
                }
                next
            };
            let mut turn = match next {
                Next::Turn(turn) => turn,
                Next::Rest => {
                    tokio::time::sleep(LANE_RETRY).await;
                    continue;
                }
                Next::End => return,
            };
            self.refresh();
            let started = Instant::now();
            let trouble = Trouble::default();
            let (when_busy, needed) = match &turn {
                Turn::Delivery(waiting) => (WhenBusy::TaskGivesUp, waiting.arrived),
                Turn::Unsettled(_) => (WhenBusy::TaskComesBack, started),
            };
            let lane = LaneUse::new(&self.lane, when_busy, needed, &trouble);
            let run = async {
                match &mut turn {
                    Turn::Delivery(waiting) => {
                        let Waiting {
                            delivery,
                            at_iso,
                            stored,
                            ..
                        } = &mut **waiting;
                        self.run(&self.ledger, delivery, at_iso, &lane, stored)
                            .await;
                    }
                    Turn::Unsettled(unsettled) => {
                        self.run_unsettled(&unsettled.found, &lane).await;
                    }
                }
            };
            if tokio::time::timeout(STUCK_AFTER, run).await.is_err() {
                tracing::warn!("automod waiting delivery stuck; claim left for reconciliation");
                continue;
            }
            let (refused, failed) = (lane.was_refused(), lane.read_failed());
            let stopping = lane.stopping();
            let unread = matches!(&turn, Turn::Delivery(waiting) if waiting.stored.is_none());
            if unread && refused && !stopping {
                // Nothing of it is stored, so only this process can handle it later.
                self.lane.queue().put_back(turn);
                tokio::time::sleep(RECOVERY_RETRY).await;
                continue;
            }
            let mut queue = self.lane.queue();
            match turn {
                turn if refused && stopping => queue.put_back(turn),
                Turn::Delivery(waiting) if refused || failed => {
                    queue.look_again(*waiting);
                    if failed {
                        queue.rest_after(started.elapsed());
                    }
                }
                Turn::Unsettled(unsettled) if failed => {
                    queue.failed_again(unsettled, started.elapsed());
                }
                Turn::Unsettled(unsettled) if refused => queue.still_busy(unsettled),
                Turn::Delivery(_) | Turn::Unsettled(_) => queue.end_rest(),
            }
        }
    }

    async fn run_unsettled(&self, found: &WaitingMatch, lane: &LaneUse<'_>) {
        let enforces = {
            let runtime = self.runtime();
            runtime.admits(Some(&found.key.guild_id)) && !runtime.dry_run()
        };
        if enforces {
            let matched = found.matched.clone();
            let at_iso = &found.claimed_at_iso;
            self.enforce(&self.ledger, &found.key, None, matched, at_iso, lane)
                .await;
        }
    }

    async fn run<T: AutomodClaimLedger>(
        &self,
        ledger: &T,
        delivery: &MessageDelivery,
        at_iso: &str,
        lane: &LaneUse<'_>,
        stored: &mut Option<Stored>,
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
        // A stored match needs its own end, also when its message is gone or was edited again.
        // So it keeps its key, and `enforce` reads the message as it is now. A dry-run stores
        // nothing for later, so after a switch to it the delivery is handled as a new one.
        let known = stored.clone();
        let (delivery, key) = match known.filter(|known| known.key.dry_run == dry_run) {
            Some(known) if known.is_new => {
                return self
                    .enforce(ledger, &known.key, None, known.matched, at_iso, lane)
                    .await;
            }
            Some(known) => (Cow::Borrowed(delivery), known.key),
            None => {
                let Some(delivery) = self.enrich(delivery, lane).await else {
                    return unavailable;
                };
                let Some(key) = DeliveryKey::from_delivery(&delivery, dry_run) else {
                    return unavailable;
                };
                (delivery, key)
            }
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
        let (claim, matched, is_new) = match claim {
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
            | LedgerClaim::Recovered(claim, Some(matched), _) => (claim, matched, false),
            LedgerClaim::Acquired(claim) | LedgerClaim::Recovered(claim, None, _) => {
                let (inspection, live_ages) =
                    self.runtime()
                        .inspect_for_lane(&delivery, T::ON_RECORD, repeated);
                match inspection {
                    Inspection::Accepted(funnel) => {
                        let receipt = receipt(false, false, CompletionKind::Accepted);
                        return self.settle(ledger, &claim, funnel, receipt).await;
                    }
                    Inspection::Matched(matched) if dry_run => {
                        return self.dry_run(ledger, &claim, &matched).await;
                    }
                    Inspection::Matched(mut matched) => {
                        match ledger.ledger_preserve(&claim, &matched).await {
                            Ok(true) => {
                                if matched.filter == AutomodFilter::RepeatedMessage && !repeated {
                                    matched.earlier_copies_ms = live_ages;
                                }
                                (claim, matched, true)
                            }
                            // Fail closed: never release an undecided match.
                            _ => return retain(&matched, RetainReason::PreserveRefused),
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
            // A recovered claim can already be counted. It cannot be released for
            // the queue to reclaim, so finish the recheck before the checkpoint.
            let trouble = Trouble::default();
            let recovery =
                LaneUse::new(&self.lane, WhenBusy::WorkerWaits, Instant::now(), &trouble);
            return self
                .enforce(
                    ledger,
                    &key,
                    Some((claim, true)),
                    matched,
                    at_iso,
                    &recovery,
                )
                .await;
        }
        *stored = Some(Stored {
            key: key.clone(),
            matched: matched.clone(),
            is_new,
        });
        let claim = if lane.has_waited() {
            self.release(ledger, &claim).await;
            None
        } else {
            Some((claim, false))
        };
        self.enforce(ledger, &key, claim, matched, at_iso, &lane.hands_off())
            .await
    }

    fn refresh(&self) {
        if let Some(config) = self.live_config.get().and_then(|live| live()) {
            self.runtime().apply_live_config(&config);
        }
    }

    fn runtime(&self) -> MutexGuard<'_, AutomodRuntime> {
        self.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Partial updates and role-less creates need the authoritative message
    /// and its author's roles. A failed lookup is not an empty snapshot.
    async fn enrich<'a>(
        &self,
        delivery: &'a MessageDelivery,
        lane: &LaneUse<'_>,
    ) -> Option<Cow<'a, MessageDelivery>> {
        if delivery.snapshot.is_some() {
            return Some(Cow::Borrowed(delivery));
        }
        let guild_id = delivery.guild_id.as_deref()?;
        let lane = lane.until_stored();
        let fetched = self
            .facts
            .fetch_message(guild_id, &delivery.channel_id, &delivery.message_id, &lane)
            .await?;
        with_fetched_message(delivery, &fetched.message, &fetched.author_role_ids).map(Cow::Owned)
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

    /// Protection before counting; count once; delete first, then the ladder. The lane
    /// is taken before the count, so that no counted message waits for it. The message is
    /// read again on that lane, because the event may be old: Discord sends events again
    /// after a restart, and they wait behind others. When the lane came late, the server and
    /// the author are checked again on it, so that no other call can come in between.
    async fn enforce<T: AutomodClaimLedger>(
        &self,
        ledger: &T,
        key: &DeliveryKey,
        claim: Option<(T::Claim, bool)>,
        mut matched: AutomodMatch,
        at_iso: &str,
        lane: &LaneUse<'_>,
    ) -> Activation {
        let recovered = matches!(claim, Some((_, true)));
        let mut facts = self.facts.target_facts(&matched.subject, lane).await;
        let mut gate = self.runtime().target_gate(&matched, facts.as_ref());
        let (delete, _own_call) = if gate == TargetGate::Allowed {
            let ready = || {
                self.executor.ready_delete(
                    &matched.subject.channel_id,
                    &matched.subject.message_id,
                    lane.has_waited(),
                )
            };
            let (ready, own_call) = lane.call_and_hold(ready).await;
            if lane.was_refused() && lane.gives_up() {
                tracing::warn!("automod delete not sent: send lane busy; tried again later");
            }
            (Some(ready), own_call)
        } else {
            (None, None)
        };
        if let Some(Ok(ready)) = delete.as_ref().filter(|_| lane.facts_are_old()) {
            if lane.may_check_again() {
                let lane = lane.on(Some(ready));
                facts = self.facts.target_facts(&matched.subject, &lane).await;
                gate = self.runtime().target_gate(&matched, facts.as_ref());
            } else {
                lane.refuse();
            }
        }
        let decided = matches!(gate, TargetGate::Allowed | TargetGate::Protected(_));
        let now = match &facts {
            Some(facts) if decided && !lane.was_refused() => {
                let lane = lane.on(delete.as_ref().and_then(|ready| ready.as_ref().ok()));
                self.filter_now(&matched, key, facts, &lane, recovered)
                    .await
            }
            _ => None,
        };
        let settings = self.runtime().without_repeat_history();
        if matches!(now, Some(Some(_))) && lane.stopping() {
            lane.refuse();
        }
        let unavailable = activation(matched.funnel, ActivationOutcome::Unavailable);
        let unchanged = settings.target_gate(&matched, facts.as_ref()) == gate;
        let Some(filter) = now.filter(|_| unchanged && !lane.was_refused()) else {
            if recovered {
                return retain(&matched, RetainReason::RecheckUnavailable);
            }
            if let Some((claim, _)) = &claim {
                self.release(ledger, claim).await;
            }
            return unavailable;
        };
        let claim = match claim {
            Some((claim, _)) => claim,
            None => match ledger.ledger_claim(key).await {
                Ok(LedgerClaim::Preserved(claim, _)) => claim,
                Ok(LedgerClaim::Replayed(stored)) => {
                    let outcome = ActivationOutcome::Duplicate(Some(stored));
                    return activation(FunnelDisposition::None, outcome);
                }
                Ok(LedgerClaim::Acquired(claim)) => {
                    self.release(ledger, &claim).await;
                    return unavailable;
                }
                Ok(LedgerClaim::InFlight | LedgerClaim::Recovered(..)) => return unavailable,
                Err(error) => {
                    tracing::warn!(%error, "automod claim unavailable");
                    return unavailable;
                }
            },
        };
        let claim = &claim;
        let Some(filter) = filter else {
            drop(delete);
            let receipt = receipt(
                true,
                false,
                if recovered {
                    CompletionKind::AlreadyProcessed
                } else {
                    CompletionKind::Accepted
                },
            );
            return self.settle(ledger, claim, matched.funnel, receipt).await;
        };
        matched.filter = filter;
        let matched = &matched;
        let reason = format!("automod: {filter}");
        let not_sent = |error: DiscordError| {
            tracing::warn!(
                guild_id = %matched.subject.guild_id,
                message_id = %matched.subject.message_id,
                cause = error.cause(),
                "automod delete not sent; counted message left up"
            );
            receipt(true, false, CompletionKind::SanctionRefused)
        };
        let violation = match ledger
            .ledger_record(claim, &matched.subject, matched.filter, at_iso)
            .await
        {
            Ok(violation) => violation,
            Err(error) => {
                tracing::warn!(%error, "automod violation ledger failed");
                // Release refuses a counted claim, so an ambiguous commit
                // stays as reconciliation evidence.
                if !recovered && self.release(ledger, claim).await {
                    return unavailable;
                }
                return retain(matched, RetainReason::Ledger);
            }
        };
        let plan = settings.plan(matched, violation, facts.as_ref());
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
                return retain(matched, RetainReason::PlanUnavailable);
            }
            PlanOutcome::Ready => false,
            PlanOutcome::SanctionRefused => true,
        };
        let ready = match delete {
            Some(Ok(ready)) => ready,
            Some(Err(error)) => {
                return self
                    .settle(ledger, claim, plan.funnel, not_sent(error))
                    .await
            }
            None => return retain(matched, RetainReason::PlanUnavailable),
        };
        if !matches!(ledger.ledger_mark_started(claim).await, Ok(true)) {
            return retain(matched, RetainReason::FenceRefused);
        }
        let subject = &plan.subject;
        match self.executor.send_ready_delete(ready, &reason).await {
            Ok(()) => {}
            Err(error @ DiscordError::Guard(_)) => {
                return self
                    .settle(ledger, claim, plan.funnel, not_sent(error))
                    .await;
            }
            Err(error) if error.is_safe_pre_mutation() => {
                let receipt = receipt(true, false, CompletionKind::SanctionRefused);
                return self.settle(ledger, claim, plan.funnel, receipt).await;
            }
            Err(_) => return retain(matched, RetainReason::UncertainDelete),
        }
        let outcome = if refused {
            CompletionKind::SanctionRefused
        } else {
            match plan.effects.get(1) {
                None => CompletionKind::Deleted,
                Some(AutomodEffect::WarnMember) => CompletionKind::Warned,
                Some(AutomodEffect::TimeoutMember { seconds }) => {
                    let until = timeout_until_iso(*seconds);
                    match self
                        .executor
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
                        Err(_) => return retain(matched, RetainReason::UncertainTimeout),
                    }
                }
                Some(AutomodEffect::DeleteMessage) => CompletionKind::Deleted,
            }
        };
        self.settle(ledger, claim, plan.funnel, receipt(true, true, outcome))
            .await
    }

    /// What the message breaks as it is now, under the settings of this moment.
    /// `None`: it could not be read. `Some(None)`: nothing, or it is gone.
    async fn filter_now(
        &self,
        matched: &AutomodMatch,
        key: &DeliveryKey,
        facts: &TargetFacts,
        lane: &LaneUse<'_>,
        recovered: bool,
    ) -> Option<Option<AutomodFilter>> {
        let subject = &matched.subject;
        let message = self.facts.current_message(subject, lane).await.ok()?;
        self.refresh();
        let Some(message) = message else {
            return Some(None);
        };
        let roles = &facts.target.role_ids;
        let now = current_delivery(&message, key.kind, &subject.guild_id, roles)?;
        let edited = !key.is_revision(&now);
        let snapshot = now.snapshot.as_ref()?;
        if !subject.is_of(snapshot) {
            // An answer about another message says nothing about this one.
            lane.note_failed_read();
            return None;
        }
        let mut runtime = self.runtime();
        let filter = runtime.filter_now(matched, snapshot, edited);
        if recovered
            && !edited
            && matched.filter == AutomodFilter::RepeatedMessage
            && matched.earlier_copies_ms.is_empty()
            && !runtime.effective_config().policy.is_exempt(snapshot)
        {
            return Some(Some(matched.filter));
        }
        Some(filter)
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

fn retain(matched: &AutomodMatch, reason: RetainReason) -> Activation {
    tracing::warn!(
        guild_id = %matched.subject.guild_id,
        message_id = %matched.subject.message_id,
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
    last_own_roles: Mutex<Option<OwnRoles>>,
    last_read_warning: Mutex<Option<tokio::time::Instant>>,
    unreadable_channels: Mutex<HashMap<String, Instant>>,
}

/// The bot's own roles in one server.
#[derive(Clone)]
struct OwnRoles {
    /// When the read began.
    since: Instant,
    guild_id: String,
    role_ids: Vec<String>,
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
            last_own_roles: Mutex::default(),
            last_read_warning: Mutex::new(None),
            unreadable_channels: Mutex::default(),
        }
    }

    fn warn_unreadable(&self, channel_id: &str) {
        let now = Instant::now();
        let mut channels = self
            .unreadable_channels
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        channels.retain(|_, warned| now.duration_since(*warned) < UNREADABLE_AGAIN_AFTER);
        if channels.len() < UNREADABLE_CHANNELS_MAX && !channels.contains_key(channel_id) {
            channels.insert(channel_id.to_owned(), now);
            tracing::warn!(channel_id, "automod_channel_unreadable");
        }
    }

    async fn get(&self, path: &str, step: &'static str, lane: &LaneUse<'_>) -> Option<Value> {
        self.read(path, step, lane).await.ok().flatten()
    }

    async fn read(
        &self,
        path: &str,
        step: &'static str,
        lane: &LaneUse<'_>,
    ) -> Result<Option<Value>, DiscordError> {
        let result = lane.get_json(&self.executor, path).await;
        match &result {
            Ok(_) => {}
            Err(error) if error.is_admission_blocked() && !lane.gives_up() => {}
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
            }
        }
        result
    }

    async fn message(
        &self,
        channel_id: &str,
        message_id: &str,
        lane: &LaneUse<'_>,
    ) -> Result<Option<Message>, DiscordError> {
        let path = format!("/channels/{channel_id}/messages/{message_id}");
        let message = self.read(&path, "message", lane).await;
        if matches!(message, Err(DiscordError::Rejected(_))) {
            self.warn_unreadable(channel_id);
        }
        message?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| DiscordError::Unavailable("invalid message".into()))
    }

    async fn bot_user_id(&self, lane: &LaneUse<'_>) -> Option<String> {
        if let Some(id) = self.bot_user_id.get() {
            return Some(id.clone());
        }
        let id = lane.bot_user_id(&self.executor).await.ok()?.to_string();
        Some(self.bot_user_id.get_or_init(|| id).clone())
    }

    fn last_own_roles(&self) -> MutexGuard<'_, Option<OwnRoles>> {
        self.last_own_roles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// They decide about a warning and a timeout, never about a delete. So a check on the
    /// held lane takes them from the check before.
    async fn own_roles(
        &self,
        guild_id: &str,
        bot_id: &str,
        lane: &LaneUse<'_>,
    ) -> Option<Vec<String>> {
        let last = self.last_own_roles().clone();
        let last = last.filter(|own| {
            let is_recent = lane.has_backlog() && own.since.elapsed() < OWN_ROLES_FOR;
            own.guild_id == guild_id && (is_recent || lane.holds())
        });
        match last {
            Some(last) => Some(last.role_ids),
            None => self.own_roles_now(guild_id, bot_id, lane).await,
        }
    }

    async fn own_roles_now(
        &self,
        guild_id: &str,
        bot_id: &str,
        lane: &LaneUse<'_>,
    ) -> Option<Vec<String>> {
        let since = Instant::now();
        let path = format!("/guilds/{guild_id}/members/{bot_id}");
        let member = self.get(&path, "bot_member", lane).await?;
        if text(member.get("user")?, "id")? != bot_id {
            return None;
        }
        let role_ids = member_roles(&member)?;
        if lane.may_check_again() {
            *self.last_own_roles() = Some(OwnRoles {
                since,
                guild_id: guild_id.to_owned(),
                role_ids: role_ids.clone(),
            });
        }
        Some(role_ids)
    }

    async fn resolve_target(
        &self,
        subject: &MessageSubject,
        lane: &LaneUse<'_>,
    ) -> Option<TargetFacts> {
        let guild_id = subject.guild_id.as_str();
        let bot_id = self.bot_user_id(lane).await?;
        let mut bot_roles = self.own_roles(guild_id, &bot_id, lane).await?;
        let guild = self
            .get(&format!("/guilds/{guild_id}"), "guild", lane)
            .await?;
        lane.facts_begin();
        let owner_id = text(&guild, "owner_id")?;
        let guild_roles = guild.get("roles")?.as_array()?;
        let known = guild_roles
            .iter()
            .map(|role| text(role, "id").map(str::to_owned))
            .collect::<Option<HashSet<_>>>()?;
        if !bot_roles.iter().all(|role| known.contains(role)) {
            bot_roles = self.own_roles_now(guild_id, &bot_id, lane).await?;
        }
        let member = self
            .get(
                &format!("/guilds/{guild_id}/members/{}", subject.author_id),
                "target_member",
                lane,
            )
            .await?;
        let user = member.get("user")?;
        if text(user, "id")? != subject.author_id {
            return None;
        }
        let is_bot = user.get("bot").and_then(Value::as_bool).unwrap_or(false);
        let target_roles = member_roles(&member)?;
        let mut protected = self.protected_role_ids.clone();
        let (mut target_top, mut bot_top, mut bot_permissions) = (0_i64, 0_i64, 0_u64);
        for role in guild_roles {
            let id = text(role, "id")?;
            let position = role.get("position").and_then(Value::as_i64)?;
            let permissions: u64 = text(role, "permissions")?.parse().ok()?;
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
        guild_id: &str,
        channel_id: &str,
        message_id: &str,
        lane: &LaneUse<'_>,
    ) -> Option<FetchedMessage> {
        let message = self.message(channel_id, message_id, lane).await.ok()??;
        let author_id = message.author.id.to_string();
        let member = self
            .get(
                &format!("/guilds/{guild_id}/members/{author_id}"),
                "target_member",
                lane,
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

    async fn target_facts(
        &self,
        subject: &MessageSubject,
        lane: &LaneUse<'_>,
    ) -> Option<TargetFacts> {
        self.resolve_target(subject, lane).await
    }

    async fn current_message(
        &self,
        subject: &MessageSubject,
        lane: &LaneUse<'_>,
    ) -> Result<Option<Message>, DiscordError> {
        self.message(&subject.channel_id, &subject.message_id, lane)
            .await
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn member_roles(member: &Value) -> Option<Vec<String>> {
    member
        .get("roles")?
        .as_array()?
        .iter()
        .map(|role| role.as_str().map(str::to_owned))
        .collect()
}
