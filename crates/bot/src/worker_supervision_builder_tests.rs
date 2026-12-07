#![cfg(test)]
//! Builder coverage for the shared supervised-worker core: the three join
//! outcomes of `raid_runtime::join_on_shutdown`. The protected acceptance
//! file pins the worker drain contract (bounded drain, joined handles, drop
//! counter) and the generation wait; these tests pin the supervisor paths no
//! protected test reaches, offline only.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use tokio::sync::watch;

use crate::raid_runtime::join_on_shutdown;

#[path = "worker_production_runtime_tests.rs"]
mod production_runtime_tests;

fn service_shutdown() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}

async fn await_supervisor(supervisor: tokio::task::JoinHandle<()>, what: &str) {
    tokio::time::timeout(Duration::from_secs(10), supervisor)
        .await
        .expect(what)
        .expect("supervisor task stays healthy");
}

#[tokio::test]
async fn supervisor_aborts_a_wedged_worker_after_budget() {
    struct DropGuard(Arc<AtomicBool>);
    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let (shutdown_tx, shutdown_rx) = service_shutdown();
    let aborted = Arc::new(AtomicBool::new(false));
    let mark_drop = Arc::clone(&aborted);
    // A worker that never exits, even latched: the supervisor must abort it.
    let worker = tokio::spawn(async move {
        let _guard = DropGuard(mark_drop);
        std::future::pending::<()>().await;
    });
    let supervisor = join_on_shutdown(worker, shutdown_rx, Duration::from_millis(50), || {});
    shutdown_tx.send(true).expect("latch the service shutdown");
    await_supervisor(supervisor, "supervisor gives up after its budget").await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !aborted.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("wedged worker is aborted, dropping its future");
}
