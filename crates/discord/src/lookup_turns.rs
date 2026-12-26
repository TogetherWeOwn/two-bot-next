//! Turns on the send lane for the bot's lookups about its servers.
//!
//! The lane takes one call at a time and refuses a second one at once. The lookups run in
//! the background, and Discord may take seconds to answer one. A call that was refused
//! because of a lookup was never sent, so it waits for that lookup and is tried once more.
//! Whatever else holds the lane refuses a call as before.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex, PoisonError,
    },
    time::Duration,
};

use tokio::{
    sync::OwnedMutexGuard,
    time::{timeout, timeout_at, Instant},
};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendCompletion, SendCooldown,
};

use crate::{executor::RawResponse, DiscordError};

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
    /// How many calls have waited for a turn or for a rate limit.
    waited: AtomicU64,
    /// How many tries of any call the lane has refused.
    refused: AtomicU64,
}

impl LookupTurns {
    /// One for all clients of this process that talk to the Discord API at `host`.
    pub(crate) fn at(host: &str) -> Arc<Self> {
        static HOSTS: LazyLock<Mutex<HashMap<String, Arc<LookupTurns>>>> =
            LazyLock::new(Mutex::default);
        let mut hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(hosts.entry(host.to_owned()).or_default())
    }

    pub(crate) fn ended(&self) -> u64 {
        self.ended.load(Ordering::SeqCst)
    }

    pub(crate) fn waited(&self) -> u64 {
        self.waited.load(Ordering::SeqCst)
    }

    pub(crate) fn count_wait(&self) {
        self.waited.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn refused(&self) -> u64 {
        self.refused.load(Ordering::SeqCst)
    }

    pub(crate) fn count_refusal(&self) {
        self.refused.fetch_add(1, Ordering::SeqCst);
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
    pub(crate) async fn call<F>(
        &self,
        wait: Duration,
        attempt: impl Fn() -> F,
    ) -> Result<(RawResponse, bool), DiscordError>
    where
        F: Future<Output = Result<(RawResponse, bool), DiscordError>>,
    {
        let (mut sent, turn) = self.after_lookup(wait, attempt).await;
        if let (Ok((response, _)), Some(turn)) = (&mut sent, turn) {
            let permit = response.completion.take();
            response.completion =
                permit.map(|permit| AdmissionPermit::new(Box::new(InTurn(permit, turn))));
        }
        sent
    }

    pub(crate) async fn admit<F>(
        &self,
        wait: Duration,
        attempt: impl Fn() -> F,
    ) -> Result<Option<AdmissionPermit>, DiscordError>
    where
        F: Future<Output = Result<Option<AdmissionPermit>, DiscordError>>,
    {
        let (permit, turn) = self.after_lookup(wait, attempt).await;
        Ok(match (permit?, turn) {
            (Some(permit), Some(turn)) => {
                Some(AdmissionPermit::new(Box::new(InTurn(permit, turn))))
            }
            (permit, _) => permit,
        })
    }

    async fn after_lookup<T, F>(
        &self,
        wait: Duration,
        attempt: impl Fn() -> F,
    ) -> (Result<T, DiscordError>, Option<Turn>)
    where
        F: Future<Output = Result<T, DiscordError>>,
    {
        let ended = self.ended.load(Ordering::SeqCst);
        let sent = attempt().await;
        if !matches!(&sent, Err(error) if error.is_admission_blocked()) {
            return (sent, None);
        }
        let lookup = self.turn.try_lock().is_err() || self.ended.load(Ordering::SeqCst) != ended;
        if !lookup {
            return (sent, None);
        }
        let Some(turn) = self.take(wait).await else {
            return (sent, None);
        };
        self.count_wait();
        (attempt().await, Some(turn))
    }
}
