//! What happens to an RSVP once reception has admitted it.
//!
//! RSVPs finish one after another. A cold resume leaves some from the old session
//! behind. Those still count, but new ones must not
//! wait for them, because the bot acknowledges those at once, and a crash before they
//! are saved loses them without a word. So the old ones have a line of their own and
//! give way. Only what one member pressed stays in the order in which it was pressed.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::{BoxFuture, OptionFuture, Shared};
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt as _, StreamExt as _};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use tracing::warn;
use two_bot_discord::give_way::{GiveWay, Urgent};
use two_bot_discord::interactions::InteractionRuntime;
use two_bot_discord::rsvp::PreparedRsvp;
use two_bot_discord::DiscordError;

/// Cap on admitted in-flight RSVP work of one line per shard runner:
/// spawned-but-uncompleted prepares plus queued entries.
pub(crate) const RSVP_IN_FLIGHT_LIMIT: usize = 32;

/// Drop guard for the bounded RSVP admission counter
/// ([`RSVP_IN_FLIGHT_LIMIT`]). The
/// permit travels with its [`Accepted`] and releases when the RSVP is done,
/// including by panic unwind, so a stalled line refuses new interactions
/// instead of buffering them forever.
pub(crate) struct RsvpPermit {
    in_flight: Arc<AtomicUsize>,
}

impl RsvpPermit {
    /// Admit one RSVP interaction, or `None` at capacity. A refused
    /// admission rolls its optimistic increment back immediately; the
    /// caller counts the refusal via `gateway_rsvp_refused`.
    fn try_acquire(in_flight: &Arc<AtomicUsize>) -> Option<Self> {
        if in_flight.fetch_add(1, Ordering::AcqRel) >= RSVP_IN_FLIGHT_LIMIT {
            in_flight.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self {
            in_flight: Arc::clone(in_flight),
        })
    }
}

impl Drop for RsvpPermit {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// When a press may be acknowledged.
pub(crate) enum Turn {
    /// At once.
    Now,
    /// At once, but time has passed since it was read.
    Late,
    Old(OldTurn),
}

/// The bot's calls share one send lane, and a new RSVP that is already acknowledged needs
/// it to finish. So old acknowledgements go one at a time, and only while no new RSVP is
/// unfinished. One can be on its way when a new RSVP arrives, and none follows it.
pub(crate) struct OldTurn {
    urgent: Arc<watch::Sender<Urgent>>,
    way: GiveWay,
    queue: Arc<tokio::sync::Mutex<()>>,
    expires: Instant,
}

impl OldTurn {
    /// Lasts until the guards are dropped. Without a turn it ends when Discord forgets the
    /// press. The acknowledgement then fails unsent, and the member sees that.
    pub(crate) async fn take(self) -> (tokio::sync::OwnedMutexGuard<()>, Urgency) {
        let waits = Urgency::acknowledgement(&self.urgent);
        loop {
            let _ = tokio::time::timeout_at(self.expires, self.way.clear()).await;
            let turn = Arc::clone(&self.queue).lock_owned().await;
            if self.way.is_clear() || Instant::now() >= self.expires {
                return (turn, waits);
            }
        }
    }
}

type Acknowledgement = JoinHandle<Result<PreparedRsvp, DiscordError>>;

/// Resolves, either way, when an RSVP is done.
type Done = Shared<oneshot::Receiver<()>>;

struct Accepted {
    acknowledgement: Acknowledgement,
    completed: oneshot::Sender<bool>,
    member: Option<u64>,
    /// Unfinished presses that the other line may still be saving.
    after: Option<Vec<Done>>,
    /// Counts as urgent until it is done.
    _urgent: Option<Urgency>,
    _done: oneshot::Sender<()>,
    _permit: RsvpPermit,
}

/// Counts in [`Urgent`] for as long as it lives.
pub(crate) struct Urgency {
    urgent: Arc<watch::Sender<Urgent>>,
    counts: Counts,
}

enum Counts {
    Work,
    Acknowledgement,
    Member(u64),
}

impl Urgency {
    fn work(urgent: &Arc<watch::Sender<Urgent>>) -> Self {
        urgent.send_modify(|urgent| urgent.work += 1);
        Self {
            urgent: Arc::clone(urgent),
            counts: Counts::Work,
        }
    }

    fn acknowledgement(urgent: &Arc<watch::Sender<Urgent>>) -> Self {
        urgent.send_modify(|urgent| urgent.acknowledgements += 1);
        Self {
            urgent: Arc::clone(urgent),
            counts: Counts::Acknowledgement,
        }
    }

