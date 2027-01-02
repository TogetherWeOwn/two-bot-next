//! Strict admission tests use only disposable databases and synthetic tokens.
#![cfg(feature = "db")]

use two_bot_core::send_admission::{
    AdmissionError, LaneOutcome, PgSendAdmission, SendAdmission, SendCooldown,
};
use two_bot_testsupport::TestDatabase;

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test database URL required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap()
}

#[tokio::test]
async fn exact_settlement_preserves_holds_and_rejects_stale() {
    let db = database().await;
    let gate = PgSendAdmission::new(db.pool().clone(), "finite-fixture").unwrap();
    let permit = gate.admit_strict().await.unwrap();
    gate.extend(SendCooldown::FiniteMs(120_000)).await.unwrap();
    let before: i64 = sqlx::query_scalar("SELECT hold_until_ms FROM public.discord_send_admission")
        .fetch_one(db.pool())
        .await
        .unwrap();
    permit
        .finish(LaneOutcome::Refused(Some(SendCooldown::FiniteMs(1))))
        .await
        .unwrap();
    let row: (bool, Option<i64>, i64) = sqlx::query_as("SELECT in_flight, pending_settlement_generation, hold_until_ms FROM public.discord_send_admission").fetch_one(db.pool()).await.unwrap();
    assert!(!row.0 && row.1.is_none() && row.2 >= before);
    let indefinite = PgSendAdmission::new(db.pool().clone(), "indefinite-fixture").unwrap();
    indefinite
        .admit_strict()
        .await
        .unwrap()
        .finish(LaneOutcome::Refused(Some(SendCooldown::Indefinite)))
        .await
        .unwrap();
    let held: (bool, Option<i64>) = sqlx::query_as("SELECT in_flight, pending_settlement_generation FROM public.discord_send_admission WHERE indefinite")
        .fetch_one(db.pool()).await.unwrap();
    assert_eq!(held, (false, None));
    assert!(matches!(
        indefinite.admit_strict().await,
        Err(AdmissionError::Blocked)
    ));
    let success = PgSendAdmission::new(db.pool().clone(), "success-fixture").unwrap();
    success
        .admit_strict()
        .await
        .unwrap()
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();
    let stale = success.admit_strict().await.unwrap();
    sqlx::query("UPDATE public.discord_send_admission SET in_flight = FALSE, pending_settlement_generation = NULL WHERE pending_settlement_generation IS NOT NULL").execute(db.pool()).await.unwrap();
    let replacement = success.admit_strict().await.unwrap();
    assert_eq!(
        stale.finish(LaneOutcome::Sent).await,
        Err(AdmissionError::StaleClaim)
    );
    assert!(matches!(
        success.admit().await,
        Err(AdmissionError::Blocked)
    ));
    success.extend(SendCooldown::Indefinite).await.unwrap();
    replacement.finish(LaneOutcome::Sent).await.unwrap();
    assert!(matches!(
        success.admit().await,
        Err(AdmissionError::Blocked)
    ));
    db.close().await.unwrap();
}

#[tokio::test]
async fn strict_missing_schema_never_downgrades() {
    let db = database().await;
    sqlx::query(
        "ALTER TABLE public.discord_send_admission DROP COLUMN pending_settlement_generation",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let gate = PgSendAdmission::new(db.pool().clone(), "fixture").unwrap();
    assert!(matches!(
        gate.admit_strict().await,
        Err(AdmissionError::Storage)
    ));
    gate.admit()
        .await
        .unwrap()
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();
    db.close().await.unwrap();
}
