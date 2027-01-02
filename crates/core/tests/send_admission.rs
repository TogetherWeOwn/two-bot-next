//! Only disposable agent-testdb databases and generated non-credential tokens.
#![cfg(feature = "db")]

use std::{sync::Arc, time::Duration};
use two_bot_core::send_admission::{
    AdmissionError, LaneOutcome, PgSendAdmission, SendAdmission, SendCooldown, IN_FLIGHT_LEASE_MS,
};
use two_bot_testsupport::TestDatabase;

#[path = "send_admission/reply.rs"]
mod reply;
#[path = "send_admission/strict.rs"]
mod strict;

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test database URL required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap()
}

#[tokio::test]
async fn cross_pool_atomic_admission_and_restart_do_not_expire_claims() {
    let db = database().await;
    let second = db.independent_pool().await.unwrap();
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
        .finish(LaneOutcome::Sent)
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
        permit
            .finish(LaneOutcome::Refused(Some(SendCooldown::Indefinite)))
            .await,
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
async fn completion_outage_then_next_boot_proceeds() {
    let db = database().await;
    let outage = db.independent_pool().await.unwrap();
    let first = PgSendAdmission::new(outage.clone(), "fixture-token").unwrap();
    let permit = first.admit().await.unwrap();
    outage.close().await;
    assert_eq!(
        permit.finish(LaneOutcome::Sent).await,
        Err(AdmissionError::Storage)
    );
    let reboot = PgSendAdmission::new(db.pool().clone(), "fixture-token").unwrap();
    assert!(matches!(reboot.admit().await, Err(AdmissionError::Blocked)));
    sqlx::query(
        "UPDATE public.discord_send_admission SET in_flight_since_ms = \
           (extract(epoch FROM clock_timestamp()) * 1000)::bigint - $1 - 1 \
         WHERE in_flight",
    )
    .bind(IN_FLIGHT_LEASE_MS)
    .execute(db.pool())
    .await
    .unwrap();
    reboot
        .admit()
        .await
        .unwrap()
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();
    reboot
        .admit()
        .await
        .unwrap()
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();
    db.close().await.unwrap();
}

#[tokio::test]
async fn lease_backfill_fences_legacy_held_lane() {
    let db = database().await;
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
    fenced_permit.finish(LaneOutcome::Sent).await.unwrap();
    fenced_next
        .admit()
        .await
        .unwrap()
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();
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
        .finish(LaneOutcome::Sent)
        .await
        .unwrap();
    drop(hazard_permit);
    db.close().await.unwrap();
}

/// A call that only checks the lane goes out in the same states of the lane in which a
/// claim gets it, and it changes none of them.
#[tokio::test]
async fn a_check_admits_what_a_claim_would_and_writes_nothing() {
    const NOW: &str = "(extract(epoch FROM clock_timestamp()) * 1000)::bigint";
    let db = database().await;
    let gate = PgSendAdmission::new(db.pool().clone(), "fixture-token").unwrap();
    let at = || tokio::time::Instant::now() + Duration::from_secs(5);
    assert!(gate.check_until(at()).await.is_ok(), "never used");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM discord_send_admission")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
    gate.admit()
        .await
        .unwrap()
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();

    let taken = |ms: i64| format!("in_flight = TRUE, in_flight_since_ms = {NOW} - {ms}");
    let (fresh, dead) = (taken(IN_FLIGHT_LEASE_MS - 5_000), taken(IN_FLIGHT_LEASE_MS));
    let states = [
        ("free", String::new(), true),
        ("taken", fresh, false),
        ("its holder is dead", dead.clone(), true),
        (
            "strict, not settled",
            format!("{dead}, pending_settlement_generation = generation"),
            false,
        ),
        ("a limit", format!("hold_until_ms = {NOW} + 5000"), false),
        (
            "the limit is over",
            format!("hold_until_ms = {NOW} - 1"),
            true,
        ),
        ("no end known", "indefinite = TRUE".into(), false),
        (
            "dead and a limit",
            format!("{dead}, hold_until_ms = {NOW} + 5000"),
            false,
        ),
    ];
    let state = "SELECT to_jsonb(lane)::text || xmin FROM discord_send_admission lane";
    let compare = async |what: &str, change: &str, free: bool| {
        if !change.is_empty() {
            let change = format!("UPDATE discord_send_admission SET {change}");
            sqlx::raw_sql(sqlx::AssertSqlSafe(change))
                .execute(db.pool())
                .await
                .unwrap();
        }
        let read = async || -> String {
            sqlx::query_scalar(state)
                .fetch_one(db.pool())
                .await
                .unwrap()
        };
        let before = read().await;
        let checked = gate.check_until(at()).await;
        match checked {
            Ok(permit) => {
                assert!(free, "{what}");
                permit
                    .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                    .await
                    .unwrap();
            }
            Err(error) => assert_eq!((free, error), (false, AdmissionError::Blocked), "{what}"),
        }
        assert_eq!(read().await, before, "{what}: nothing written");
        assert_eq!(gate.admit().await.is_ok(), free, "{what}: a claim");
    };
    let reset = "UPDATE discord_send_admission SET in_flight = FALSE, indefinite = FALSE,
        hold_until_ms = 0, pending_settlement_generation = NULL";
    for (what, change, free) in states {
        sqlx::raw_sql(reset).execute(db.pool()).await.unwrap();
        compare(what, &change, free).await;
    }
    // Before migrations 0419 and 0473 a taken lane had no lease.
    sqlx::raw_sql(
        "UPDATE discord_send_admission SET in_flight = FALSE, indefinite = FALSE,
           hold_until_ms = 0, pending_settlement_generation = NULL;
         ALTER TABLE discord_send_admission DROP COLUMN pending_settlement_generation CASCADE,
           DROP COLUMN in_flight_since_ms CASCADE",
    )
    .execute(db.pool())
    .await
    .unwrap();
    compare("old table, free", "", true).await;
    compare("old table, taken", "in_flight = TRUE", false).await;
    db.close().await.unwrap();
}

/// The database cannot save the limit of a call that did not take the lane. No gate of
/// this process for the lane admits a call until the limit ends. Another lane is free.
#[tokio::test]
async fn a_limit_that_is_not_saved_holds_this_process_until_it_ends() {
    let (db, other_db) = tokio::join!(database(), database());
    let failing = db.independent_pool().await.unwrap();
    let gate = PgSendAdmission::new(failing.clone(), "fixture-token").unwrap();
    let at = || tokio::time::Instant::now() + Duration::from_secs(5);
    let permit = gate.check_until(at()).await.unwrap();
    failing.close().await;
    let limited = tokio::time::Instant::now();
    let limit = Duration::from_millis(1_500);
    let cooldown = SendCooldown::FiniteMs(limit.as_millis() as u64);
    permit
        .finish(two_bot_core::send_admission::LaneOutcome::Refused(Some(
            cooldown,
        )))
        .await
        .unwrap();

    let same = PgSendAdmission::new(db.pool().clone(), "Bot fixture-token").unwrap();
    assert!(matches!(same.admit().await, Err(AdmissionError::Blocked)));
    assert!(matches!(
        same.admit_until(at()).await,
        Err(AdmissionError::Blocked)
    ));
    assert!(matches!(
        same.admit_strict().await,
        Err(AdmissionError::Blocked)
    ));
    assert!(matches!(
        same.check_until(at()).await,
        Err(AdmissionError::Blocked)
    ));
    for (pool, token) in [
        (db.pool(), "another-token"),
        (other_db.pool(), "fixture-token"),
    ] {
        let other = PgSendAdmission::new(pool.clone(), token).unwrap();
        assert!(other.admit().await.is_ok());
    }
    assert!(
        limited.elapsed() < limit,
        "all of that was during the limit"
    );
    tokio::time::sleep_until(limited + limit).await;
    assert!(same.admit().await.is_ok(), "the limit is over");
    db.close().await.unwrap();
    other_db.close().await.unwrap();
}
