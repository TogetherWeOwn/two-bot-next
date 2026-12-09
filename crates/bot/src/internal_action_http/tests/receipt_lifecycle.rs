#![cfg(test)]
//! Protected acceptance matrix: receipt-finishing event-mutation children
//! must be bounded and drained by the receiver that admitted them.
//!
//! Production code must be changed to satisfy these tests; do not edit this
//! file to make a build pass. Test corrections belong to the test author.
//!
//! The event-mutation child is spawned so an admitted mutation can finish
//! its receipt after the HTTP client is gone. That survival is required, but
//! it must not be unbounded or ownerless:
//!
//! - `detached_children_hold_receiver_capacity_until_receipt_persists`:
//!   capacity is held through child completion/receipt persistence, not just
//!   the HTTP response lifetime. A client abort (which drops the handler
//!   future exactly like the handler request timeout drops `receive`) must
//!   not free admission for unbounded further children.
//! - `receiver_shutdown_joins_child_during_effect_before_reporting_clean`
//!   and `receiver_shutdown_joins_child_during_receipt_persistence`:
//!   shutdown stops new admissions and joins in-flight children, both while
//!   the Discord effect runs and while terminal persistence (event-key
//!   mapping / receipt finish) runs. Clean completion is reported only
//!   after tracked work has drained.
//! - `receiver_shutdown_deadline_is_bounded_and_never_reports_clean_or_allows_second_effect`:
//!   the drain wait is bounded by the existing shutdown budget; at the
//!   deadline the receiver must not report clean completion, must preserve
//!   the durable claim fence, and must never permit a second effect.
//! - Controls (expected to pass before and after): clean shutdown with no
//!   new admissions afterwards, cancelled-client receipt replay without a
//!   second effect and with capacity restored, and the signature gate still
//!   refusing while a child is in flight.
//!
//! All tests use only the guarded disposable test database (`database()`),
//! a scripted in-process event effect, and loopback TCP for the real
//! `BoundReceiver::serve` path. No external service is contacted.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Scripted event effect parked on a release barrier. `entered` flips when
/// the first (gate-holding) child reaches the effect; the effect completes
/// only after `release` flips, so tests control effect vs persistence
/// phases deterministically without sleeps on the critical path.
struct BarrierEventMutate {
    calls: AtomicUsize,
    entered_tx: tokio::sync::watch::Sender<bool>,
    release_rx: tokio::sync::watch::Receiver<bool>,
}

impl BarrierEventMutate {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl EventMutateEffect for BarrierEventMutate {
    fn execute_mutation<'a>(
        &'a self,
        _: &'a str,
        _: &'a EventCall,
    ) -> BoxFuture<'a, Result<Value, EventActionError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered_tx.send_replace(true);
            let mut release = self.release_rx.clone();
            while !*release.borrow() {
                if release.changed().await.is_err() {
                    break;
                }
            }
            Ok(serde_json::json!({"event_id": CREATE_EVENT_ID}))
        })
    }
}

struct LifecycleRig {
    state: Arc<ReceiverState>,
    barrier: Arc<BarrierEventMutate>,
    entered_rx: tokio::sync::watch::Receiver<bool>,
    release_tx: tokio::sync::watch::Sender<bool>,
}

fn lifecycle_rig(pool: sqlx::PgPool, capacity: usize, released: bool) -> LifecycleRig {
    let (entered_tx, entered_rx) = tokio::sync::watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::watch::channel(released);
    let barrier = Arc::new(BarrierEventMutate {
        calls: AtomicUsize::new(0),
        entered_tx,
        release_rx,
    });
    let mutates: Arc<dyn EventMutateEffect> = barrier.clone();
    let reads: Arc<dyn EventReadEffect> = Arc::new(MockEventRead::default());
    let effect: Arc<dyn ActionEffect> = Arc::new(MockEffect::new(MockOutcome::Success));
    let mut receiver = ReceiverState::new(
        config(),
        pool,
        effect,
        Arc::new(MockEffect::new(MockOutcome::Success)),
        reads,
        mutates,
        Arc::new(MockModeration::default()),
        Arc::new(MockChannel::default()),
    );
    receiver.capacity = Arc::new(Semaphore::new(capacity));
    // A gate wait far longer than any probe timeout: an admitted probe child
    // queued behind the gate cannot complete on its own during a probe, so a
    // prompt `busy` answer can only come from held capacity.
    receiver.event_gate_wait = Duration::from_secs(30);
    LifecycleRig {
        state: Arc::new(receiver),
        barrier,
        entered_rx,
        release_tx,
    }
}

async fn wait_entered(rx: &mut tokio::sync::watch::Receiver<bool>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !*rx.borrow() {
            rx.changed().await.expect("entered sender dropped");
        }
    })
    .await
    .expect("child reached the scripted effect within 10s");
}

#[tokio::test]
async fn signature_gate_still_refuses_while_child_in_flight() {
    let Some(db) = database().await else { return };
    let _flag = INTERNAL_FLAG_LOCK.lock().await;
    set_event_cancel_flag(false);
    let mut rig = lifecycle_rig(db.pool().clone(), MAX_REQUESTS, false);
    let raw = upsert_payload("gate-inflight");
    let client = tokio::spawn(answer(
        router(rig.state.clone()),
        signed(&raw, "old", "intent-gate-inflight"),
    ));
    wait_entered(&mut rig.entered_rx).await;
    let mut forged = signed(&raw, "old", "intent-gate-forged");
    forged.headers_mut().insert(
        "x-two-signature",
        HeaderValue::from_static("sha256=bad-signature"),
    );
    let (status, _, body) = answer(router(rig.state.clone()), forged).await;
    rig.release_tx.send_replace(true);
    let (client_status, _, _) = client.await.unwrap();
    let claims: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM internal_idempotency")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");
    assert_eq!(client_status, StatusCode::OK);
    assert_eq!(claims, 1, "the forged request takes no claim");
    assert_eq!(rig.barrier.calls(), 1, "the forged request runs no effect");
    db.close().await.unwrap();
}
