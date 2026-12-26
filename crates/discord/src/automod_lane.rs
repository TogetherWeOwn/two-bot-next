//! The queue ends with the process, and Discord may never send its events again,
//! because the gateway has saved them.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;
use two_bot_core::automod_runtime::{AutomodMatch, DeliveryKey, MessageDelivery, WaitingMatch};
use two_bot_core::send_admission::AdmissionError;

use crate::executor::{
    bot_user_id_in, ActionExecutor, DiscordError, ReadyDelete, BLOCKED_RETRY_SLEEP_MS,
};
use crate::lookup_turns::LookupTurns;

pub(crate) const MAX_WAITING: usize = 64;
pub(crate) const LANE_WAIT: Duration = Duration::from_millis(2_500);
/// Longest time [`AutomodActivation::process`] waits for room in a full queue.
///
/// [`AutomodActivation::process`]: crate::automod_activation::AutomodActivation::process
pub const ROOM_WAIT: Duration = Duration::from_secs(10);
pub(crate) const LANE_RETRY: Duration = Duration::from_millis(BLOCKED_RETRY_SLEEP_MS);
/// Other calls ask for a busy lane every [`LANE_RETRY`]. The background task asks right
/// after its last call, so without this pause it would nearly always come first.
const OTHERS_FIRST: Duration = Duration::from_millis(3 * BLOCKED_RETRY_SLEEP_MS);
/// The gateway worker drops a delivery after 12 s. If a call is running then, nobody gives
/// the lane back for a minute. So a delivery that is not stored gets no read later than this.
pub const READS_UNTIL: Duration = Duration::from_secs(5);
/// For the same reason the background task makes the calls for a stored match that come
/// later than this after the first one. The last two of them run without a break.
pub const HANDS_OFF_AFTER: Duration = Duration::from_millis(1_500);
/// What automod knows about the server and the author may wait this long for the lane, all
/// waits together. Roles or the owner may change in that time, so after a longer wait it
/// checks both again.
pub(crate) const FACTS_WAIT: Duration = Duration::from_millis(750);
/// The background task checks again no later than this after its first call for a match.
pub(crate) const CHECKS_AGAIN_UNTIL: Duration = Duration::from_secs(60);
pub(crate) const RECOVERY_RETRY: Duration = Duration::from_millis(250);
/// How long one process looks again at a stored match after reads that fail.
const LOOK_AGAIN_FOR: Duration = Duration::from_secs(15 * 60);
/// The most stored matches that wait for a later look.
const LOOK_AGAIN_MAX: usize = 3_000;
const FIRST_REST: Duration = Duration::from_secs(1);
const LONGEST_REST: Duration = Duration::from_secs(30);

pub(crate) struct Waiting {
    pub(crate) delivery: MessageDelivery,
    pub(crate) at_iso: String,
    pub(crate) arrived: Instant,
    pub(crate) stored: Option<Stored>,
}

#[derive(Clone)]
pub(crate) struct Stored {
    pub(crate) key: DeliveryKey,
    pub(crate) matched: AutomodMatch,
    /// No other delivery stored it before, so none can have settled it.
    pub(crate) is_new: bool,
}

/// A match in the claim store that nobody has settled. The task looks at it after
/// all new deliveries. It gives up when a read fails after `until`.
pub(crate) struct Unsettled {
    pub(crate) found: WaitingMatch,
    until: Instant,
}

impl Unsettled {
    pub(crate) fn new(found: WaitingMatch, since: Instant) -> Box<Self> {
        let until = since + LOOK_AGAIN_FOR;
        Box::new(Self { found, until })
    }
}

pub(crate) enum Turn {
    Delivery(Box<Waiting>),
    Unsettled(Box<Unsettled>),
}

/// What the background task does next.
pub(crate) enum Next {
    Turn(Turn),
    Rest,
    End,
}

#[derive(Default)]
pub(crate) struct Queue {
    pub(crate) items: VecDeque<Box<Waiting>>,
    /// Matches of earlier processes, as long as nobody can tell whether automod
    /// still enforces.
    pub(crate) found: Vec<WaitingMatch>,
    unsettled: VecDeque<Box<Unsettled>>,
    /// The last rest after a failed read, in which nothing is tried. Zero after a
    /// look that ended well.
    rest: Duration,
    rests_until: Option<Instant>,
    pub(crate) task: Option<JoinHandle<()>>,
    pub(crate) stop_at: Option<Instant>,
}

