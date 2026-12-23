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

use tokio::time::{timeout, timeout_at, Instant};
use two_bot_core::send_admission::AdmissionError;

use crate::DiscordError;

#[derive(Debug, Default)]
pub(crate) struct LookupTurns {
    /// Held by a lookup while it has the lane, and then by each call that waited for it, in
    /// the order in which they came. The next lookup queues behind them.
    turn: tokio::sync::Mutex<()>,
    /// How many lookups have ended.
    ended: AtomicU64,
}

impl LookupTurns {
    /// One for all clients of this process that talk to the Discord API at `host`.
    pub(crate) fn at(host: &str) -> Arc<Self> {
        static HOSTS: LazyLock<Mutex<HashMap<String, Arc<LookupTurns>>>> =
            LazyLock::new(Mutex::default);
        let mut hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(hosts.entry(host.to_owned()).or_default())
    }

    /// One attempt of a lookup. It gets what the wait for its turn leaves of `limit`.
    pub(crate) async fn lookup<T, F>(
        &self,
        limit: Duration,
        attempt: impl FnOnce(Duration) -> F,
    ) -> Result<T, DiscordError>
    where
        F: Future<Output = Result<T, DiscordError>>,
    {
        let deadline = Instant::now() + limit;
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
    pub(crate) async fn call<T, F>(
        &self,
        wait: Duration,
        attempt: impl Fn() -> F,
    ) -> Result<T, DiscordError>
    where
        F: Future<Output = Result<T, DiscordError>>,
    {
        let ended = self.ended.load(Ordering::SeqCst);
        let sent = attempt().await;
        if !matches!(&sent, Err(error) if error.is_admission_blocked()) {
            return sent;
        }
        let lookup = self.turn.try_lock().is_err() || self.ended.load(Ordering::SeqCst) != ended;
        if !lookup {
            return sent;
        }
        match timeout(wait, self.turn.lock()).await {
            Ok(_turn) => attempt().await,
            Err(_) => sent,
        }
    }
}
