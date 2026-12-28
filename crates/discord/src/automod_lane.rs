//! How long one automod delivery waits for a busy send lane.
//!
//! The lane takes one Discord call at a time and refuses every other one before it is
//! sent, so automod can try a refused call again. It runs in the gateway worker, and the
//! events behind it wait as long as it does. So a delivery waits for at most [`LANE_WAIT`]
//! before it counts a message and as long again before it deletes it.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tokio::time::{sleep, Instant};

use crate::executor::{
    ActionExecutor, DiscordError, BLOCKED_RETRY_SLEEP_MS, MODERATION_TIMEOUT_MS,
    RECEIPT_ADMISSION_BUDGET_MS,
};

pub const LANE_WAIT: Duration = Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);

/// A delivery that has waited starts no delete after this age, and its reads end by then.
/// A delete takes up to 5 s and then gives the lane back, so it is over before the
/// worker's 12 s limit for one delivery. If that limit cut it, the lane would stay busy
/// for a minute.
pub const LAST_START: Duration = Duration::from_secs(6);

/// A lane whose holder died stays busy for a minute. After a wait in which no call got
/// through, nobody waits for this long, so that the events do not wait for that minute.
pub const STUCK_PAUSE: Duration = Duration::from_secs(10);

/// Until when the lane counts as stuck. The deliveries of one worker share it.
#[derive(Default)]
pub(crate) struct Stuck(Mutex<Option<Instant>>);

impl Stuck {
    fn until(&self) -> MutexGuard<'_, Option<Instant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One wait of one delivery. It starts with the first call that the lane refuses.
pub struct LaneWait<'a> {
    stuck: &'a Stuck,
    began: Instant,
    waited_before: bool,
    first_refusal: OnceLock<Instant>,
    refusals: AtomicU32,
    /// A call got through after the first refusal.
    got_through: AtomicBool,
}

impl<'a> LaneWait<'a> {
    pub(crate) fn new(stuck: &'a Stuck) -> Self {
        Self {
            stuck,
            began: Instant::now(),
            waited_before: false,
            first_refusal: OnceLock::new(),
            refusals: AtomicU32::new(0),
            got_through: AtomicBool::new(false),
        }
    }

    /// The wait of the same delivery for its delete.
    pub(crate) fn for_delete(&self) -> Self {
        Self {
            began: self.began,
            waited_before: self.has_waited(),
            ..Self::new(self.stuck)
        }
    }

    pub(crate) fn has_waited(&self) -> bool {
        self.waited_before || self.first_refusal.get().is_some()
    }

    /// How often the lane has refused a call. If this grows between two answers from
    /// Discord, the first one may be out of date.
    pub(crate) fn refusals(&self) -> u32 {
        self.refusals.load(Ordering::Relaxed)
    }

    /// A message is counted only if its delete can still wait as long as it may.
    pub(crate) fn may_count(&self) -> bool {
        !self.has_waited() || Instant::now() + LANE_WAIT <= self.began + LAST_START
    }

    /// When a read that starts now has to end.
    pub(crate) fn read_by(&self) -> Instant {
        if self.has_waited() {
            self.began + LAST_START
        } else {
            Instant::now() + Duration::from_millis(MODERATION_TIMEOUT_MS)
        }
    }

    /// For a change that must not begin after [`LAST_START`].
    pub(crate) fn limits(&self, executor: &ActionExecutor) -> ActionExecutor {
        if self.has_waited() {
            executor.starting_by(self.began + LAST_START)
        } else {
            executor.clone()
        }
    }

    /// Send `attempt` again for as long as the lane refuses it and the wait lasts.
    pub(crate) async fn call<T, F>(&self, attempt: impl Fn() -> F) -> Result<T, DiscordError>
    where
        F: Future<Output = Result<T, DiscordError>>,
    {
        loop {
            let result = attempt().await;
            if !self.tries_again(&result) {
                return result;
            }
            sleep(Duration::from_millis(BLOCKED_RETRY_SLEEP_MS)).await;
        }
    }

    /// Whether the lane refused this call and the wait is not over.
    pub(crate) fn tries_again<T>(&self, result: &Result<T, DiscordError>) -> bool {
        match result {
            Err(error) if error.is_admission_blocked() => {}
            Ok(_) | Err(DiscordError::Rejected(_) | DiscordError::RateLimited) => {
                let refused_before = self.first_refusal.get().is_some();
                self.got_through.store(refused_before, Ordering::Relaxed);
                *self.stuck.until() = None;
                return false;
            }
            Err(_) => return false,
        }
        self.refusals.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let mut stuck_until = self.stuck.until();
        if stuck_until.is_some_and(|until| now < until) {
            return false;
        }
        let end = *self.first_refusal.get_or_init(|| now) + LANE_WAIT;
        if now >= end && !self.got_through.load(Ordering::Relaxed) {
            *stuck_until = Some(now + STUCK_PAUSE);
        }
        now < end.min(self.began + LAST_START)
    }
}
