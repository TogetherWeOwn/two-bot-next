use std::time::Duration;
use two_bot_testsupport::pipeline_integrity::add_observer;
use two_bot_testsupport::TestDatabase;

#[tokio::test]
async fn observer_setup_failure_awaits_first_fixture_cleanup() {
    let raw = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
    let db = TestDatabase::create(&raw, &sqlx::migrate::Migrator::DEFAULT)
        .await
        .unwrap();
    let held = db.pool().acquire().await.unwrap();
    // A checked-out connection blocks verified close. A Drop-only cleanup
    // returns early here and can be lost when the main runtime shuts down.
    let mut cleanup = tokio::spawn(add_observer("invalid fixture URL", db));
    let premature = tokio::time::timeout(Duration::from_millis(20), &mut cleanup).await;
    drop(held);
    let (returned_early, outcome) = match premature {
        Ok(result) => (true, result.unwrap()),
        Err(_) => (false, cleanup.await.unwrap()),
    };
    assert!(
        !returned_early,
        "observer error returned before verified first-fixture cleanup"
    );
    assert!(outcome.is_err(), "invalid observer URL must still fail");
}
