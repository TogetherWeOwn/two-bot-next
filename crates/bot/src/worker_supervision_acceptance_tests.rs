#![cfg(test)]
//! Protected acceptance: supervised worker loops and the generation wait.
//!
//! BUILDER CONTRACT: this file is frozen. Build on the acceptance branch,
//! keep every test here verbatim, and make the RED tests pass by changing
//! production code only. Do not edit the fixtures or assertions: they are
//! the spec. If a seam must move, coordinate with the Test Author instead of
//! editing this file.
//!
//! Today the three worker loops end only when their inbox sender drops, the
//! production constructors discard the worker handles as `_worker`, and the
//! gateway generation wait busy-polls a counter with fixed 10 ms sleeps.
//! Shutdown cannot drain or join the workers, and the generation wait burns a
//! wakeup every 10 ms until the counter flips.
//!
//! The contract under test. For each runtime (`RaidRuntime`,
//! `ContainmentRuntime`, `JoinRiskRuntime`) the Builder adds, with exactly
//! these names and shapes:
//!
//! ```ignore
//! impl RaidRuntime {
//!     pub fn shutdown(&self);
//!     pub fn finished(&self) -> u64;
//!     pub fn dropped_shutdown(&self) -> u64;
//! }
//! ```
//!
//! * `start()` builds an internal shutdown latch plus shared counters and
//!   hands them to the worker; its signature is unchanged.
//! * The worker selects inbox receives against the latch. A latched shutdown
//!   finishes the in-flight item, drops the rest of the inbox without
//!   starting them, logs the fixed-vocabulary `worker_shutdown_drain` event
//!   with `finished`/`dropped` fields, and exits, so the handle joins.
//! * `finished` counts dequeued items whose handling completed, including
//!   caught panics; `dropped_shutdown` counts queued items never passed to
//!   the handler. Per-item `catch_unwind` is preserved.
//! * An unlatched sender-drop keeps the legacy full drain, so the existing
//!   drop-to-exit suites stay green untouched.
//! * `start_from_env`/`chain_from_env` take the service shutdown signal,
//!   hold the worker handles, and join-or-abort them on shutdown, following
//!   the `eventsub_reconcile::{spawn_if_enabled, join}` template. No more
//!   `_worker` discards on these three workers; `main.rs` passes shutdown
//!   into each production constructor.
//!
//! For the generation wait the Builder ships one of two shapes:
//!
//! * Notify/watch: the wait resolves off a notification paired with the
//!   single bump site in `transport_disconnected` (a `Notify`, or a watch
//!   whose `.changed()` the wait observes). Wake latency is immediate.
//! * Backoff: the wait keeps polling but every sleep in the wait region is
//!   strictly below the old 10 ms interval, with jitter, so wake latency is
//!   equal-or-better for flips inside the first window.
//!
//! In both shapes the fixed `sleep(from_millis(10))` loop beside a
//! `generation.load` is gone. The `notify_reference_wake_latency` control
//! below pins the latency bound executably: a flip 5 ms after wait-start
//! must resolve in under 10 ms.
//!
//! Stability surface (the Builder keeps all of these): the three `start()`
//! signatures, `observe_join`/`observe_audit_entry`, the settings-source
//! traits, the store constructors, the mock-Discord helpers, the
//! `transport_disconnected` name, and the full-queue drop (never block)
//! observer semantics.
//!
//! Offline only: gated in-memory inbox loads, lazy pools that can never
//! connect, and loopback mock Discord. No database, no live Discord.

use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use two_bot_core::backup::guild_config::STAGING_BOT_APPLICATION_ID;
use two_bot_core::RaidTuning;
use two_bot_discord::{ActionExecutor, JoinObservation, JoinObserver};

use crate::containment_runtime::ContainmentRuntime;
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use crate::gateway::ensure_crypto_provider;
use crate::join_risk_runtime::JoinRiskRuntime;
use crate::raid_runtime::{self, RaidRuntime, RaidSettings, SettingsSource as RaidSettingsSource};

/// Join bound for every supervised drain below: the drain finishes one
/// in-flight item and drops the queue, so seconds are generous on loaded CI.
const DRAIN_BOUND: Duration = Duration::from_secs(5);
const GUILD: u64 = 22;
/// Inbox load per drain test: one in-flight item plus this many queued.
const QUEUED: u64 = 31;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall clock")
        .as_millis() as i64
}

/// Identity reads only; any other Discord route panics, proving the drain
/// path performs no Discord IO after (containment) identity verification.
async fn identity_only_mock() -> MockRest {
    MockRest::with_responder(|request: &RestRequest| {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        match (request.method.as_str(), path) {
            ("GET", "/users/@me") => {
                ScriptedResponse::json(200, json!({"id": "999", "bot": true, "username": "bot"}))
            }
            ("GET", "/applications/@me") => {
                ScriptedResponse::json(200, json!({"id": STAGING_BOT_APPLICATION_ID}))
            }
            _ => panic!(
                "offline drain test: unexpected Discord route {} {}",
                request.method, path
            ),
        }
    })
    .await
}

fn executor(mock: &MockRest) -> ActionExecutor {
    ensure_crypto_provider();
    ActionExecutor::with_proxy(
        "worker-supervision-test-only-token".into(),
        Some(mock.origin()),
    )
    .unwrap()
}

/// Shared drain gate. In drain mode the first settings read parks until the
/// test opens it and later reads park forever; in flow mode every read
/// passes. Every read emits one event so the test counts started items
/// without sleeping.
#[derive(Clone)]
struct GateCtl {
    gate: Arc<Notify>,
    open: Arc<AtomicBool>,
    flow_through: bool,
    calls: Arc<AtomicU64>,
    events: mpsc::UnboundedSender<()>,
}

