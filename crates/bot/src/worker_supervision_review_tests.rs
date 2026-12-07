#![cfg(test)]
//! Builder pins for the review round on the supervised-worker core: the
//! supervisor-abort guard, the latched containment drain floor, and the
//! `main` supervisor retention. The protected acceptance file pins the worker
//! drain contract; these tests pin the supervisor paths no protected test
//! reaches, offline only.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use tokio::sync::watch;

use crate::raid_runtime::join_on_shutdown;

#[tokio::test]
async fn service_join_expired_budget_aborts_the_nested_worker_through_its_supervisor() {
    struct DropGuard(Arc<AtomicBool>);
    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // The service watch stays unlatched so the supervisor parks in its latch
    // wait; only the expired service budget aborts it. Without the AbortOnDrop
    // guard that abort would detach the worker instead of stopping it.
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let stopped = Arc::new(AtomicBool::new(false));
    let mark_stop = Arc::clone(&stopped);
    let worker = tokio::spawn(async move {
        let _guard = DropGuard(mark_stop);
        std::future::pending::<()>().await;
    });
    let supervisor = join_on_shutdown(worker, shutdown_rx, Duration::from_secs(60), || {});
    let expired =
        std::time::Instant::now() - (crate::shutdown::deadline() + Duration::from_secs(1));
    let latch_mark = std::sync::Mutex::new(Some(expired));
    tokio::time::timeout(
        Duration::from_secs(5),
        crate::join_worker_supervisors(vec![supervisor], &latch_mark),
    )
    .await
    .expect("expired service budget must not grant fresh worker budgets");
    // The worker abort lands asynchronously after its supervisor is dropped,
    // so poll the witness: without the guard the detached worker pends
    // forever and this times out red.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !stopped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("aborting the supervisor must abort its nested worker");
}
