//! Receive-relative ACK and ordered-commit fences through real mock sockets.
use super::*;

async fn wait_response(mock: &MockRest, path: &str) -> crate::discord_test_common::RestResponse {
    tokio::time::timeout(DEADLINE, async {
        loop {
            if let Some(response) = mock
                .responses()
                .into_iter()
                .find(|response| response.path == path)
            {
                return response;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("response written to mock socket")
}

async fn lock_gateway(db: &TestDb) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut lock = db.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("gateway:{GUILD}:0"))
        .execute(&mut *lock)
        .await
        .unwrap();
    lock
}

async fn wait_unready(runner: &Runner) {
    tokio::time::timeout(Duration::from_secs(1), async {
        while *runner.state.read().await == GatewayState::Connected {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("ordered checkpoint SQL pending");
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn onboarding_gateway_ingress_overflow_fails_closed_and_cancels_pending_checkpoint() {
    let db = TestDb::exclusive().await;
    let mock = discord(Arc::new(AtomicBool::new(false)), PauseAt::PermissionRead).await;
    let result = bounded(async {
        let mut ws = gateway(false).await;
        let mut runner = spawn_onboarding(&db, &mock, &ws.mock.url, "legacy").await;
        assert_eq!(ws.mock.authentication().await["op"], 2);
        wait_sequence(&db.store, 1).await;
        let lock = lock_gateway(&db).await;
        ws.send(leave(2)).await;
        wait_unready(&runner).await;
        // One more than the bounded writer backlog (DISPATCH_BACKLOG) plus the
        // dispatch the writer already holds.
        for seq in 3..=(3 + crate::dispatch::DISPATCH_BACKLOG as u64 + 1) {
            ws.send(resumed(seq)).await;
        }
        let error = (&mut runner.task)
            .await
            .expect("owner must not panic")
            .expect_err("finite ingress must fail closed");
        assert!(error.to_string().contains("dispatch"));
        assert_ne!(*runner.state.read().await, GatewayState::Connected);
        lock.rollback().await.unwrap();
        assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 1);
        assert_eq!(
            db.count().await,
            0,
            "cancelled SQL cannot commit after lock release"
        );
        assert_eq!(count_jobs(&db).await, 0);
        assert!(mock.requests().is_empty());
    })
    .await;
    cleanup(db, Some(mock), result).await;
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn onboarding_gateway_cooperative_shutdown_drains_accepted_selection() {
    let db = TestDb::exclusive_with_pool_max(crate::gateway::FEATURE_POOL_MAX).await;
    let gateway_pool = db.independent_pool(crate::gateway::GATEWAY_POOL_MAX).await;
    let store = GatewaySessionStore::new(gateway_pool.clone(), GUILD.into(), 0)
        .with_resume_policy(db.store.resume_policy());
    let mock = discord(Arc::new(AtomicBool::new(false)), PauseAt::PermissionRead).await;
    let result = bounded(async {
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let mut ws = gateway(false).await;
        let mut runner = spawn_onboarding_with_store(
            &db,
            &mock,
            &ws.mock.url,
            "session",
            &store,
            Some(receiver),
        )
        .await;
        assert_eq!(ws.mock.authentication().await["op"], 2);
        wait_sequence(&store, 1).await;
        // Hold the writer behind the gateway lock: the accepted selection is
        // acknowledged and queued while its persistence waits on this lock.
        let lock = lock_gateway(&db).await;
        ws.send(component(2, "6202", "shutdown-test-token")).await;
        wait_unready(&runner).await;
        let callback_path = "/api/v10/interactions/6202/shutdown-test-token/callback";
        let response = wait_response(&mock, callback_path).await;
        assert_eq!(response.status, 204);
        // Cooperative shutdown must persist the queued accepted work instead of
        // discarding it at ingress closure.
        shutdown.send_replace(true);
        lock.rollback().await.unwrap();
        tokio::time::timeout(DEADLINE, &mut runner.task)
            .await
            .expect("shutdown drain")
            .unwrap()
            .unwrap();
        wait_sequence(&store, 2).await;
        wait_receipt(&db, 2, "completed").await;
        wait_request(
            &mock,
            "PATCH",
            "/api/v10/webhooks/1111/shutdown-test-token/messages/@original",
        )
        .await;
        drop(ws);
    })
    .await;
    cleanup(db, Some(mock), result).await;
}