impl GateCtl {
    fn script(flow_through: bool, pre_open: bool) -> (Self, mpsc::UnboundedReceiver<()>) {
        let (events, rx) = mpsc::unbounded_channel();
        (
            Self {
                gate: Arc::new(Notify::new()),
                open: Arc::new(AtomicBool::new(pre_open)),
                flow_through,
                calls: Arc::new(AtomicU64::new(0)),
                events,
            },
            rx,
        )
    }

    fn drain() -> (Self, mpsc::UnboundedReceiver<()>) {
        Self::script(false, false)
    }

    fn flow() -> (Self, mpsc::UnboundedReceiver<()>) {
        Self::script(true, true)
    }

    fn open(&self) {
        self.open.store(true, Ordering::SeqCst);
        self.gate.notify_waiters();
    }

    async fn park_first(&self) {
        while !self.open.load(Ordering::SeqCst) {
            self.gate.notified().await;
        }
    }

    async fn check_in(&self, panic_on: Option<u64>) {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.events.send(());
        if panic_on == Some(call) {
            panic!("injected settings failure on read {call}");
        }
        if self.flow_through {
            return;
        }
        if call == 1 {
            self.park_first().await;
        } else {
            std::future::pending::<()>().await;
        }
    }
}

struct RaidGated {
    ctl: GateCtl,
    settings: RaidSettings,
    panic_on: Option<u64>,
}

impl RaidSettingsSource for RaidGated {
    async fn current(&mut self) -> RaidSettings {
        self.ctl.check_in(self.panic_on).await;
        self.settings.clone()
    }
}

fn raid_settings(threshold: f64, channel: Option<&str>) -> RaidSettings {
    RaidSettings {
        tuning: RaidTuning::new(60.0, threshold).unwrap(),
        staff_channel: channel.map(str::to_owned),
    }
}

/// Baseline adapter for the supervised worker API. Each method resolves to
/// this inert stub on the baseline and to the Builder's inherent runtime
/// method once added, because inherent methods win. The legacy controls
/// below call every method qualified so the trait stays live after GREEN.
trait SupervisedWorker {
    fn shutdown(&self);
    #[allow(dead_code)]
    fn finished(&self) -> u64;
    #[allow(dead_code)]
    fn dropped_shutdown(&self) -> u64;
}

impl SupervisedWorker for RaidRuntime {
    fn shutdown(&self) {}
    fn finished(&self) -> u64 {
        0
    }
    fn dropped_shutdown(&self) -> u64 {
        0
    }
}

impl SupervisedWorker for ContainmentRuntime {
    fn shutdown(&self) {}
    fn finished(&self) -> u64 {
        0
    }
    fn dropped_shutdown(&self) -> u64 {
        0
    }
}

impl SupervisedWorker for JoinRiskRuntime {
    fn shutdown(&self) {}
    fn finished(&self) -> u64 {
        0
    }
    fn dropped_shutdown(&self) -> u64 {
        0
    }
}

async fn recv_started(rx: &mut mpsc::UnboundedReceiver<()>, what: &str) {
    timeout(DRAIN_BOUND, rx.recv())
        .await
        .expect(what)
        .expect("worker exited before starting the expected item");
}

async fn join_worker<R>(handle: JoinHandle<R>, what: &str) -> R {
    timeout(DRAIN_BOUND, handle)
        .await
        .expect(what)
        .expect("supervised worker task panicked")
}

fn assert_quiet(rx: &mut mpsc::UnboundedReceiver<()>) {
    assert!(
        rx.try_recv().is_err(),
        "no further items may start after the drain"
    );
}

fn raid_join(member_id: u64, at_ms: i64) -> JoinObservation {
    JoinObservation {
        guild_id: GUILD,
        member_id,
        source: "unknown".into(),
        joined_at_ms: at_ms,
    }
}

#[tokio::test]
async fn raid_supervised_shutdown_drops_queued_with_report() {
    let mock = identity_only_mock().await;
    let (ctl, mut rx) = GateCtl::drain();
    let gated = RaidGated {
        ctl: ctl.clone(),
        settings: raid_settings(100.0, None),
        panic_on: None,
    };
    let (runtime, worker) = raid_runtime::start(GUILD, gated, executor(&mock));
    for n in 0..=QUEUED {
        runtime.observe_join(raid_join(1000 + n, now_ms()));
    }
    recv_started(&mut rx, "raid worker must start the first item").await;
    runtime.shutdown();
    ctl.open();
    join_worker(worker, "raid worker must join within the drain bound").await;
    assert_eq!(runtime.finished(), 1, "exactly the in-flight item finishes");
    assert_eq!(
        runtime.dropped_shutdown(),
        QUEUED,
        "queued items are dropped with a count"
    );
    assert_quiet(&mut rx);
}

#[tokio::test]
async fn raid_legacy_item_panic_does_not_kill_worker() {
    let mock = identity_only_mock().await;
    let (ctl, mut rx) = GateCtl::flow();
    let gated = RaidGated {
        ctl,
        settings: raid_settings(100.0, None),
        panic_on: Some(2),
    };
    let (runtime, worker) = raid_runtime::start(GUILD, gated, executor(&mock));
    for n in 0..3 {
        runtime.observe_join(raid_join(5000 + n, now_ms()));
    }
    <RaidRuntime as SupervisedWorker>::shutdown(&runtime);
    drop(runtime);
    join_worker(worker, "worker must survive a panicking item").await;
    for _ in 0..3 {
        recv_started(&mut rx, "every item starts despite the panic").await;
    }
    assert_quiet(&mut rx);
}

// Structural pins below: the production constructors and the generation wait
// have no offline behavioral seam (environment, pools, gateway state), so the
// scans assert their shape on comment- and string-stripped source. Each scan
// fails on the baseline for the reason it names.
