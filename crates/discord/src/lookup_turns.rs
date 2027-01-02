//! Turns on the send lane for the bot's lookups about its servers.
//!
//! The lane takes one call at a time and refuses a second one at once. The lookups run in
//! the background, and Discord may take seconds to answer one. A call that was refused
//! because of a lookup was never sent, so it waits for that lookup and is tried again
//! (continuing to wait while an overtaking interaction reply from this process clears
//! within its deadline). A reply to an interaction does not wait for the lookup: it can
//! take the lane from it. Whatever else holds the lane refuses a call as before.

use std::{
    collections::HashMap,
    future::Future,
    pin::pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, LazyLock, Mutex, PoisonError,
    },
    time::Duration,
};

use tokio::{
    sync::{Notify, OwnedMutexGuard},
    time::{sleep, timeout, timeout_at, Instant},
};
use two_bot_core::send_admission::AdmissionError;

use crate::{lane::BLOCKED_RETRY_SLEEP_MS, DiscordError};

/// Ends when it is dropped.
pub(crate) type Turn = OwnedMutexGuard<()>;

#[derive(Debug, Default)]
pub(crate) struct LookupTurns {
    /// Held by a lookup while it has the lane, and then by each call that waited for it, in
    /// the order in which they came. The next lookup queues behind them.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// How many lookups have ended.
    ended: AtomicU64,
    /// Interaction reply attempts from this process currently running.
    active_replies: AtomicUsize,
    /// How many interaction reply attempts have finished.
    replies_ended: AtomicU64,
    /// Woken when `active_replies` drops to zero.
    reply_done: Notify,
    /// Each gateway startup call holds a read guard even between admission
    /// polls. A website job only probes the lock and never joins the queue.
    bootstrap: tokio::sync::RwLock<()>,
}

/// Counts one in-flight interaction reply attempt for its exact duration.
struct ActiveReply<'a> {
    turns: &'a LookupTurns,
    count_end: bool,
}

impl<'a> ActiveReply<'a> {
    fn start(turns: &'a LookupTurns) -> Self {
        turns.active_replies.fetch_add(1, Ordering::SeqCst);
        Self {
            turns,
            count_end: true,
        }
    }

    /// Skip bumping `replies_ended` for confirmed pre-wire refusals so a
    /// retrying reply under a 429/foreign hold cannot spin waiting callers.
    fn finish_refused(mut self) {
        self.count_end = false;
    }
}

impl Drop for ActiveReply<'_> {
    fn drop(&mut self) {
        if self.count_end {
            self.turns.replies_ended.fetch_add(1, Ordering::SeqCst);
        }
        if self.turns.active_replies.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.turns.reply_done.notify_waiters();
        }
    }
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
    /// If an interaction reply from this process is still using the lane when the lookup ends,
    /// it waits for active replies to finish and retries pre-wire refusals within `wait`.
    /// Because settlement runs inside `attempt`, holding `_turn` across `attempt` keeps the
    /// turn until the send lane has been given back.
    pub(crate) async fn call<T, F>(
        &self,
        wait: Duration,
        mut attempt: impl FnMut() -> F,
    ) -> Result<T, DiscordError>
    where
        F: Future<Output = Result<T, DiscordError>>,
    {
        let ended = self.ended.load(Ordering::SeqCst);
        let mut sent = attempt().await;
        if !refused(&sent) || !self.lookup_since(ended) {
            return sent;
        }
        let end = Instant::now() + wait;
        let Ok(_turn) = timeout_at(end, Arc::clone(&self.turn).lock_owned()).await else {
            return sent;
        };
        loop {
            let replies_ended = self.replies_ended.load(Ordering::SeqCst);
            sent = attempt().await;
            if !refused(&sent) || !self.reply_since(replies_ended) {
                return sent;
            }
            if !self.wait_for_active_replies(end).await {
                return sent;
            }
        }
    }

    /// A reply to an interaction. It takes the lane from a lookup, so something else has
    /// refused it, often the reply to another member. It tries again for up to `wait`, and
    /// also queues for its turn so no waiting call cuts ahead of it when the lookup ends. If
    /// it is still refused once it holds the turn, the lookup has ended: it gives the turn
    /// back at once so later calls do not wait for it, and keeps trying without the turn for
    /// the rest of `wait`. Because settlement runs inside `attempt`, holding `turn` across
    /// `attempt` keeps the turn until the send lane has been given back.
    pub(crate) async fn reply<T, F>(
        &self,
        wait: Duration,
        mut attempt: impl FnMut() -> F,
    ) -> Result<T, DiscordError>
    where
        F: Future<Output = Result<T, DiscordError>>,
    {
        let pause = Duration::from_millis(BLOCKED_RETRY_SLEEP_MS);
        let ended = self.ended.load(Ordering::SeqCst);
        let mut sent = {
            let active = ActiveReply::start(self);
            let sent = attempt().await;
            if refused(&sent) {
                active.finish_refused();
            }
            sent
        };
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
            sent = {
                let active = ActiveReply::start(self);
                let sent = attempt().await;
                if refused(&sent) {
                    active.finish_refused();
                }
                sent
            };
            if !refused(&sent) {
                return sent;
            }
            drop(turn);
        }
    }

    /// Whether a lookup runs, or has ended since `ended` was read.
    fn lookup_since(&self, ended: u64) -> bool {
        self.turn.try_lock().is_err() || self.ended.load(Ordering::SeqCst) != ended
    }

    /// Whether an interaction reply attempt is running, or finished since `ended` was read.
    fn reply_since(&self, ended: u64) -> bool {
        self.active_replies.load(Ordering::SeqCst) > 0
            || self.replies_ended.load(Ordering::SeqCst) != ended
    }

    /// Wait until no interaction reply attempt is running or `end` passes.
    async fn wait_for_active_replies(&self, end: Instant) -> bool {
        let mut notified = pin!(self.reply_done.notified());
        notified.as_mut().enable();
        if self.active_replies.load(Ordering::SeqCst) == 0 {
            return Instant::now() < end;
        }
        timeout_at(end, notified).await.is_ok() && Instant::now() < end
    }
}