impl Queue {
    pub(crate) fn active(&self) -> bool {
        self.task.as_ref().is_some_and(|task| !task.is_finished())
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop_at
            .is_some_and(|stop_at| Instant::now() >= stop_at)
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.unsettled.is_empty()
    }

    pub(crate) fn next(&mut self) -> Next {
        if self.stopped() {
            return Next::End;
        }
        if self.is_empty() {
            self.end_rest();
            return Next::End;
        }
        let rests_until = self.rests_until.filter(|until| Instant::now() < *until);
        if rests_until.is_none() || !self.reads_fail() {
            let unstored = self.items.iter().position(|item| item.stored.is_none());
            if let Some(waiting) = self.items.remove(unstored.unwrap_or(0)) {
                return Next::Turn(Turn::Delivery(waiting));
            }
        }
        let Some(until) = rests_until else {
            let unsettled = self.unsettled.pop_front().map(Turn::Unsettled);
            return unsettled.map_or(Next::End, Next::Turn);
        };
        if self.stop_at.is_some_and(|stop_at| stop_at <= until) {
            Next::End
        } else {
            Next::Rest
        }
    }

    /// No look has ended well since the last failed read.
    pub(crate) fn reads_fail(&self) -> bool {
        !self.rest.is_zero()
    }

    pub(crate) fn put_back(&mut self, turn: Turn) {
        match turn {
            Turn::Delivery(waiting) => self.items.push_front(waiting),
            Turn::Unsettled(unsettled) => self.unsettled.push_front(unsettled),
        }
    }

    pub(crate) fn add_unsettled(&mut self, matches: impl IntoIterator<Item = Box<Unsettled>>) {
        self.unsettled.extend(matches);
    }

    /// Whether a delivery may join the queue. The newest stored match makes room for one
    /// that a crash would lose, and waits for a later look.
    pub(crate) fn has_room(&mut self, stored: bool) -> bool {
        if self.items.len() < MAX_WAITING {
            return true;
        }
        if stored || self.unsettled.len() >= LOOK_AGAIN_MAX {
            return false;
        }
        let newest = self.items.iter().rposition(|item| item.stored.is_some());
        let newest = newest.and_then(|newest| self.items.remove(newest));
        newest.is_some_and(|newest| self.look_again(*newest))
    }

    /// Keep a delivery that ended early, if its match is in the claim store.
    pub(crate) fn look_again(&mut self, waiting: Waiting) -> bool {
        let Some(stored) = waiting.stored else {
            return false;
        };
        if self.unsettled.len() >= LOOK_AGAIN_MAX {
            tracing::warn!("automod has too many unsettled matches; message left up");
            return false;
        }
        let found = WaitingMatch {
            key: stored.key,
            matched: stored.matched,
            claimed_at_iso: waiting.at_iso,
        };
        self.unsettled
            .push_back(Unsettled::new(found, waiting.arrived));
        true
    }

    /// The lane was busy, which costs Discord nothing.
    pub(crate) fn still_busy(&mut self, unsettled: Box<Unsettled>) {
        self.unsettled.push_front(unsettled);
        self.rests_until = Some(Instant::now() + RECOVERY_RETRY);
    }

    pub(crate) fn failed_again(&mut self, unsettled: Box<Unsettled>, took: Duration) {
        self.unsettled.push_back(unsettled);
        self.rest_after(took);
    }

    /// A read failed after `took`. Nothing is tried for a while, new deliveries
    /// included, so that a slow failure does not keep the lane from other calls. The
    /// rests get longer, up to [`LONGEST_REST`], until a look ends well.
    pub(crate) fn rest_after(&mut self, took: Duration) {
        let (now, before) = (Instant::now(), self.unsettled.len());
        self.unsettled.retain(|unsettled| now < unsettled.until);
        let matches = before - self.unsettled.len();
        if matches > 0 {
            tracing::warn!(
                matches,
                "automod gave up on unsettled matches; messages left up"
            );
        }
        let longer = (self.rest * 2).max(took * 4);
        self.rest = match self.rest {
            Duration::ZERO => FIRST_REST,
            _ => longer.min(LONGEST_REST),
        };
        self.rests_until = Some(now + self.rest);
    }

    pub(crate) fn end_rest(&mut self) {
        self.rest = Duration::ZERO;
        self.rests_until = None;
    }

