//! Turns on the send lane for the bot's lookups about its servers.
//!
//! The lane takes one call at a time and refuses a second one at once. The lookups run in
//! the background, and Discord may take seconds to answer one. A call that was refused
//! because of a lookup was never sent, so it waits for that lookup and is tried once more.
//! A reply to an interaction does not wait for the lookup: it can take the lane from it.
//! Whatever else holds the lane refuses a call as before.

use std::{
    collections::HashMap,
    future::Future,
    pin::pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex, PoisonError,
    },
    time::Duration,
};

use tokio::{
    sync::OwnedMutexGuard,
    time::{sleep, timeout, timeout_at, Instant},
};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendCompletion, SendCooldown,
};

use crate::{
    executor::{RawResponse, BLOCKED_RETRY_SLEEP_MS},
    DiscordError,
};

type Sent<T = bool> = Result<(RawResponse, T), DiscordError>;

/// Ends when it is dropped.
pub(crate) type Turn = OwnedMutexGuard<()>;

/// An answer that still has the lane has the turn too, until it gives the lane back.
struct InTurn(AdmissionPermit, Turn);

impl SendCompletion for InTurn {
    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async move {
            let Self(permit, _turn) = *self;
            permit.complete(cooldown).await
        })
    }
}

#[derive(Debug, Default)]
pub(crate) struct LookupTurns {
    /// Held by a lookup while it has the lane, and then by each call that waited for it, in
    /// the order in which they came. The next lookup queues behind them.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// How many lookups have ended.
    ended: AtomicU64,
    /// Each gateway startup call holds a read guard even between admission
    /// polls. A website job only probes the lock and never joins the queue.
    bootstrap: tokio::sync::RwLock<()>,
}

impl LookupTurns {
    /// One for all clients of this process that talk to the Discord API at `host`.
    pub(crate) fn at(host: &str) -> Arc<Self> {
        static HOSTS: LazyLock<Mutex<HashMap<String, Arc<LookupTurns>>>> =
            LazyLock::new(Mutex::default);
        let mut hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(hosts.entry(host.to_owned()).or_default())
    }

    pub(crate) async fn bootstrap(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.bootstrap.read().await
    }

    pub(crate) fn bootstrap_pending(&self) -> bool {
        self.bootstrap.try_write().is_err()
    }

    /// Wait up to `wait` for a turn. A call that may not wait once it is authorized takes it
    /// before that, and no lookup can come in between.
    pub(crate) async fn take(&self, wait: Duration) -> Option<Turn> {
        timeout(wait, Arc::clone(&self.turn).lock_owned())
            .await
            .ok()
    }

    /// One attempt of a lookup. It gets what the wait for its turn leaves until `deadline`.
    pub(crate) async fn lookup<T, F>(
        &self,
        deadline: Instant,
        attempt: impl FnOnce(Duration) -> F,
    ) -> Result<T, DiscordError>
    where
        F: Future<Output = Result<T, DiscordError>>,
    {
        let Ok(_turn) = timeout_at(deadline, self.turn.lock()).await else {
            return Err(DiscordError::Unavailable(
                AdmissionError::Blocked.to_string(),
            ));
        };
        let answer = attempt(deadline.saturating_duration_since(Instant::now())).await;
        self.ended.fetch_add(1, Ordering::SeqCst);
        answer
    }

    /// Any other call. If a lookup kept it from the lane, it waits up to `wait` for its turn.
    pub(crate) async fn call<F, T>(&self, wait: Duration, attempt: impl Fn() -> F) -> Sent<T>
    where
        F: Future<Output = Sent<T>>,
    {
        let ended = self.ended.load(Ordering::SeqCst);
        let sent = attempt().await;
        if !refused(&sent) || !self.lookup_since(ended) {
            return sent;
        }
        let Some(turn) = self.take(wait).await else {
            return sent;
        };
        in_turn(attempt().await, turn)
    }

    /// A reply to an interaction. It takes the lane from a lookup, so something else has
    /// refused it, often the reply to another member. It tries again for up to `wait`, and
    /// also queues for its turn so no waiting call cuts ahead of it when the lookup ends. If
    /// it is still refused once it holds the turn, the lookup has ended: it gives the turn
    /// back at once so later calls do not wait for it, and keeps trying without the turn for
    /// the rest of `wait`.
    pub(crate) async fn reply<F>(&self, wait: Duration, attempt: impl Fn() -> F) -> Sent
    where
        F: Future<Output = Sent>,
    {
        let pause = Duration::from_millis(BLOCKED_RETRY_SLEEP_MS);
        let ended = self.ended.load(Ordering::SeqCst);
        let mut sent = attempt().await;
        if !refused(&sent) || !self.lookup_since(ended) {
            return sent;
        }
        let end = Instant::now() + wait;
        let mut next = pin!(Arc::clone(&self.turn).lock_owned());
        let mut waiting = true;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return sent;
            }
            let step = pause.min(left);
            let turn = if waiting {
                let got = timeout(step, next.as_mut()).await.ok();
                if got.is_some() {
                    waiting = false;
                }
                got
            } else {
                sleep(step).await;
                None
            };
            if Instant::now() >= end {
                return sent;
            }
            sent = attempt().await;
            if !refused(&sent) {
                return match turn {
                    Some(turn) => in_turn(sent, turn),
                    None => sent,
                };
            }
        }
    }

    /// Whether a lookup runs, or has ended since `ended` was read.
    fn lookup_since(&self, ended: u64) -> bool {
        self.turn.try_lock().is_err() || self.ended.load(Ordering::SeqCst) != ended
    }
}

fn refused<T>(sent: &Sent<T>) -> bool {
    matches!(sent, Err(error) if error.is_admission_blocked())
}

/// Keep the turn until the answer has given the lane back.
fn in_turn<T>(mut sent: Sent<T>, turn: Turn) -> Sent<T> {
    if let Ok((response, _)) = &mut sent {
        let permit = response.completion.take();
        response.completion =
            permit.map(|permit| AdmissionPermit::new(Box::new(InTurn(permit, turn))));
    }
    sent
}