    /// Something urgent waits for what this member pressed before.
    fn awaits(urgent: &Arc<watch::Sender<Urgent>>, member: u64) -> Self {
        urgent.send_modify(|urgent| *urgent.members.entry(member).or_default() += 1);
        Self {
            urgent: Arc::clone(urgent),
            counts: Counts::Member(member),
        }
    }
}

impl Drop for Urgency {
    fn drop(&mut self) {
        self.urgent.send_modify(|urgent| {
            let member = match self.counts {
                Counts::Work => {
                    urgent.work -= 1;
                    return;
                }
                Counts::Acknowledgement => {
                    urgent.acknowledgements -= 1;
                    return;
                }
                Counts::Member(member) => member,
            };
            if let Some(count) = urgent.members.get_mut(&member) {
                *count -= 1;
                if *count == 0 {
                    urgent.members.remove(&member);
                }
            }
        });
    }
}

/// A timed-out press can finish before its predecessor. Keep each unfinished
/// press until it finishes, bounded by the two admission limits.
#[derive(Default)]
struct Pending {
    presses: Vec<Done>,
    /// It is not in the ordinary line, so that line does not keep the next one behind it.
    apart: bool,
}

/// Reception's side of the two lines. Dropping every clone ends the drain once both
/// are empty.
#[derive(Clone)]
pub(crate) struct RsvpLines {
    ordinary: mpsc::UnboundedSender<Accepted>,
    old: mpsc::UnboundedSender<Accepted>,
    urgent: Arc<watch::Sender<Urgent>>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    in_flight: Arc<AtomicUsize>,
    old_in_flight: Arc<AtomicUsize>,
    acks: Arc<AckTasks>,
    old_acks: Arc<tokio::sync::Mutex<()>>,
}

/// An admitted RSVP that is not acknowledged yet.
pub(crate) struct Press<F> {
    pub(crate) member: Option<u64>,
    /// From the session that a cold resume is about to leave.
    pub(crate) old: bool,
    /// Discord takes no acknowledgement after this.
    pub(crate) expires: Instant,
    /// Acknowledges the press when it is its turn.
    pub(crate) acknowledge: F,
}

impl RsvpLines {
    /// `None` at capacity. Old presses take no room from new ones.
    pub(crate) fn admit(&self, old: bool) -> Option<RsvpPermit> {
        RsvpPermit::try_acquire(if old {
            &self.old_in_flight
        } else {
            &self.in_flight
        })
    }

    pub(crate) fn unfinished(&self) -> usize {
        self.in_flight.load(Ordering::Acquire) + self.old_in_flight.load(Ordering::Acquire)
    }

    /// The receiver resolves once the RSVP is done. `None`: the drain has ended.
    pub(crate) fn accept<F, A>(
        &self,
        permit: RsvpPermit,
        press: Press<F>,
    ) -> Option<oneshot::Receiver<bool>>
    where
        F: FnOnce(Turn) -> A + Send + 'static,
        A: std::future::Future<Output = Result<PreparedRsvp, DiscordError>> + Send + 'static,
    {
        let Press {
            member,
            old,
            expires,
            acknowledge,
        } = press;
        if self.ordinary.is_closed() {
            return None;
        }
        let (completed, completion) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        let after = member.and_then(|member| {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            pending.retain(|_, entry| {
                entry
                    .presses
                    .retain(|done| done.clone().now_or_never().is_none());
                !entry.presses.is_empty()
            });
            let entry = pending.entry(member).or_default();
            let after =
                ((old || entry.apart) && !entry.presses.is_empty()).then(|| entry.presses.clone());
            entry.presses.push(finished.shared());
            entry.apart |= old;
            after
        });
        let accepted = move |acknowledgement, after, urgent| Accepted {
            acknowledgement,
            completed,
            member,
            after,
            _urgent: urgent,
            _done: done,
            _permit: permit,
        };
        // A send fails only if the drain ends meanwhile, and then the dropped sender says so.
        match (old, member, after) {
            (true, _, after) => {
                let turn = Turn::Old(OldTurn {
                    urgent: Arc::clone(&self.urgent),
                    way: GiveWay::new(self.urgent.subscribe(), member).acknowledging(),
                    queue: Arc::clone(&self.old_acks),
                    expires,
                });
                let acknowledgement = self.acks.spawn(acknowledge(turn))?;
                let _ = self.old.send(accepted(acknowledgement, after, None));
            }
            (false, _, None) | (false, None, _) => {
                let urgent = Urgency::work(&self.urgent);
                let acknowledgement = self.acks.spawn(acknowledge(Turn::Now))?;
                let _ = self
                    .ordinary
                    .send(accepted(acknowledgement, None, Some(urgent)));
            }
            // Acknowledged now, a crash could lose it although it has not begun.
            (false, Some(member), Some(after)) => {
                let lines = self.clone();
                let awaits = Urgency::awaits(&self.urgent, member);
                let accepted = {
                    let urgent = Arc::clone(&self.urgent);
                    move |acknowledgement| {
                        accepted(acknowledgement, None, Some(Urgency::work(&urgent)))
                    }
                };
                self.acks.spawn(async move {
                    let in_time = tokio::time::timeout_at(expires, wait_for(after))
                        .await
                        .is_ok();
                    let Some(acknowledgement) = lines.acks.spawn(async move {
                        if !in_time {
                            return Err(DiscordError::Timeout);
                        }
                        acknowledge(Turn::Late).await
                    }) else {
                        return;
                    };
                    let _ = lines.ordinary.send(accepted(acknowledgement));
                    drop(awaits);
                })?;
            }
        }
        Some(completion)
    }
}

/// Closing the registry and starting a callback share one lock. A waiter
/// released during shutdown cannot spawn a callback after cancellation.
pub(crate) struct AckTasks(Mutex<Option<Vec<AbortHandle>>>);

impl AckTasks {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Some(Vec::new()))))
    }

    pub(crate) fn spawn<F>(&self, future: F) -> Option<JoinHandle<F::Output>>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let mut registry = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let owned = registry.as_mut()?;
        owned.retain(|handle| !handle.is_finished());
        // Share Tokio task code across waiters and across acknowledgement paths.
        let task = tokio::spawn(future.boxed());
        owned.push(task.abort_handle());
        Some(task)
    }

    pub(crate) fn close(&self) {
        let owned = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(handles) = owned {
            for handle in handles {
                handle.abort();
            }
        }
    }
}

