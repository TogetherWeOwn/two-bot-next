//! Single policy and settlement surface for the shared Discord send lane.
//!
//! Waiting for a busy lane, its time limits, its poll cadence, its start-cutoff
//! fence, and the rule that only a provably pre-wire `AdmissionError::Blocked`
//! refusal may retry all live here. Callers pick a [`LanePolicy`] and classify
//! every mutation exchange with [`LaneVerdict`] so no caller can skip waiting
//! or drop a taken lane unsettled.

use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;
use two_bot_core::send_admission::IN_FLIGHT_LEASE_MS;

use crate::executor::DiscordError;

/// Admission-wait budget for receipt-callback, completion edit, and text-command
/// retries, ms. Leaves margin below Discord's three-second acknowledgement window.
pub const RECEIPT_ADMISSION_BUDGET_MS: u64 = 2_500;
/// Backoff between receipt-policy `Blocked` retries, ms.
pub const BLOCKED_RETRY_SLEEP_MS: u64 = 20;
/// Boot window, ms after an executor is built, in which startup reads and
/// command-registry publish wait out a held send lane.
pub const BOOT_WINDOW_MS: u64 = 120_000;
/// Admission-wait budget during the boot window, ms (just above the 60 s lease).
pub const BOOT_ADMISSION_BUDGET_MS: u64 = 65_000;
/// Backoff between boot-window and server-lookup `Blocked` retries, ms.
pub const BOOT_BLOCKED_RETRY_SLEEP_MS: u64 = 250;
/// How long a ticket opening waits for a busy send lane before giving up.
pub const TICKET_OPEN_LANE_WAIT: Duration = Duration::from_secs(6);
/// How long a ticket open rollback waits for a busy or abandoned lane (lease + 5 s).
pub const TICKET_UNDO_LANE_WAIT: Duration =
    Duration::from_millis(IN_FLIGHT_LEASE_MS as u64 + 5_000);
/// Backoff between ticket-policy `Blocked` retries.
pub const TICKET_LANE_POLL: Duration = Duration::from_millis(100);

/// Caller's classification of a received Discord HTTP response. The transport
/// uses this verdict to finish the send lane before returning control.
#[derive(Debug)]
pub enum LaneVerdict<T> {
    /// Confirmed effect (2xx with validated receipt, or completed read): release the lane.
    Sent(T),
    /// Definitive refusal (429 or documented no-effect 4xx): release the lane and
    /// install any 429 cooldown from the response.
    Refused(T),
    /// Uncertain outcome (5xx, invalid/missing receipt, unexpected status): keep the
    /// lane occupied until the lease expires or reconciliation runs.
    Unknown(T),
}

