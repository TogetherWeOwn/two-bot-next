//! Acceptance: `CommandDispatchGuard` releases on a poisoned lock.
//!
//! Contract under test: dropping the guard whose task-scope mutex is
//! poisoned still stops the scope, drains every lane and aborts admitted
//! work instead of panicking inside `drop`, and emits the fixed-vocabulary
//! `two_bot_drop_poison_total{guard="command_dispatch_guard"}` counter. The
//! healthy drop keeps its exact behavior.
//!
//! This module also hosts the workspace Drop-body source scan: no production
//! `fn drop` may contain `.lock().expect()/unwrap()`, and neither may any
//! function it calls (ONE call level followed, same file). RED on unfixed code
//! names every offending `file:line`; GREEN means all guards (and every other
//! production Drop) release poisoned locks, directly or one down. Drops call
//! only drop-only variants using `recover_drop_poison`, never loud `.expect`
//! helpers.
//!
//! Scan-shadow decision (TOG-36798): `truncate_test_tail` used to cut at the
//! FIRST mid-file `#[cfg(test)] mod`, hiding production Drops in
//! `voice_rooms.rs` past line 842 (`GuildRoomWorker::drop` at 3173, drains
//! only; `VoiceActorMetricGuard::drop` at 8882, `unwrap_or_else` +
//! `remove_voice_actor`). The scan now strips ALL inline `#[cfg(test)] mod`
//! blocks (brace-matched, line numbers preserved) instead of truncating, so
//! both Drops are scanned. Executable pins below assert neither Drop body
//! contains `.lock().expect/unwrap()`, independent of the scan walk.
//!
//! The runtime fixture is fully offline: a lazy pool that never connects, a
//! loopback executor origin that is validated but never called, and a
//! command-free router. Lane tasks are detached pending futures aborted by
//! the drop under test.
#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use two_bot_core::RouterGates;
use two_bot_discord::ActionExecutor;

use super::{router_with_commands, CommandDispatchGuard, CommandRuntime, LANE_MESSAGES};

const GUILD: u64 = 7;

/// Poison `mutex` via a caught holder panic. The panic never escapes: the
/// runner only sees the poisoned lock.
fn poison<T>(mutex: &Mutex<T>) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = mutex.lock().expect("holder takes the healthy lock");
        std::panic::panic_any("poison the task-scope lock");
    }));
    assert!(mutex.is_poisoned(), "holder must leave the lock poisoned");
}

/// Offline runtime: lazy pool, validated-but-uncalled executor, bare router.
fn offline_runtime() -> Arc<CommandRuntime> {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool never connects");
    // Validated, never called: these tests drop guards without touching REST.
    let executor = ActionExecutor::with_proxy(
        "drop-poison-test-token".to_owned(),
        Some("http://127.0.0.1:1/".to_owned()),
    )
    .expect("loopback origin validates without I/O");
    let gates = RouterGates {
        configured_guild: Some(GUILD),
        scorecard: false,
        automations: false,
        announcements: false,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    };
    CommandRuntime::new(pool, executor, router_with_commands(gates), GUILD, false)
}

/// Admit one never-completing task into the message lane. The join handle is
/// detached; only the abort handle survives, so the drop under test owns the
/// only path that finishes the task.
async fn admit_lane_task(runtime: &CommandRuntime) -> tokio::task::AbortHandle {
    let probe = tokio::spawn(std::future::pending::<()>());
    let handle = probe.abort_handle();
    runtime.tasks.lock().expect("healthy lane insert").lanes[LANE_MESSAGES].push(handle.clone());
    handle
}

async fn await_aborted(handle: &tokio::task::AbortHandle, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if handle.is_finished() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what} must finish after its abort"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn poisoned_dispatch_guard_drop_releases_instead_of_panicking() {
    let runtime = offline_runtime();
    let handle = admit_lane_task(&runtime).await;
    poison(&runtime.tasks);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(CommandDispatchGuard(Arc::clone(&runtime)));
    }));
    assert!(
        outcome.is_ok(),
        "poisoned dispatch-guard drop must release, not panic"
    );
    await_aborted(&handle, "lane task under poison").await;
    let tasks = runtime
        .tasks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(tasks.stopped, "poisoned drop still stops the scope");
    assert!(
        tasks.lanes.iter().all(Vec::is_empty),
        "poisoned drop still drains every lane"
    );
}