    /// Everything that is left at a stop: all of it, and what has a stored match.
    pub(crate) fn leave(&mut self) -> (usize, usize) {
        let stored = std::mem::take(&mut self.unsettled).len();
        let stored = stored + std::mem::take(&mut self.found).len();
        let items = std::mem::take(&mut self.items);
        let matched = items.iter().filter(|waiting| waiting.stored.is_some());
        (items.len() + stored, matched.count() + stored)
    }
}

/// What ended one run of a delivery early, although it may work later.
#[derive(Default)]
pub(crate) struct Trouble {
    lane_busy: AtomicBool,
    read_failed: AtomicBool,
    first_call: OnceLock<Instant>,
    /// Waits for the lane since Discord's answer about the server.
    facts_waited_ms: AtomicU64,
}

#[derive(Clone, Copy)]
struct Busy {
    since: Instant,
    seen: Instant,
}

type EventsWait = Box<dyn Fn() -> bool + Send + Sync>;

pub(crate) struct Lane {
    lookups: Arc<LookupTurns>,
    /// Whether events wait for the gateway worker at this moment.
    pub(crate) events_wait: OnceLock<EventsWait>,
    queue: Mutex<Queue>,
    busy: Mutex<Option<Busy>>,
    own_call: tokio::sync::Mutex<()>,
    /// [`LookupTurns::refused`] when the background task last looked.
    refused: AtomicU64,
}

impl Lane {
    pub(crate) fn new(lookups: Arc<LookupTurns>) -> Self {
        Self {
            lookups,
            events_wait: OnceLock::new(),
            queue: Mutex::default(),
            busy: Mutex::default(),
            own_call: tokio::sync::Mutex::default(),
            refused: AtomicU64::default(),
        }
    }

    pub(crate) fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a delivery that needs the lane since `needed` may try again.
    fn record_refusal(&self, needed: Instant) -> bool {
        let now = Instant::now();
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        let since = busy
            .filter(|busy| now.duration_since(busy.seen) <= LANE_WAIT)
            .map_or(now, |busy| busy.since);
        *busy = Some(Busy { since, seen: now });
        now.duration_since(since.max(needed)) < LANE_WAIT
    }

    /// Other calls have kept the lane busy for [`LANE_WAIT`] without a break.
    pub(crate) fn is_lost(&self) -> bool {
        let busy = *self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        busy.is_some_and(|busy| {
            busy.seen.duration_since(busy.since) >= LANE_WAIT && busy.seen.elapsed() <= LANE_WAIT
        })
    }

    pub(crate) fn events_wait(&self) -> bool {
        self.events_wait
            .get()
            .is_some_and(|events_wait| events_wait())
    }

    /// Leave the lane free for a moment if it has refused a call since the last pause.
    async fn let_others_go_first(&self) {
        let refused = self.lookups.refused();
        if self.refused.swap(refused, Ordering::AcqRel) != refused {
            tokio::time::sleep(OTHERS_FIRST).await;
        }
    }

    fn end_busy(&self) {
        *self.busy.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhenBusy {
    WorkerBehindQueue,
    WorkerTriesOnce,
    /// Nothing is stored yet. A crash loses the delivery once the worker has let it go.
    WorkerReadsFirst,
    /// Nothing of the delivery may be stored or queued.
    WorkerWaits,
    /// The match is stored, so the worker makes no more calls once events wait for it or
    /// after [`HANDS_OFF_AFTER`].
    WorkerHandsOff,
    TaskGivesUp,
    TaskComesBack,
}

/// How one run of a delivery uses the send lane. [`AutomodFacts`] makes its Discord
/// reads with [`Self::get_json`] and [`Self::bot_user_id`], which know what a busy lane
/// means for this run.
///
/// [`AutomodFacts`]: crate::automod_activation::AutomodFacts
#[derive(Clone, Copy)]
pub struct LaneUse<'a> {
    lane: &'a Lane,
    when_busy: WhenBusy,
    needed: Instant,
    trouble: &'a Trouble,
    held: Option<&'a ReadyDelete>,
}

impl<'a> LaneUse<'a> {
    pub(crate) fn new(
        lane: &'a Lane,
        when_busy: WhenBusy,
        needed: Instant,
        trouble: &'a Trouble,
    ) -> Self {
        Self {
            lane,
            when_busy,
            needed,
            trouble,
            held: None,
        }
    }

