//! Follow-ups to the heartbeat checkpoint refresh (#2918): a dispatch commit
//! never moves `updated_at` backwards, and a refresh whose COMMIT may have
//! reached the server never flushes late through a pooled connection.
use super::*;
use two_bot_cutover::gateway_session::GatewayJob;

fn later() -> std::time::Instant {
    std::time::Instant::now() + Duration::from_secs(10)
}

async fn commit(
    db: &TestDb,
    with_job: bool,
    session: &GatewaySession,
) -> Result<(DispatchAction, Option<i64>), sqlx::Error> {
    let job = with_job.then(|| GatewayJob {
        payload: "{}".into(),
        occurred_at_ms: session.updated_at_ms,
    });
    db.store
        .commit_dispatch_with_job(session, FunnelBatch::default(), job)
        .await
}

async fn stamp(db: &TestDb) -> GatewaySession {
    db.store.load().await.unwrap().expect("checkpoint kept")
}

/// An already-received dispatch commits after a heartbeat refresh. The same
/// session keeps the newer stamp, whichever upsert wrote it; a replacement
/// session starts from its own reception time.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_late_dispatch_commit_never_moves_the_stamp_backwards() {
    let db = TestDb::new().await;
    for (label, with_job) in [("funnel upsert", false), ("job upsert", true)] {
        db.store.clear().await.expect("clear");
        let now = two_bot_core::funnel::now_millis_for_test();
        let seed = GatewaySession {
            updated_at_ms: now - 10 * 60 * 1000,
            ..checkpoint(QUIET_SESSION, 42, RESUME_URL)
        };
        db.store
            .commit_dispatch(&seed, FunnelBatch::default())
            .await
            .expect("seed");
        // Received before the ACK, committed after the refresh.
        let received = GatewaySession {
            sequence: 43,
            updated_at_ms: now - 5_000,
            ..seed.clone()
        };
        let refreshed = GatewaySession {
            updated_at_ms: now,
            ..seed.clone()
        };
        assert!(db.store.touch(&refreshed, later()).await.expect(label));
        let (action, _) = commit(&db, with_job, &received).await.expect(label);
        assert_eq!(action, DispatchAction::Apply, "{label}");
        let row = stamp(&db).await;
        assert_eq!(row.sequence, 43, "{label}: the dispatch still commits");
        assert_eq!(row.updated_at_ms, now, "{label}: the stamp stays forward");

        // A newer reception time still moves the stamp forward.
        let newer = GatewaySession {
            sequence: 44,
            updated_at_ms: now + 1_000,
            ..seed.clone()
        };
        commit(&db, with_job, &newer).await.expect(label);
        assert_eq!(stamp(&db).await.updated_at_ms, now + 1_000, "{label}");

        // A replacement session keeps its own, earlier stamp.
        let replacement = GatewaySession {
            session_id: "replacement-session".into(),
            sequence: 50,
            updated_at_ms: now - 60_000,
            ..seed.clone()
        };
        commit(&db, with_job, &replacement).await.expect(label);
        let row = stamp(&db).await;
        assert_eq!(row.session_id, "replacement-session", "{label}");
        assert_eq!(row.updated_at_ms, now - 60_000, "{label}: new session");
    }
    db.close().await;
}

const QUIET_SESSION: &str = "quiet-session";
