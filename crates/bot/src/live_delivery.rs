//! Bounded, ordered, best-effort delivery for normalized site deltas.

use std::{future::pending, time::Duration};
use tokio::{
    sync::mpsc::{self, error::TrySendError},
    time::{sleep, timeout_at, Instant},
};

const BUFFER: usize = 128;
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(500);
const RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_ATTEMPTS: usize = 3;
const MAX_AGE: Duration = Duration::from_secs(10);

struct Queued<T> {
    delta: T,
    expires_at: Instant,
}

/// The attempt's disposition. A terminal refusal is not retried.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Accepted,
    Retry,
    Rejected,
}

/// Gateway-side handle. Enqueue only normalized, size-bounded deltas, numbered
/// before submission so a dropped item is detectable as a gap at the site.
pub struct Sender<T>(mpsc::Sender<Queued<T>>);

/// Worker-side handle. One delta may be in flight outside the bounded buffer.
pub struct Receiver<T>(mpsc::Receiver<Queued<T>>);

pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    let (sender, receiver) = mpsc::channel(BUFFER);
    (Sender(sender), Receiver(receiver))
}

impl<T> Sender<T> {
    /// Never waits on the worker. Returns false if full or closed.
    pub fn offer(&self, delta: T) -> bool {
        match self.0.try_send(Queued {
            delta,
            expires_at: Instant::now() + MAX_AGE,
        }) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::debug!(msg = "live_delivery_failed", reason = "queue_full");
                false
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }
}

impl<T> Receiver<T> {
    /// Sends serially, keeping the same delta (and sequence) on retry.
    /// The caller owns the worker future and may cancel it on shutdown.
    pub async fn run(self, attempt: impl AsyncFnMut(&T) -> Delivery) {
        self.run_with_retirement(async |_| pending().await, attempt)
            .await;
    }

    pub(crate) async fn run_with_retirement(
        mut self,
        mut retired: impl AsyncFnMut(&T),
        mut attempt: impl AsyncFnMut(&T) -> Delivery,
    ) {
        while let Some(item) = self.0.recv().await {
            // A retired generation loses even when a retry delay or attempt
            // is ready on the same poll.
            tokio::select! {
                biased;
                () = retired(&item.delta) => {}
                () = deliver(&item, &mut attempt) => {}
            }
        }
    }
}

async fn deliver<T>(item: &Queued<T>, attempt: &mut impl AsyncFnMut(&T) -> Delivery) {
    for index in 0..MAX_ATTEMPTS {
        let now = Instant::now();
        if now >= item.expires_at {
            delivery_failed("expired");
            return;
        }
        let deadline = (now + ATTEMPT_TIMEOUT).min(item.expires_at);
        match timeout_at(deadline, attempt(&item.delta)).await {
            Ok(Delivery::Accepted) => return,
            Ok(Delivery::Rejected) => {
                delivery_failed("rejected");
                return;
            }
            Ok(Delivery::Retry) | Err(_) => {
                if index + 1 == MAX_ATTEMPTS {
                    delivery_failed("retry_exhausted");
                    return;
                }
                if Instant::now() + RETRY_DELAY >= item.expires_at {
                    delivery_failed("expired");
                    return;
                }
                sleep(RETRY_DELAY).await;
            }
        }
    }
}

fn delivery_failed(reason: &'static str) {
    tracing::warn!(msg = "live_delivery_failed", reason);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_drops_the_new_delta_without_reordering_the_rest() {
        let (sender, receiver) = channel();
        for seq in 1..=BUFFER {
            assert!(sender.offer(seq));
        }
        assert!(!sender.offer(BUFFER + 1));
        drop(sender);
        let mut received = Vec::new();
        receiver
            .run(async |&delta| {
                received.push(delta);
                Delivery::Accepted
            })
            .await;
        assert_eq!(received, (1..=BUFFER).collect::<Vec<_>>());
    }

    #[tokio::test(start_paused = true)]
    async fn expired_deltas_are_not_sent_and_closed_workers_refuse_offers() {
        let (sender, receiver) = channel();
        assert!(sender.offer(1));
        tokio::time::advance(MAX_AGE).await;
        assert!(sender.offer(2));
        let mut received = Vec::new();
        drop(sender);
        receiver
            .run(async |&seq| {
                received.push(seq);
                Delivery::Accepted
            })
            .await;
        assert_eq!(received, [2]);

        let (sender, receiver) = channel();
        drop(receiver);
        assert!(!sender.offer(3));
    }
}
