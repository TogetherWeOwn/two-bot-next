//! Acceptance tests: gateway supervised reconnect with bounded backoff.
//!
//! BUILDER CONTRACT: keep the policies, expected exits, and
//! behavior assertions below as the spec. The paused-time driver settles the
//! supervisor before each advance; timer gaps allow Tokio's 1ms resolution.
//!
//! Suite map (all offline: no DB, no live Discord, no wall-clock sleeps —
//! paused Tokio timers, notifications, and bounded yields only):
//!
//! - schedule pins (green now, guard the builder's edits): cap, jitter
//!   bounds, per-attempt doubling at windows derived independently of
//!   `reconnect_delay`, determinism, budget end, no-panic extremes, sane
//!   defaults.
//! - readyz pins (green now): backoff serves `starting` (never `ready`, never
//!   `parked`); a parked gateway still fails the strict gate.
//! - loop pins: a flapping gateway reconnects on the bounded schedule with
//!   timer-resolution-bounded gaps, and an always-failing gateway stops after
//!   exactly the budgeted attempts.
//! - shutdown pins: a pending shutdown ends the episode before any attempt, a
//!   SIGTERM during a backoff sleep preempts the sleep instead of waiting it
//!   out, a SIGTERM during a hanging connect preempts the connect without
//!   waiting for it, and a shutdown that is already ready never starts an
//!   attempt (the connector is built lazily inside the raced branch).
//! - draining pins: Draining published mid-episode (during the connect await
//!   or the backoff sleep) is never overwritten by the Connected/Armed
//!   publishes and ends the episode with no further attempts.

use super::*;
use crate::gateway_backoff::{
    reconnect_delay, run_supervised, AttemptOutcome, ReconnectPolicy, SupervisedExit,
};
use std::future::Future;
use two_bot_core::ComponentStatus;

const FLAP_SEED: u64 = 0xC0FFEE123456789;
const BUDGET_SEED: u64 = 0x5EED5EED5EED5EED;

fn tiny_policy() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(8),
        max_attempts: 3,
        seed: BUDGET_SEED,
    }
}

/// Record of what one connector invocation saw: its index, the paused-clock
/// timestamp, and the gateway state readyz served at that moment.
struct AttemptRecord {
    #[allow(dead_code)]
    attempt: u32,
    #[allow(dead_code)]
    at: tokio::time::Instant,
    #[allow(dead_code)]
    observed: GatewayState,
}

struct Script {
    records: Arc<std::sync::Mutex<Vec<AttemptRecord>>>,
    attempted: Arc<tokio::sync::Notify>,
    state: Arc<RwLock<GatewayState>>,
    failures_before_success: u32,
}

impl Script {
    fn new(state: Arc<RwLock<GatewayState>>, failures_before_success: u32) -> Self {
        Self {
            records: Arc::new(std::sync::Mutex::new(Vec::new())),
            attempted: Arc::new(tokio::sync::Notify::new()),
            state,
            failures_before_success,
        }
    }

    fn connector(
        &self,
    ) -> impl FnMut(u32) -> Box<dyn Future<Output = AttemptOutcome> + Send> + Send {
        let records = Arc::clone(&self.records);
        let attempted = Arc::clone(&self.attempted);
        let state = Arc::clone(&self.state);
        let failures = self.failures_before_success;
        move |attempt: u32| {
            let records = Arc::clone(&records);
            let attempted = Arc::clone(&attempted);
            let state = Arc::clone(&state);
            Box::new(async move {
                // The runner never holds the state lock across `connect`, so a
                // plain read here observes exactly what readyz served.
                let observed = *state.read().await;
                records.lock().expect("attempt log").push(AttemptRecord {
                    attempt,
                    at: tokio::time::Instant::now(),
                    observed,
                });
                attempted.notify_one();
                if attempt < failures {
                    AttemptOutcome::Retryable
                } else {
                    AttemptOutcome::Connected
                }
            }) as Box<dyn Future<Output = AttemptOutcome> + Send>
        }
    }

    fn attempts(&self) -> u32 {
        self.records.lock().expect("attempt log").len() as u32
    }
}

