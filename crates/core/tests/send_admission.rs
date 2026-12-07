//! Only disposable agent-testdb databases and generated non-credential tokens.
#![cfg(feature = "db")]

use std::{sync::Arc, time::Duration};
use two_bot_core::send_admission::{
    AdmissionError, PgSendAdmission, SendAdmission, SendCooldown, IN_FLIGHT_LEASE_MS,
};
use two_bot_testsupport::TestDatabase;

#[path = "send_admission/strict.rs"]
mod strict;

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test database URL required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb or CI service"]
async fn cross_pool_atomic_admission_and_restart_do_not_expire_claims() {
    let db = database().await;
    let second = db.independent_pool().await.unwrap();
    // An unrelated search_path must NOT give this credential a second lane.
    sqlx::query("CREATE SCHEMA unrelated")
        .execute(&second)
        .await
        .unwrap();
    let mut connection = second.acquire().await.unwrap();
    sqlx::query("SET search_path TO unrelated")
        .execute(&mut *connection)
        .await
        .unwrap();
    drop(connection);
    let a = Arc::new(PgSendAdmission::new(db.pool().clone(), "fixture-token").unwrap());
    let b = Arc::new(PgSendAdmission::new(second.clone(), "Bot fixture-token").unwrap());
    let at = tokio::time::Instant::now() + Duration::from_secs(5);
    let (first, other) = tokio::join!(a.admit_until(at), b.admit_until(at));
    assert_eq!(usize::from(first.is_ok()) + usize::from(other.is_ok()), 1);
    let (permit, denied) = if let Ok(permit) = first {
        (permit, other)
    } else {
        (other.unwrap(), first)
    };
    assert!(matches!(denied, Err(AdmissionError::Blocked)));
    // Simulate process loss: no destructor releases the durable claim.
    drop(permit);
    drop(a);
    second.close().await;
    let restarted = PgSendAdmission::new(db.pool().clone(), "fixture-token").unwrap();
    assert!(matches!(
        restarted.admit().await,
        Err(AdmissionError::Blocked)
    ));
    let unrelated = PgSendAdmission::new(db.pool().clone(), "different-token").unwrap();
    unrelated
        .admit()
        .await
        .unwrap()
        .complete(None)
        .await
        .unwrap();
    let occupied: i64 =
        sqlx::query_scalar("SELECT count(*) FROM public.discord_send_admission WHERE in_flight")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(occupied, 1);
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb or CI service"]
async fn cancellation_and_storage_failure_leave_lane_occupied() {
    let db = database().await;
    let separate = db.independent_pool().await.unwrap();
    let gate = Arc::new(PgSendAdmission::new(separate.clone(), "fixture-token").unwrap());
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let task_gate = gate.clone();
    let sender = tokio::spawn(async move {
        let _permit = task_gate.admit().await.unwrap();
        entered_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    entered_rx.await.unwrap();
    sender.abort();
    assert!(sender.await.unwrap_err().is_cancelled());
    let restarted = PgSendAdmission::new(db.pool().clone(), "fixture-token").unwrap();
    assert!(matches!(
        restarted.admit().await,
        Err(AdmissionError::Blocked)
    ));

    let gate = PgSendAdmission::new(separate.clone(), "completion-fixture").unwrap();
    let permit = gate.admit().await.unwrap();
    separate.close().await;
    assert_eq!(
        permit.complete(Some(SendCooldown::Indefinite)).await,
        Err(AdmissionError::Storage)
    );
    assert!(matches!(gate.admit().await, Err(AdmissionError::Storage)));
    let restarted = PgSendAdmission::new(db.pool().clone(), "completion-fixture").unwrap();
    assert!(matches!(
        restarted.admit().await,
        Err(AdmissionError::Blocked)
    ));
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb or CI service"]
async fn completion_outage_then_next_boot_proceeds() {
    // Replay of the 2026-10-05 staging wedge: a completion lost to a storage
    // outage left the single lane row occupied, and every later boot's
    // admission was refused, so the container never served. The lease must
    // keep blocking fresh holders yet let the next boot reclaim the dead one.
    let db = database().await;
    let outage = db.independent_pool().await.unwrap();
    let first = PgSendAdmission::new(outage.clone(), "fixture-token").unwrap();
    let permit = first.admit().await.unwrap();
    outage.close().await;
    assert_eq!(permit.complete(None).await, Err(AdmissionError::Storage));
    let reboot = PgSendAdmission::new(db.pool().clone(), "fixture-token").unwrap();
    // A just-taken lane still blocks: the lease never steals a live holder.
    assert!(matches!(reboot.admit().await, Err(AdmissionError::Blocked)));
    // Stand in for the crashed boot retries without sleeping the real lease:
    // age the dead holder's stamp just past it on the database clock.
    sqlx::query(
        "UPDATE public.discord_send_admission SET in_flight_since_ms = \
           (extract(epoch FROM clock_timestamp()) * 1000)::bigint - $1 - 1 \
         WHERE in_flight",
    )
    .bind(IN_FLIGHT_LEASE_MS)
    .execute(db.pool())
    .await
    .unwrap();
    // The next boot proceeds with a fresh generation and releases normally.
    reboot.admit().await.unwrap().complete(None).await.unwrap();
    reboot.admit().await.unwrap().complete(None).await.unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb or CI service"]
async fn lease_backfill_fences_legacy_held_lane() {
    // Fence proof for the production 0419 apply: a lane held through the
    // legacy (pre-lease) path keeps stamp 0, which reads as older than the
    // 60 s lease. Without the 0420 backfill the next admit reclaims a live
    // sender; with it the live holder keeps blocking.
    let db = database().await;
    // Fenced lane first: legacy-held stamp, then the real 0420 backfill file.
    let fenced = PgSendAdmission::new(db.pool().clone(), "fenced-token").unwrap();
    let fenced_permit = fenced.admit().await.unwrap();
    sqlx::query("UPDATE public.discord_send_admission SET in_flight_since_ms = 0 WHERE in_flight")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../cutover/migrations/0420_send_admission_lease_backfill.sql"
    ))
    .execute(db.pool())
    .await
    .unwrap();
    let fenced_next = PgSendAdmission::new(db.pool().clone(), "fenced-token").unwrap();
    assert!(matches!(
        fenced_next.admit().await,
        Err(AdmissionError::Blocked)
    ));
    fenced_permit.complete(None).await.unwrap();
    // The lane is healthy again after release.
    fenced_next
        .admit()
        .await
        .unwrap()
        .complete(None)
        .await
        .unwrap();
    // Hazard lane: the same legacy-held state with no backfill is reclaimed,
    // which in production would be two senders on one Discord token.
    let hazard = PgSendAdmission::new(db.pool().clone(), "hazard-token").unwrap();
    let hazard_permit = hazard.admit().await.unwrap();
    sqlx::query("UPDATE public.discord_send_admission SET in_flight_since_ms = 0 WHERE in_flight")
        .execute(db.pool())
        .await
        .unwrap();
    let hazard_next = PgSendAdmission::new(db.pool().clone(), "hazard-token").unwrap();
    hazard_next
        .admit()
        .await
        .unwrap()
        .complete(None)
        .await
        .unwrap();
    drop(hazard_permit);
    db.close().await.unwrap();
}