    /// Discord has just answered the first read that decides about protection. Only a wait
    /// for the lane that comes after it makes the facts older.
    pub fn facts_begin(self) {
        self.trouble.facts_waited_ms.store(0, Ordering::Release);
    }

    pub(crate) fn facts_are_old(self) -> bool {
        let waited = self.trouble.facts_waited_ms.load(Ordering::Acquire);
        waited > FACTS_WAIT.as_millis() as u64
    }

    fn facts_have_waited(self, waited: Duration) {
        let waited = waited.as_millis() as u64;
        self.trouble
            .facts_waited_ms
            .fetch_add(waited, Ordering::AcqRel);
    }

    /// The gateway worker leaves a stored match to the background task, because the checks
    /// could take longer than it has.
    pub(crate) fn may_check_again(self) -> bool {
        let until = match self.when_busy {
            WhenBusy::TaskGivesUp | WhenBusy::TaskComesBack => CHECKS_AGAIN_UNTIL,
            WhenBusy::WorkerWaits => READS_UNTIL,
            _ => return false,
        };
        let first_call = self.trouble.first_call.get();
        first_call.is_some_and(|first| first.elapsed() < until)
    }

    /// One strict read. `Ok(None)`: Discord says that it does not exist.
    pub async fn get_json(
        self,
        executor: &ActionExecutor,
        path: &str,
    ) -> Result<Option<serde_json::Value>, DiscordError> {
        if let Some(ready) = self.held {
            if self.stopping() {
                return self.refused();
            }
            return self.note(executor.get_json_strict_on(ready, path).await);
        }
        let result = self.call(|| async {
            if self.has_waited() {
                executor.get_json_strict_in_turn(path).await
            } else {
                executor.get_json_strict(path).await
            }
        });
        self.note(result.await)
    }

    pub async fn bot_user_id(self, executor: &ActionExecutor) -> Result<u64, DiscordError> {
        if self.holds() {
            let user = self.get_json(executor, "/users/@me").await?;
            return bot_user_id_in(&user.unwrap_or_default());
        }
        let result = self.call(|| async {
            if self.has_waited() {
                executor.current_bot_user_id_in_turn().await
            } else {
                executor.current_bot_user_id().await
            }
        });
        self.note(result.await)
    }

    fn note<T>(self, result: Result<T, DiscordError>) -> Result<T, DiscordError> {
        if matches!(&result, Err(error) if !error.is_admission_blocked() && error.may_pass()) {
            self.note_failed_read();
        }
        result
    }

    /// The same read may work later.
    pub(crate) fn note_failed_read(self) {
        self.trouble.read_failed.store(true, Ordering::Release);
    }

    /// A read failed for a reason that may pass.
    pub(crate) fn read_failed(self) -> bool {
        self.trouble.read_failed.load(Ordering::Acquire)
    }

    pub(crate) fn on<'b>(self, ready: Option<&'b ReadyDelete>) -> LaneUse<'b>
    where
        'a: 'b,
    {
        LaneUse {
            held: ready,
            ..self
        }
    }

    pub(crate) fn until_stored(self) -> Self {
        let when_busy = match self.when_busy {
            WhenBusy::WorkerBehindQueue | WhenBusy::WorkerTriesOnce => WhenBusy::WorkerReadsFirst,
            other => other,
        };
        Self { when_busy, ..self }
    }

    pub(crate) fn hands_off(self) -> Self {
        let when_busy = match self.when_busy {
            WhenBusy::WorkerTriesOnce => WhenBusy::WorkerHandsOff,
            other => other,
        };
        Self { when_busy, ..self }
    }

    pub(crate) fn refuse(self) {
        self.trouble.lane_busy.store(true, Ordering::Release);
    }

    fn refused<T>(self) -> Result<T, DiscordError> {
        self.refuse();
        let blocked = AdmissionError::Blocked.to_string();
        Err(DiscordError::Unavailable(blocked))
    }

    pub(crate) fn was_refused(self) -> bool {
        self.trouble.lane_busy.load(Ordering::Acquire)
    }

    pub(crate) fn has_waited(self) -> bool {
        matches!(
            self.when_busy,
            WhenBusy::TaskGivesUp | WhenBusy::TaskComesBack
        )
    }

    /// More matches wait behind the one that the background task handles.
    pub(crate) fn has_backlog(self) -> bool {
        self.has_waited() && !self.lane.queue().is_empty()
    }