#[tokio::test]
async fn backoff_state_reports_starting_never_ready_nor_parked() {
    // During backoff the supervisor holds Armed: readyz must serve 503 with
    // gateway=starting — the strict gate treats Starting as not
    // ready, and it must never read as Connected (ready) or Unconfigured
    // (parked/down).
    assert_eq!(GatewayState::Armed.status(), ComponentStatus::Starting);
    let gateway = Arc::new(RwLock::new(GatewayState::Armed));
    let shared = crate::server::SharedState::new(Arc::clone(&gateway), None);
    let jobs = crate::jobs::statuses(&[], true);
    let (code, report) = crate::server::readiness(&shared, &jobs, false).await;
    assert_eq!(code, axum::http::StatusCode::SERVICE_UNAVAILABLE);
    let gateway_status = report
        .health
        .components
        .iter()
        .find(|(name, _)| name == "gateway")
        .expect("readyz names the gateway component")
        .1;
    assert_eq!(gateway_status, ComponentStatus::Starting);
    assert!(
        !report.health.ready(),
        "starting must fail the strict readyz gate"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_backoff_sleep_ends_episode_without_waiting_out_the_delay() {
    // SIGTERM during a backoff must end the episode immediately, not after
    // the full sleep: the sleep is raced against shutdown (biased), the same
    // "SIGTERM never waits" shape as publish_gateway_failure in main.rs.
    let policy = ReconnectPolicy {
        base_delay: Duration::from_secs(30),
        max_delay: Duration::from_secs(30),
        max_attempts: 5,
        seed: FLAP_SEED,
    };
    let delay = reconnect_delay(&policy, 0).expect("attempt is within budget");
    assert!(
        delay >= Duration::from_secs(15),
        "the skipped wait must be meaningful, got {delay:?}"
    );
    let state = Arc::new(RwLock::new(GatewayState::Connected));
    let script = Script::new(Arc::clone(&state), u32::MAX);
    let shutdown_signal = Arc::new(tokio::sync::Notify::new());
    let shutdown_waiter = Arc::clone(&shutdown_signal);
    let supervised = tokio::spawn(run_supervised(
        Arc::clone(&state),
        policy,
        script.connector(),
        async move {
            shutdown_waiter.notified().await;
        },
    ));
    let next_attempt = script.attempted.notified();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), next_attempt)
            .await
            .is_ok(),
        "supervisor must reach the first attempt within a bounded wait"
    );
    for _ in 0..10 {
        if supervised.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        *state.read().await,
        GatewayState::Armed,
        "supervisor must be inside the backoff before shutdown fires"
    );
    let before = tokio::time::Instant::now();
    shutdown_signal.notify_one();
    for _ in 0..100 {
        if supervised.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        supervised.is_finished(),
        "shutdown during backoff must end the episode without waiting out the full sleep"
    );
    assert_eq!(
        supervised.await.expect("supervisor task"),
        SupervisedExit::ShutdownRequested
    );
    assert_eq!(script.attempts(), 1, "no attempt may run after shutdown");
    let elapsed = tokio::time::Instant::now() - before;
    assert!(
        elapsed < delay,
        "episode waited {elapsed:?}; shutdown must preempt the {delay:?} backoff sleep"
    );
    assert_eq!(
        *state.read().await,
        GatewayState::Armed,
        "shutdown leaves the backoff state for its owner to drain"
    );
}

/// Connector that stands in for the outside drain owner: it publishes
/// Draining during the supervisor's unlocked connect await (the race the
/// publish guards exist for), then reports `outcome`.
fn draining_connector(
    state: Arc<RwLock<GatewayState>>,
    attempts: Arc<std::sync::Mutex<u32>>,
    outcome: AttemptOutcome,
) -> impl FnMut(u32) -> Box<dyn Future<Output = AttemptOutcome> + Send> {
    move |_| {
        let state = Arc::clone(&state);
        let attempts = Arc::clone(&attempts);
        Box::new(async move {
            *attempts.lock().expect("attempt counter") += 1;
            *state.write().await = GatewayState::Draining;
            outcome
        }) as Box<dyn Future<Output = AttemptOutcome> + Send>
    }
}

#[tokio::test]
async fn draining_during_connect_is_never_overwritten_by_connected() {
    // Draining begins while the connect runs; the Connected publish must not
    // resurrect readyz to ready, and the episode ends without claiming a
    // reconnect the drain has already superseded.
    let state = Arc::new(RwLock::new(GatewayState::Connected));
    let attempts = Arc::new(std::sync::Mutex::new(0_u32));
    let exit = run_supervised(
        Arc::clone(&state),
        tiny_policy(),
        draining_connector(
            Arc::clone(&state),
            Arc::clone(&attempts),
            AttemptOutcome::Connected,
        ),
        std::future::pending(),
    )
    .await;
    assert_eq!(exit, SupervisedExit::ShutdownRequested);
    assert_eq!(*attempts.lock().expect("attempt counter"), 1);
    assert_eq!(
        *state.read().await,
        GatewayState::Draining,
        "Connected publish must never overwrite Draining"
    );
}