async fn wait_for(presses: Vec<Done>) {
    for press in presses {
        let _ = press.await;
    }
}

/// Completes one acknowledged command. Always reports `true` so the checkpoint
/// advances past it. Every acknowledgement failure — including an admission-
/// Blocked preparation exhaustion — warns and advances: holding the cursor
/// cannot recover the command (Discord's initial-callback window closes
/// before any restart could replay it), while failing the worker turns one
/// lost callback into a process-wide outage and restart loop. Do not replay
/// uncertain effects or log interaction tokens here.
async fn complete(runtime: Arc<InteractionRuntime>, accepted: Accepted, way: Option<GiveWay>) {
    if let Some(after) = accepted.after {
        wait_for(after).await;
    }
    let result = match accepted.acknowledgement.await {
        Ok(Ok(prepared)) => match way {
            Some(way) => runtime.complete_giving_way(prepared, way).await,
            None => runtime.complete(prepared).await,
        }
        .map(|_| ()),
        Ok(Err(error)) if error.is_admission_blocked() => {
            warn!("interaction acknowledgement blocked; advancing past lost callback");
            Ok(())
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err(DiscordError::Timeout),
    };
    if result.is_err() {
        // Do not replay uncertain effects or log interaction tokens.
        warn!("interaction response failed; not replaying command");
    }
    let _ = accepted.completed.send(true);
}

/// The old line, one after another. What an urgent press waits for goes ahead at once,
/// also if another one is stuck.
async fn drain_old(
    runtime: Arc<InteractionRuntime>,
    mut receiver: mpsc::UnboundedReceiver<Accepted>,
    mut urgent: watch::Receiver<Urgent>,
) {
    let way = urgent.clone();
    let start = |accepted: Accepted| -> BoxFuture<'static, ()> {
        let way = GiveWay::new(way.clone(), accepted.member);
        complete(Arc::clone(&runtime), accepted, Some(way)).boxed()
    };
    let mut open = true;
    let mut waiting = VecDeque::<Accepted>::new();
    let mut running = None;
    let mut ahead = FuturesUnordered::new();
    loop {
        let members = urgent.borrow_and_update().members.clone();
        let is_awaited = |accepted: &Accepted| {
            let member = accepted.member.as_ref();
            member.is_some_and(|member| members.contains_key(member))
        };
        while let Some(at) = waiting.iter().position(is_awaited) {
            ahead.extend(waiting.remove(at).map(start));
        }
        if running.is_none() {
            running = waiting.pop_front().map(start);
        }
        if !open && running.is_none() && ahead.is_empty() {
            return;
        }
        tokio::select! {
            next = receiver.recv(), if open => match next {
                Some(accepted) => waiting.push_back(accepted),
                None => open = false,
            },
            Some(()) = OptionFuture::from(running.as_mut()) => running = None,
            Some(()) = ahead.next() => {}
            Ok(()) = urgent.changed() => {}
        }
    }
}

/// Reception acknowledges at once; completion stays supervised even if the
/// funnel writer fails. [`RSVP_IN_FLIGHT_LIMIT`] bounds each line.
///
/// The returned acknowledgement scope tracks every spawned prepare task so
/// the bounded completion policy can cancel/join all owned drain/ack work on
/// timeout or shard cancellation. Aborting never replays uncertain effects.
pub(crate) fn start(
    runtime: Arc<InteractionRuntime>,
) -> (RsvpLines, JoinHandle<()>, Arc<AckTasks>) {
    let (ordinary, mut receiver) = mpsc::unbounded_channel();
    let (old, old_receiver) = mpsc::unbounded_channel();
    let urgent = Arc::new(watch::channel(Urgent::default()).0);
    let watched = urgent.subscribe();
    let task = tokio::spawn(
        async move {
            let ordinary = async {
                while let Some(accepted) = receiver.recv().await {
                    complete(Arc::clone(&runtime), accepted, None).await;
                }
            };
            tokio::join!(
                ordinary,
                drain_old(Arc::clone(&runtime), old_receiver, watched)
            );
        }
        .boxed(),
    );
    let acks = AckTasks::new();
    let lines = RsvpLines {
        ordinary,
        old,
        urgent,
        pending: Arc::default(),
        in_flight: Arc::default(),
        old_in_flight: Arc::default(),
        acks: Arc::clone(&acks),
        old_acks: Arc::default(),
    };
    (lines, task, acks)
}