    /// The lane is already taken for the delete.
    pub(crate) fn holds(self) -> bool {
        self.held.is_some()
    }

    pub(crate) fn gives_up(self) -> bool {
        self.when_busy == WhenBusy::TaskGivesUp && !self.stopping()
    }

    pub(crate) fn stopping(self) -> bool {
        self.has_waited() && self.lane.queue().stopped()
    }

    fn leaves_it_to_the_task(self) -> bool {
        match self.when_busy {
            WhenBusy::WorkerBehindQueue => true,
            WhenBusy::WorkerHandsOff => {
                let first_call = self.trouble.first_call.get();
                self.lane.events_wait()
                    || first_call.is_some_and(|first| first.elapsed() >= HANDS_OFF_AFTER)
            }
            WhenBusy::WorkerReadsFirst => self.lane.queue().stopped(),
            _ => false,
        }
    }

    /// A stored match makes way for a new delivery, whose time to try is limited.
    fn tries_again(self) -> bool {
        match self.when_busy {
            WhenBusy::TaskGivesUp | WhenBusy::WorkerWaits => true,
            WhenBusy::TaskComesBack => self.lane.queue().items.is_empty(),
            _ => false,
        }
    }

    /// The worker and the background task take turns, one call each.
    async fn own_turn(self) -> Option<tokio::sync::MutexGuard<'a, ()>> {
        let turn = self.lane.own_call.lock();
        if self.when_busy != WhenBusy::WorkerReadsFirst {
            return Some(turn.await);
        }
        let turn = tokio::time::timeout(LANE_WAIT, turn).await.ok()?;
        let may_read = self.needed.elapsed() < READS_UNTIL && !self.lane.queue().stopped();
        may_read.then_some(turn)
    }

    pub(crate) async fn call<T, Attempt>(
        self,
        attempt: impl Fn() -> Attempt,
    ) -> Result<T, DiscordError>
    where
        Attempt: Future<Output = Result<T, DiscordError>>,
    {
        let (result, _own_call, waited) = self.take_turn(attempt).await;
        self.facts_have_waited(waited);
        result
    }

    /// For an attempt that takes the lane and sends nothing, so all its time is waiting.
    pub(crate) async fn call_and_hold<T, Attempt>(
        self,
        attempt: impl Fn() -> Attempt,
    ) -> (
        Result<T, DiscordError>,
        Option<tokio::sync::MutexGuard<'a, ()>>,
    )
    where
        Attempt: Future<Output = Result<T, DiscordError>>,
    {
        let asked = Instant::now();
        let (result, own_call, _) = self.take_turn(attempt).await;
        self.facts_have_waited(asked.elapsed());
        (result, own_call)
    }

    /// Also says how long the call waited for the lane. All of its time counts if any call
    /// waited for a lookup or a rate limit meanwhile, because it may have been this one.
    async fn take_turn<T, Attempt>(
        self,
        attempt: impl Fn() -> Attempt,
    ) -> (
        Result<T, DiscordError>,
        Option<tokio::sync::MutexGuard<'a, ()>>,
        Duration,
    )
    where
        Attempt: Future<Output = Result<T, DiscordError>>,
    {
        let asked = Instant::now();
        self.trouble.first_call.get_or_init(Instant::now);
        if !self.leaves_it_to_the_task() {
            if self.has_waited() {
                self.lane.let_others_go_first().await;
            }
            while !self.stopping() {
                let Some(own_call) = self.own_turn().await else {
                    break;
                };
                let lookups = self.lane.lookups.ended();
                let turns = self.lane.lookups.waited();
                let waited = asked.elapsed();
                let result = attempt().await;
                if !matches!(&result, Err(error) if error.is_admission_blocked()) {
                    self.lane.end_busy();
                    let own_call = result.is_ok().then_some(own_call);
                    let went_at_once = self.lane.lookups.waited() == turns;
                    let waited = if went_at_once {
                        waited
                    } else {
                        asked.elapsed()
                    };
                    return (result, own_call, waited);
                }
                if self.lane.lookups.ended() != lookups {
                    self.lane.end_busy();
                }
                drop(own_call);
                if !self.lane.record_refusal(self.needed) || !self.tries_again() {
                    break;
                }
                tokio::time::sleep(LANE_RETRY).await;
            }
        }
        (self.refused(), None, asked.elapsed())
    }
}
