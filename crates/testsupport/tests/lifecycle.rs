use std::time::Duration;
use two_bot_testsupport::{create_test_schema, template_database_name, TestDatabase};

async fn assert_statement_timeout(pool: &sqlx::PgPool) {
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(timeout, "5s");
    // The other transaction holds this row, so execution (not pool acquisition)
    // must fail with the server's query-cancelled code within the shared bound.
    let error = tokio::time::timeout(
        Duration::from_secs(8),
        sqlx::query("UPDATE fixture_rows SET value = 'blocked' WHERE id = 1").execute(pool),
    )
    .await
    .expect("statement timeout must bound a held-lock query")
    .expect_err("locked statement must time out");
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("57014")
    );
}

async fn process_database_count(pool: &sqlx::PgPool, prefix: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM pg_database WHERE starts_with(datname::text, $1)")
        .bind(prefix)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn concurrently_allocated_schemas_are_isolated(db: &TestDatabase) {
    let mut connection = db.pool().acquire().await.unwrap();
    let (a, b) = tokio::join!(
        create_test_schema(db.pool()),
        create_test_schema(&mut *connection),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a, b);

    let mut pools = Vec::new();
    for (schema, marker) in [(&a, 1), (&b, 2)] {
        let pool = db.pool_with_search_path(schema).await.unwrap();
        sqlx::query("CREATE TABLE fixture_probe (marker integer NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO fixture_probe VALUES ($1)")
            .bind(marker)
            .execute(&pool)
            .await
            .unwrap();
        pools.push(pool);
    }
    for (pool, marker) in pools.iter().zip([1, 2]) {
        let actual: Vec<i32> = sqlx::query_scalar("SELECT marker FROM fixture_probe")
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(actual, [marker]);
    }
}

#[tokio::test]
async fn databases_are_migrated_isolated_and_removed_even_after_setup_failure() {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(std::env::VarError::NotPresent) => return,
        Err(error) => panic!("invalid test bootstrap configuration: {error}"),
    };
    let migrations = sqlx::migrate!("./tests/migrations");
    let (a, b) = tokio::join!(
        TestDatabase::create(&url, &migrations),
        TestDatabase::create(&url, &migrations),
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_ne!(a.name(), b.name());
    concurrently_allocated_schemas_are_isolated(&a).await;
    let (migration_count,): (i64,) = sqlx::query_as("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(migration_count, 1);
    sqlx::query("INSERT INTO fixture_rows VALUES (1, 'only A')")
        .execute(a.pool())
        .await
        .unwrap();
    let peer = a.independent_pool().await.unwrap();
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM fixture_rows")
        .fetch_one(&peer)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM fixture_rows")
        .fetch_one(b.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);

    let mut lock = a.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM fixture_rows WHERE id = 1 FOR UPDATE")
        .execute(&mut *lock)
        .await
        .unwrap();
    tokio::join!(
        assert_statement_timeout(a.pool()),
        assert_statement_timeout(&peer),
    );
    lock.rollback().await.unwrap();
    // Leave the independent pool open: the fixture owns its teardown too.
    let a_name = a.name().to_owned();
    a.close().await.unwrap();
    assert!(peer.is_closed());
    let (exists,): (bool,) =
        sqlx::query_as("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(a_name)
            .fetch_one(b.pool())
            .await
            .unwrap();
    assert!(!exists);

    // Underscores and the PID separator are literal, not LIKE wildcards. Check
    // deliberately overlapping synthetic PIDs before counting real databases.
    let matches: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM (VALUES ('two_bot_test_12_ab_0'),
         ('two_bot_test_123_ab_0'), ('twoXbotXtestX12_ab_0')) AS names(name)
         WHERE starts_with(name, $1)",
    )
    .bind("two_bot_test_12_")
    .fetch_all(b.pool())
    .await
    .unwrap();
    assert_eq!(matches, ["two_bot_test_12_ab_0"]);
    // Count only this integration-test process, not concurrent suites.
    let prefix = format!("two_bot_test_{:x}_", std::process::id());
    let before = process_database_count(b.pool(), &prefix).await;
    let broken = sqlx::migrate!("./tests/broken_migrations");
    assert!(TestDatabase::create(&url, &broken).await.is_err());
    let after = process_database_count(b.pool(), &prefix).await;
    assert_eq!(before, after, "migration failure leaked a database");

    // Reproduce the eight-way lifecycle contention from the core store suite,
    // while leaving peer pools open. Teardown must remain verified, not skipped
    // or retried after the existing five-second SQL deadline.
    let mut creating = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let url = url.clone();
        creating.spawn(async move {
            let migrations = sqlx::migrate!("./tests/migrations");
            TestDatabase::create(&url, &migrations).await.unwrap()
        });
    }
    let mut fixtures = Vec::new();
    while let Some(result) = creating.join_next().await {
        fixtures.push(result.unwrap());
    }
    let mut prepared = Vec::new();
    for fixture in fixtures {
        let peer = fixture.independent_pool().await.unwrap();
        prepared.push((fixture, peer));
    }
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(prepared.len() + 1));
    let mut closing = tokio::task::JoinSet::new();
    for (fixture, peer) in prepared {
        let start = start.clone();
        closing.spawn(async move {
            start.wait().await;
            fixture.close().await.unwrap();
            assert!(peer.is_closed());
        });
    }
    start.wait().await;
    while let Some(result) = closing.join_next().await {
        result.unwrap();
    }
    assert_eq!(process_database_count(b.pool(), &prefix).await, before);

    // Explicit close is blocked on a checked-out connection. Abort its caller
    // after teardown starts, then release the connection; owned cleanup must
    // continue independently while this runtime remains alive.
    let b_name = b.name().to_owned();
    let pool = b.pool().clone();
    let held = pool.acquire().await.unwrap();
    let close = tokio::spawn(b.close());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !pool.is_closed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("close must start before cancellation");
    close.abort();
    assert!(close.await.unwrap_err().is_cancelled());
    drop(held);

    // A fresh fixture sees both old databases disappear. Its migration also
    // proves that teardown did not modify/drop the shared bootstrap database.
    let witness = TestDatabase::create(&url, &migrations).await.unwrap();
    // Allow the 10s admin acquisition plus the bounded 30s checkpoint teardown.
    tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
                    .bind(&b_name)
                    .fetch_one(witness.pool())
                    .await
                    .unwrap();
            if !exists {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cancelled caller must not leak its database");
    witness.close().await.unwrap();

    // Pin the setup CREATE delegate to the production 1s/2s backoff through
    // the public path: a session parked on template1 fails every CREATE
    // deterministically with 55006, and each attempt waits ~5s inside
    // Postgres, so the retried create takes ~18s versus ~5s single-attempt.
    // Fixtures clone this migrator's template (built by the phases above),
    // so park a session there too: the clone fails the same way and falls
    // back to the plain CREATE from template1 that this phase pins.
    // This stays a phase of the single lifecycle test so no concurrent
    // fixture CREATE can observe the parked session.
    let (head, _) = url
        .rsplit_once('/')
        .expect("bootstrap URL names a database");
    let parked = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{head}/template1"))
        .await
        .expect("park a session on template1");
    let template = template_database_name(&parked, &migrations)
        .await
        .expect("name the fixture template");
    let parked_template = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{head}/{template}"))
        .await
        .expect("park a session on the fixture template");
    let start = std::time::Instant::now();
    let error = match TestDatabase::create(&url, &migrations).await {
        Ok(fixture) => {
            fixture.close().await.unwrap();
            panic!("CREATE must fail while template1 is parked");
        }
        Err(error) => error,
    };
    let elapsed = start.elapsed();
    let state = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sqlx::Error>())
        .and_then(|failure| failure.as_database_error())
        .and_then(|database| database.code());
    assert_eq!(
        state.as_deref(),
        Some("55006"),
        "expected deterministic 55006 while template1 is parked, got: {error:#}"
    );
    // The clone fails first (about 18 s with retries), so only a bound past
    // that proves the fallback CREATE also ran its retry backoff.
    assert!(
        elapsed >= Duration::from_secs(30),
        "CREATE returned in {elapsed:?} without running the 1s/2s production retry backoff"
    );
    parked.close().await;
    parked_template.close().await;
    // Releasing template1 restores setup: the failure above was the parked
    // session, not the fixture path.
    TestDatabase::create(&url, &migrations)
        .await
        .expect("CREATE recovers after template1 is released")
        .close()
        .await
        .unwrap();
}