fn refused<T>(sent: &Result<T, DiscordError>) -> bool {
    matches!(sent, Err(error) if error.is_admission_blocked())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::*;

    fn blocked() -> DiscordError {
        DiscordError::Unavailable(AdmissionError::Blocked.to_string())
    }

    #[tokio::test]
    async fn waiting_calls_send_once_when_reply_finishes_early() {
        let turns = Arc::new(LookupTurns::default());
        let lane_busy = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicUsize::new(0));

        let lookup = {
            let turns = Arc::clone(&turns);
            let lane_busy = Arc::clone(&lane_busy);
            tokio::spawn(async move {
                turns
                    .lookup(Instant::now() + Duration::from_secs(2), |_| async {
                        lane_busy.store(true, Ordering::SeqCst);
                        sleep(Duration::from_millis(200)).await;
                        lane_busy.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            })
        };
        while !lane_busy.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let turns = Arc::clone(&turns);
            let lane_busy = Arc::clone(&lane_busy);
            let sent = Arc::clone(&sent);
            tokio::spawn(async move {
                turns
                    .call(Duration::from_secs(2), || {
                        let lane_busy = Arc::clone(&lane_busy);
                        let sent = Arc::clone(&sent);
                        async move {
                            if lane_busy.load(Ordering::SeqCst) {
                                return Err(blocked());
                            }
                            sent.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            })
        };
        sleep(Duration::from_millis(20)).await;

        let reply = turns
            .reply(Duration::from_secs(1), || async {
                sleep(Duration::from_millis(40)).await;
                Ok(())
            })
            .await;
        assert_eq!(reply, Ok(()));
        assert_eq!(lookup.await.unwrap(), Ok(()));
        assert_eq!(waiter.await.unwrap(), Ok(()));
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn waiting_calls_send_once_when_reply_overlaps_lookup_end() {
        let turns = Arc::new(LookupTurns::default());
        let lookup_running = Arc::new(AtomicBool::new(false));
        let reply_holding = Arc::new(AtomicBool::new(false));
        let reply_started = Arc::new(Notify::new());
        let sent = Arc::new(AtomicUsize::new(0));

        let lookup = {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            tokio::spawn(async move {
                turns
                    .lookup(Instant::now() + Duration::from_secs(2), |_| async {
                        lookup_running.store(true, Ordering::SeqCst);
                        sleep(Duration::from_millis(120)).await;
                        lookup_running.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            })
        };
        while !lookup_running.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        let mut waiters = Vec::new();
        for _ in 0..3 {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            let reply_holding = Arc::clone(&reply_holding);
            let sent = Arc::clone(&sent);
            waiters.push(tokio::spawn(async move {
                turns
                    .call(Duration::from_secs(2), || {
                        let lookup_running = Arc::clone(&lookup_running);
                        let reply_holding = Arc::clone(&reply_holding);
                        let sent = Arc::clone(&sent);
                        async move {
                            if lookup_running.load(Ordering::SeqCst)
                                || reply_holding.load(Ordering::SeqCst)
                            {
                                return Err(blocked());
                            }
                            sent.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            }));
        }
        sleep(Duration::from_millis(20)).await;

        let reply = {
            let turns = Arc::clone(&turns);
            let reply_holding = Arc::clone(&reply_holding);
            let reply_started = Arc::clone(&reply_started);
            tokio::spawn(async move {
                turns
                    .reply(Duration::from_secs(1), || {
                        let reply_holding = Arc::clone(&reply_holding);
                        let reply_started = Arc::clone(&reply_started);
                        async move {
                            reply_holding.store(true, Ordering::SeqCst);
                            reply_started.notify_one();
                            sleep(Duration::from_millis(220)).await;
                            reply_holding.store(false, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            })
        };
        reply_started.notified().await;

        assert_eq!(lookup.await.unwrap(), Ok(()));
        assert_eq!(reply.await.unwrap(), Ok(()));
        for waiter in waiters {
            assert_eq!(waiter.await.unwrap(), Ok(()));
        }
        assert_eq!(sent.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn waiting_call_retries_when_reply_finishes_during_attempt() {
        let turns = Arc::new(LookupTurns::default());
        let lookup_running = Arc::new(AtomicBool::new(false));
        let reply_holding = Arc::new(AtomicBool::new(false));
        let reply_release = Arc::new(Notify::new());
        let retry_entered = Arc::new(Notify::new());
        let retry_resume = Arc::new(Notify::new());
        let sent = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));

        let lookup = {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            tokio::spawn(async move {
                turns
                    .lookup(Instant::now() + Duration::from_secs(2), |_| async {
                        lookup_running.store(true, Ordering::SeqCst);
                        sleep(Duration::from_millis(80)).await;
                        lookup_running.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            })
        };
        while !lookup_running.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        let reply = {
            let turns = Arc::clone(&turns);
            let reply_holding = Arc::clone(&reply_holding);
            let reply_release = Arc::clone(&reply_release);
            tokio::spawn(async move {
                turns
                    .reply(Duration::from_secs(1), || {
                        let reply_holding = Arc::clone(&reply_holding);
                        let reply_release = Arc::clone(&reply_release);
                        async move {
                            reply_holding.store(true, Ordering::SeqCst);
                            reply_release.notified().await;
                            reply_holding.store(false, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            })
        };
        while !reply_holding.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            let reply_holding = Arc::clone(&reply_holding);
            let retry_entered = Arc::clone(&retry_entered);
            let retry_resume = Arc::clone(&retry_resume);
            let sent = Arc::clone(&sent);
            let attempts = Arc::clone(&attempts);
            tokio::spawn(async move {
                turns
                    .call(Duration::from_secs(2), || {
                        let lookup_running = Arc::clone(&lookup_running);
                        let reply_holding = Arc::clone(&reply_holding);
                        let retry_entered = Arc::clone(&retry_entered);
                        let retry_resume = Arc::clone(&retry_resume);
                        let sent = Arc::clone(&sent);
                        let attempts = Arc::clone(&attempts);
                        async move {
                            let n = attempts.fetch_add(1, Ordering::SeqCst);
                            if n == 1 {
                                let was_busy = reply_holding.load(Ordering::SeqCst);
                                retry_entered.notify_one();
                                retry_resume.notified().await;
                                if was_busy {
                                    return Err(blocked());
                                }
                            }
                            if lookup_running.load(Ordering::SeqCst)
                                || reply_holding.load(Ordering::SeqCst)
                            {
                                return Err(blocked());
                            }
                            sent.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            })
        };

        let entered = retry_entered.notified();
        tokio::pin!(entered);
        entered.as_mut().enable();
        assert_eq!(lookup.await.unwrap(), Ok(()));
        entered.await;
        reply_release.notify_one();
        assert_eq!(reply.await.unwrap(), Ok(()));
        retry_resume.notify_one();

        assert_eq!(waiter.await.unwrap(), Ok(()));
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn waiting_calls_handle_concurrent_replies_overlapping_lookup_end() {
        let turns = Arc::new(LookupTurns::default());
        let lookup_running = Arc::new(AtomicBool::new(false));
        let lane_owner = Arc::new(AtomicUsize::new(0));
        let msg_sent = Arc::new(AtomicUsize::new(0));
        let reply_sent = Arc::new(AtomicUsize::new(0));

        let lookup = {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            tokio::spawn(async move {
                turns
                    .lookup(Instant::now() + Duration::from_secs(2), |_| async {
                        lookup_running.store(true, Ordering::SeqCst);
                        sleep(Duration::from_millis(120)).await;
                        lookup_running.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            })
        };
        while !lookup_running.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        let mut waiters = Vec::new();
        for _ in 0..3 {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            let lane_owner = Arc::clone(&lane_owner);
            let msg_sent = Arc::clone(&msg_sent);
            waiters.push(tokio::spawn(async move {
                turns
                    .call(Duration::from_secs(3), || {
                        let lookup_running = Arc::clone(&lookup_running);
                        let lane_owner = Arc::clone(&lane_owner);
                        let msg_sent = Arc::clone(&msg_sent);
                        async move {
                            if lookup_running.load(Ordering::SeqCst)
                                || lane_owner
                                    .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                                    .is_err()
                            {
                                return Err(blocked());
                            }
                            sleep(Duration::from_millis(10)).await;
                            msg_sent.fetch_add(1, Ordering::SeqCst);
                            lane_owner.store(0, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            }));
        }
        sleep(Duration::from_millis(20)).await;

        let mut replies = Vec::new();
        for _ in 0..5 {
            let turns = Arc::clone(&turns);
            let lane_owner = Arc::clone(&lane_owner);
            let reply_sent = Arc::clone(&reply_sent);
            replies.push(tokio::spawn(async move {
                turns
                    .reply(Duration::from_secs(3), || {
                        let lane_owner = Arc::clone(&lane_owner);
                        let reply_sent = Arc::clone(&reply_sent);
                        async move {
                            if lane_owner
                                .compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst)
                                .is_err()
                            {
                                return Err(blocked());
                            }
                            sleep(Duration::from_millis(45)).await;
                            reply_sent.fetch_add(1, Ordering::SeqCst);
                            lane_owner.store(0, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            }));
        }

        assert_eq!(lookup.await.unwrap(), Ok(()));
        for reply in replies {
            assert_eq!(reply.await.unwrap(), Ok(()));
        }
        for waiter in waiters {
            assert_eq!(waiter.await.unwrap(), Ok(()));
        }
        assert_eq!(reply_sent.load(Ordering::SeqCst), 5);
        assert_eq!(msg_sent.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn waiting_call_stops_on_cancelled_reply_or_rate_limit_and_on_expiry() {
        for case in ["cancelled", "rate_limit", "expiry"] {
            let turns = Arc::new(LookupTurns::default());
            let lookup_running = Arc::new(AtomicBool::new(false));
            let lane_held = Arc::new(AtomicBool::new(false));
            let reply_started = Arc::new(Notify::new());
            let sent = Arc::new(AtomicUsize::new(0));
            let wait = if case == "expiry" {
                Duration::from_millis(120)
            } else {
                Duration::from_secs(5)
            };

            let lookup = {
                let turns = Arc::clone(&turns);
                let lookup_running = Arc::clone(&lookup_running);
                tokio::spawn(async move {
                    turns
                        .lookup(Instant::now() + Duration::from_secs(2), |_| async {
                            lookup_running.store(true, Ordering::SeqCst);
                            sleep(Duration::from_millis(60)).await;
                            lookup_running.store(false, Ordering::SeqCst);
                            Ok(())
                        })
                        .await
                })
            };
            while !lookup_running.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }

            let reply = {
                let turns = Arc::clone(&turns);
                let lane_held = Arc::clone(&lane_held);
                let reply_started = Arc::clone(&reply_started);
                tokio::spawn(async move {
                    turns
                        .reply(Duration::from_secs(5), || {
                            let lane_held = Arc::clone(&lane_held);
                            let reply_started = Arc::clone(&reply_started);
                            async move {
                                lane_held.store(true, Ordering::SeqCst);
                                reply_started.notify_one();
                                if case == "rate_limit" {
                                    sleep(Duration::from_millis(100)).await;
                                    // Lane remains blocked by the saved cooldown.
                                    Ok(())
                                } else {
                                    sleep(Duration::from_secs(5)).await;
                                    lane_held.store(false, Ordering::SeqCst);
                                    Ok(())
                                }
                            }
                        })
                        .await
                })
            };
            reply_started.notified().await;

            let waiter_started = Instant::now();
            let waiter = {
                let turns = Arc::clone(&turns);
                let lookup_running = Arc::clone(&lookup_running);
                let lane_held = Arc::clone(&lane_held);
                let sent = Arc::clone(&sent);
                tokio::spawn(async move {
                    turns
                        .call(wait, || {
                            let lookup_running = Arc::clone(&lookup_running);
                            let lane_held = Arc::clone(&lane_held);
                            let sent = Arc::clone(&sent);
                            async move {
                                if lookup_running.load(Ordering::SeqCst)
                                    || lane_held.load(Ordering::SeqCst)
                                {
                                    return Err(blocked());
                                }
                                sent.fetch_add(1, Ordering::SeqCst);
                                Ok(())
                            }
                        })
                        .await
                })
            };

            assert_eq!(lookup.await.unwrap(), Ok(()));
            let mut reply = Some(reply);
            if case == "cancelled" {
                sleep(Duration::from_millis(30)).await;
                if let Some(reply) = reply.take() {
                    reply.abort();
                    let _ = reply.await;
                }
            }
            let result = waiter.await.unwrap();
            let elapsed = waiter_started.elapsed();
            assert!(
                matches!(&result, Err(e) if e.is_admission_blocked()),
                "{case}: {result:?}"
            );
            assert!(elapsed < Duration::from_secs(1), "{case}: took {elapsed:?}");
            assert_eq!(sent.load(Ordering::SeqCst), 0, "{case}");
            if let Some(reply) = reply.take() {
                reply.abort();
                let _ = reply.await;
            }
        }
    }

    #[tokio::test]
    async fn waiting_call_never_retries_uncertain_outcome_or_blocks_late_caller() {
        let turns = Arc::new(LookupTurns::default());
        let lookup_running = Arc::new(AtomicBool::new(false));
        let reply_holding = Arc::new(AtomicBool::new(false));
        let reply_started = Arc::new(Notify::new());
        let attempts = Arc::new(AtomicUsize::new(0));

        let lookup = {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            tokio::spawn(async move {
                turns
                    .lookup(Instant::now() + Duration::from_secs(2), |_| async {
                        lookup_running.store(true, Ordering::SeqCst);
                        sleep(Duration::from_millis(60)).await;
                        lookup_running.store(false, Ordering::SeqCst);
                        Ok(())
                    })
                    .await
            })
        };
        while !lookup_running.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let turns = Arc::clone(&turns);
            let lookup_running = Arc::clone(&lookup_running);
            let attempts = Arc::clone(&attempts);
            tokio::spawn(async move {
                turns
                    .call(Duration::from_secs(2), || {
                        let lookup_running = Arc::clone(&lookup_running);
                        let attempts = Arc::clone(&attempts);
                        async move {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            if lookup_running.load(Ordering::SeqCst) {
                                return Err(blocked());
                            }
                            Err::<(), _>(DiscordError::Timeout)
                        }
                    })
                    .await
            })
        };
        sleep(Duration::from_millis(10)).await;

        let reply = {
            let turns = Arc::clone(&turns);
            let reply_holding = Arc::clone(&reply_holding);
            let reply_started = Arc::clone(&reply_started);
            tokio::spawn(async move {
                turns
                    .reply(Duration::from_secs(2), || {
                        let reply_holding = Arc::clone(&reply_holding);
                        let reply_started = Arc::clone(&reply_started);
                        async move {
                            reply_holding.store(true, Ordering::SeqCst);
                            reply_started.notify_one();
                            sleep(Duration::from_millis(250)).await;
                            reply_holding.store(false, Ordering::SeqCst);
                            Ok(())
                        }
                    })
                    .await
            })
        };
        reply_started.notified().await;

        assert_eq!(lookup.await.unwrap(), Ok(()));
        assert_eq!(waiter.await.unwrap(), Err(DiscordError::Timeout));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // A call arriving after the lookup ended is refused at once during the reply.
        let began = Instant::now();
        let late = turns
            .call(Duration::from_secs(2), || {
                let reply_holding = Arc::clone(&reply_holding);
                async move {
                    if reply_holding.load(Ordering::SeqCst) {
                        return Err(blocked());
                    }
                    Ok(())
                }
            })
            .await;
        assert!(matches!(late, Err(e) if e.is_admission_blocked()));
        assert!(began.elapsed() < Duration::from_millis(100));
        assert_eq!(reply.await.unwrap(), Ok(()));
    }
}