impl<T> LaneVerdict<T> {
    pub(crate) fn into_parts(self) -> (T, VerdictKind) {
        match self {
            Self::Sent(value) => (value, VerdictKind::Sent),
            Self::Refused(value) => (value, VerdictKind::Refused),
            Self::Unknown(value) => (value, VerdictKind::Unknown),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerdictKind {
    Sent,
    Refused,
    Unknown,
}

/// Result of a settled HTTP exchange returned only after the send lane has been
/// finished according to the caller's [`LaneVerdict`].
#[derive(Debug)]
pub struct SettledExchange<T> {
    pub value: T,
    pub global_rate_limited: bool,
    pub settlement_confirmed: bool,
}

/// How a Discord call behaves when the shared send lane is busy.
///
/// Only a pre-wire `AdmissionError::Blocked` refusal proves nothing left this
/// process and may be retried. Any timeout, transport error, 5xx, rate limit,
/// rejection, or unreadable receipt returns at once with no retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanePolicy {
    /// Fail immediately when another caller holds the send lane.
    FailFast,
    /// Wait up to [`RECEIPT_ADMISSION_BUDGET_MS`] (20 ms poll) for a busy lane
    /// before starting; once admitted, the attempt keeps its full wire timeout.
    Receipt,
    /// Wait until an explicit deadline (20 ms poll) for a busy lane before
    /// starting; an attempt admitted at or after the deadline gives the lane
    /// back unused without sending, while an attempt admitted in time keeps its
    /// full wire timeout.
    ReceiptUntil(Instant),
    /// Wait up to [`RECEIPT_ADMISSION_BUDGET_MS`] (20 ms poll) with waiting and
    /// wire I/O sharing that single budget.
    ReceiptBounded,
    /// Interaction callback bounded by a fresh [`RECEIPT_ADMISSION_BUDGET_MS`]
    /// budget, recovering an already-ready claim at cutoff.
    InteractionCallback,
    /// Interaction callback bounded by [`RECEIPT_ADMISSION_BUDGET_MS`] from the
    /// gateway receipt instant: limits when an attempt may start without
    /// cutting off an admitted callback on the wire.
    InteractionCallbackSince(Instant),
    /// Interaction callback bounded by an explicit absolute deadline, recovering
    /// an already-ready claim at cutoff.
    InteractionCallbackBefore(Instant),
    /// Ticket opening: wait up to [`TICKET_OPEN_LANE_WAIT`] (100 ms poll) to
    /// start; an attempt that gets the lane at or after the limit gives it back
    /// unused without sending, while an attempt admitted in time keeps its full
    /// wire timeout.
    TicketOpen,
    /// Ticket open-rollback cleanup: share one [`TICKET_UNDO_LANE_WAIT`]
    /// deadline (100 ms poll) across cleanup steps so a dead lane self-heals
    /// without stacking a fresh 65 s wait on each call.
    TicketUndoUntil(Instant),
    /// Boot window: within [`BOOT_WINDOW_MS`] of executor construction wait up
    /// to [`BOOT_ADMISSION_BUDGET_MS`] (250 ms poll); afterwards fail fast.
    BootWindow,
    /// Server-list lookup: wait up to one moderation timeout (250 ms poll)
    /// sharing that deadline with the lookup turn.
    ServerLookup,
    /// Ticket-opening start cutoff at an explicit instant for tests.
    #[cfg(any(test, feature = "test-support"))]
    TicketOpenBefore(Instant),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CallbackAdmission {
    RecoverReady,
    StopAtCutoff,
    StartBy(Instant),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum AttemptBudget {
    FullAttempt {
        start_by: Option<Instant>,
    },
    SharedDeadline {
        deadline: Instant,
        callback_admission: CallbackAdmission,
    },
    Boot {
        budget_deadline: Instant,
        attempt_timeout: Duration,
    },
}

impl LanePolicy {
    /// Shared open-rollback wait policy anchored at now plus [`TICKET_UNDO_LANE_WAIT`].
    #[must_use]
    pub fn ticket_undo() -> Self {
        Self::TicketUndoUntil(Instant::now() + TICKET_UNDO_LANE_WAIT)
    }

    pub(crate) async fn execute<T, F, Fut>(
        self,
        boot_until: Instant,
        moderation_timeout: Duration,
        mut attempt: F,
    ) -> Result<T, DiscordError>
    where
        F: FnMut(AttemptBudget) -> Fut,
        Fut: Future<Output = Result<T, DiscordError>>,
    {
        match self {
            Self::FailFast => attempt(AttemptBudget::FullAttempt { start_by: None }).await,
            Self::Receipt => {
                let deadline = Instant::now() + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
                retry_blocked_until(
                    deadline,
                    Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
                    |_| attempt(AttemptBudget::FullAttempt { start_by: None }),
                )
                .await
            }
            Self::ReceiptUntil(deadline) => {
                retry_blocked_until(
                    deadline,
                    Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
                    |_| {
                        attempt(AttemptBudget::FullAttempt {
                            start_by: Some(deadline),
                        })
                    },
                )
                .await
            }
            Self::ReceiptBounded => {
                let deadline = Instant::now() + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
                retry_blocked_until(
                    deadline,
                    Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
                    |remaining| {
                        let attempt_deadline = Instant::now() + remaining.min(moderation_timeout);
                        attempt(AttemptBudget::SharedDeadline {
                            deadline: attempt_deadline,
                            callback_admission: CallbackAdmission::RecoverReady,
                        })
                    },
                )
                .await
            }
            Self::InteractionCallback => {
                let deadline = Instant::now() + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
                retry_callback_until(
                    deadline,
                    moderation_timeout,
                    CallbackAdmission::RecoverReady,
                    attempt,
                )
                .await
            }
            Self::InteractionCallbackSince(received) => {
                let deadline = received + Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
                retry_blocked_until(
                    deadline,
                    Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
                    |_| {
                        attempt(AttemptBudget::FullAttempt {
                            start_by: Some(deadline),
                        })
                    },
                )
                .await
            }
            Self::InteractionCallbackBefore(deadline) => {
                retry_callback_until(
                    deadline,
                    moderation_timeout,
                    CallbackAdmission::RecoverReady,
                    attempt,
                )
                .await
            }
            Self::TicketOpen => {
                let deadline = Instant::now() + TICKET_OPEN_LANE_WAIT;
                retry_blocked_until(deadline, TICKET_LANE_POLL, |_| {
                    attempt(AttemptBudget::FullAttempt {
                        start_by: Some(deadline),
                    })
                })
                .await
            }
            #[cfg(any(test, feature = "test-support"))]
            Self::TicketOpenBefore(deadline) => {
                retry_blocked_until(deadline, TICKET_LANE_POLL, |_| {
                    attempt(AttemptBudget::FullAttempt {
                        start_by: Some(deadline),
                    })
                })
                .await
            }
            Self::TicketUndoUntil(deadline) => {
                if Instant::now() >= deadline {
                    return attempt(AttemptBudget::FullAttempt { start_by: None }).await;
                }
                retry_blocked_until(deadline, TICKET_LANE_POLL, |_| {
                    attempt(AttemptBudget::FullAttempt { start_by: None })
                })
                .await
            }
            Self::BootWindow => {
                if Instant::now() >= boot_until {
                    return attempt(AttemptBudget::Boot {
                        budget_deadline: Instant::now() + moderation_timeout,
                        attempt_timeout: moderation_timeout,
                    })
                    .await;
                }
                let blocked = std::sync::atomic::AtomicU32::new(0);
                let started = Instant::now();
                let deadline = started + Duration::from_millis(BOOT_ADMISSION_BUDGET_MS);
                let result = retry_blocked_until(
                    deadline,
                    Duration::from_millis(BOOT_BLOCKED_RETRY_SLEEP_MS),
                    |remaining| {
                        let pending = attempt(AttemptBudget::Boot {
                            budget_deadline: deadline,
                            attempt_timeout: remaining.min(moderation_timeout),
                        });
                        let blocked = &blocked;
                        async move {
                            let outcome = pending.await;
                            if matches!(&outcome, Err(error) if error.is_admission_blocked()) {
                                blocked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            outcome
                        }
                    },
                )
                .await;
                let attempts = blocked.load(std::sync::atomic::Ordering::Relaxed);
                if attempts > 0 {
                    tracing::warn!(
                        blocked_attempts = attempts,
                        waited_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        recovered = result.is_ok(),
                        "boot send admission was held; waited for the lane"
                    );
                }
                result
            }
            Self::ServerLookup => {
                let deadline = Instant::now() + moderation_timeout;
                retry_blocked_until(
                    deadline,
                    Duration::from_millis(BOOT_BLOCKED_RETRY_SLEEP_MS),
                    |_| {
                        attempt(AttemptBudget::SharedDeadline {
                            deadline,
                            callback_admission: CallbackAdmission::RecoverReady,
                        })
                    },
                )
                .await
            }
        }
    }
}

async fn retry_callback_until<T, F, Fut>(
    deadline: Instant,
    moderation_timeout: Duration,
    callback_admission: CallbackAdmission,
    mut attempt: F,
) -> Result<T, DiscordError>
where
    F: FnMut(AttemptBudget) -> Fut,
    Fut: Future<Output = Result<T, DiscordError>>,
{
    retry_blocked_until(
        deadline,
        Duration::from_millis(BLOCKED_RETRY_SLEEP_MS),
        |remaining| {
            let attempt_deadline = deadline.min(Instant::now() + remaining.min(moderation_timeout));
            attempt(AttemptBudget::SharedDeadline {
                deadline: attempt_deadline,
                callback_admission,
            })
        },
    )
    .await
}

pub(crate) async fn retry_blocked_until<T, F, Fut>(
    deadline: Instant,
    sleep: Duration,
    mut attempt: F,
) -> Result<T, DiscordError>
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = Result<T, DiscordError>>,
{
    let mut blocked: Option<DiscordError> = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(blocked.unwrap_or(DiscordError::Timeout));
        }
        match attempt(remaining).await {
            Ok(value) => return Ok(value),
            Err(error) if error.is_admission_blocked() => {
                blocked = Some(error);
                tokio::time::sleep_until(deadline.min(Instant::now() + sleep)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use two_bot_core::send_admission::AdmissionError;

    #[tokio::test(start_paused = true)]
    async fn no_attempt_begins_after_the_wait_deadline() {
        let attempts = Cell::new(0);
        let waiting =
            LanePolicy::TicketOpen.execute(Instant::now(), Duration::from_secs(5), |_| {
                attempts.set(attempts.get() + 1);
                std::future::ready(if attempts.get() == 1 {
                    Err(DiscordError::Unavailable(
                        AdmissionError::Blocked.to_string(),
                    ))
                } else {
                    Ok(())
                })
            });
        let (result, ()) = tokio::join!(waiting, tokio::time::advance(2 * TICKET_OPEN_LANE_WAIT));
        assert!(result.unwrap_err().is_admission_blocked());
        assert_eq!(attempts.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn non_blocked_errors_never_retry() {
        for error in [
            DiscordError::Timeout,
            DiscordError::RateLimited,
            DiscordError::Rejected("403".into()),
            DiscordError::Unavailable("500".into()),
        ] {
            let attempts = Cell::new(0);
            let result: Result<(), DiscordError> = LanePolicy::Receipt
                .execute(Instant::now(), Duration::from_secs(5), |_| {
                    attempts.set(attempts.get() + 1);
                    std::future::ready(Err(error.clone()))
                })
                .await;
            assert_eq!(result.unwrap_err(), error);
            assert_eq!(attempts.get(), 1, "unknown or definitive error retried");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ticket_undo_until_shares_one_deadline_across_calls() {
        let policy = LanePolicy::TicketUndoUntil(Instant::now() + Duration::from_millis(250));
        let first_attempts = Cell::new(0);
        let first: Result<(), DiscordError> = policy
            .execute(Instant::now(), Duration::from_secs(5), |_| {
                first_attempts.set(first_attempts.get() + 1);
                std::future::ready(if first_attempts.get() < 3 {
                    Err(DiscordError::Unavailable(
                        AdmissionError::Blocked.to_string(),
                    ))
                } else {
                    Ok(())
                })
            })
            .await;
        assert!(first.is_ok());

        // Exhaust the shared deadline; a second cleanup step gets one fail-fast
        // try with zero additional busy-lane wait retries.
        tokio::time::advance(Duration::from_millis(100)).await;
        let second_attempts = Cell::new(0);
        let second: Result<(), DiscordError> = policy
            .execute(Instant::now(), Duration::from_secs(5), |_| {
                second_attempts.set(second_attempts.get() + 1);
                std::future::ready(Err(DiscordError::Unavailable(
                    AdmissionError::Blocked.to_string(),
                )))
            })
            .await;
        assert!(second.unwrap_err().is_admission_blocked());
        assert_eq!(second_attempts.get(), 1);
    }
}
