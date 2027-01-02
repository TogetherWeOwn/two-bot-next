#![cfg(feature = "db")]

//! Durable go-live dedup ledger tests. Database cases run only against the
//! disposable `agent-testdb` container (see
//! `crates/core/tests/feeds_store.rs` for the connection-guard pattern);
//! the guard test below runs on every build.

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, Pool, Postgres};
use two_bot_core::stream_live_store::*;

/// Test-container-only connection guard: validate the EFFECTIVE parsed
/// options, because sqlx applies query-string overrides while parsing. A
/// Unix-socket override would divert setup/cleanup outside the disposable
/// container, so sockets are rejected outright, and the documented empty
/// test password is forced so an inherited `PGPASSWORD`/`.pgpass`
/// credential can never leak into test connections. The workspace bootstrap
/// database is accepted but never used: CI exports it for every suite, and
/// these tests connect to `agent_test` with an isolated schema.
fn test_options(url: &str) -> Result<PgConnectOptions, &'static str> {
    if url.contains('?') || url.contains('#') {
        return Err("invalid test URL");
    }
    let options = two_bot_core::database_tls::connect_options(
        url,
        two_bot_core::database_tls::TlsPolicy::LocalOnly,
    )
    .map_err(|_| "invalid test URL")?;
    if options.get_host() != "agent-testdb" || options.get_socket().is_some() {
        return Err("refusing non-test host");
    }
    if options.get_port() != 5432
        || options.get_username() != "agent_test"
        || !matches!(
            options.get_database(),
            Some("agent_test" | "two_bot_test_ci")
        )
        || options
            .to_url_lossy()
            .password()
            .is_some_and(|password| !password.is_empty())
    {
        return Err("refusing non-test database or credential");
    }
    Ok(options.password("").database("agent_test"))
}

#[test]
fn live_test_options_require_the_approved_container() {
    assert!(test_options("postgres://agent_test:@agent-testdb:5432/agent_test").is_ok());
    assert!(test_options("postgres://agent_test:@agent-testdb:5432/two_bot_test_ci").is_ok());
    assert_eq!(
        test_options("postgres://agent_test:@agent-testdb:5432/two_bot_test_ci")
            .unwrap()
            .get_database(),
        Some("agent_test")
    );
    assert!(test_options("postgres://agent_test@agent-testdb:5432/agent_test").is_ok());
    for url in [
        "postgres://agent_test@production.example/testdb",
        "postgres://agent_test:@agent-testdb.production.example/agent_test",
        "postgres://agent_test:@localhost/agent_test",
        "postgres://agent_test:@127.0.0.1/agent_test",
        "postgres://agent_test:@agent-testdb:5433/agent_test",
        "postgres://agent_test:@agent-testdb/agent_test?host=/var/run/postgresql",
        "postgres://agent_test:@agent-testdb/agent_test?port=5433",
        "postgres://agent_test:@agent-testdb/agent_test?sslmode=disable",
        "postgres://agent_test:@agent-testdb/agent_test#fragment",
        "postgres://other_user:@agent-testdb/agent_test",
        "postgres://agent_test:@agent-testdb/production",
        "postgres://agent_test:fixture-password@agent-testdb/agent_test",
    ] {
        assert!(
            test_options(url).is_err(),
            "unsafe test options were accepted"
        );
    }
}

async fn connect(schema: &str) -> Pool<Postgres> {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test database URL required");
    let options = test_options(&url).expect("only documented agent-testdb options are allowed");
    PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options.options([("search_path", schema)]))
        .await
        .expect("connect to test container")
}

async fn setup() -> (Pool<Postgres>, String) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let schema = format!(
        "stream_live_{}_{}_{}",
        std::process::id(),
        nonce,
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    assert!(safe_schema(&schema));
    let pool = connect("public").await;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let pool = connect(&schema).await;
    for migration in [
        "../../cutover/migrations/0440_stream_live_claims.sql",
        "../../cutover/migrations/0443_stream_live_send_started.sql",
    ] {
        if migration.ends_with("0440_stream_live_claims.sql") {
            sqlx::raw_sql(include_str!(
                "../../cutover/migrations/0440_stream_live_claims.sql"
            ))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::raw_sql(include_str!(
                "../../cutover/migrations/0440_stream_live_claims.sql"
            ))
            .execute(&pool)
            .await
            .unwrap();
        } else {
            sqlx::raw_sql(include_str!(
                "../../cutover/migrations/0443_stream_live_send_started.sql"
            ))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::raw_sql(include_str!(
                "../../cutover/migrations/0443_stream_live_send_started.sql"
            ))
            .execute(&pool)
            .await
            .unwrap();
        }
    }
    (pool, schema)
}

fn safe_schema(schema: &str) -> bool {
    schema.len() <= 63
        && schema.starts_with("stream_live_")
        && schema
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

async fn cleanup(pool: Pool<Postgres>, schema: &str) {
    assert!(safe_schema(schema));
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

/// Extract the ownership token from a winning claim, failing the test on
/// any other outcome.
fn claimed(outcome: ClaimOutcome) -> String {
    match outcome {
        ClaimOutcome::Claimed(token) => token.expose().clone(),
        other => panic!("expected Claimed, got {other:?}"),
    }
}

fn claim(key: &str) -> LiveClaim {
    LiveClaim {
        dedup_key: key.to_owned(),
        broadcaster_id: "123456".to_owned(),
        started_at: "2026-10-12T20:00:00Z".to_owned(),
        channel_id: "100000000000000003".to_owned(),
        content: "LIVE: test is live on Twitch!".to_owned(),
    }
}

#[tokio::test]
async fn claim_is_owned_once_then_in_flight() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x9e17bfa9a053696fu64);
    claimed(claim_live(&pool, &claim(&key)).await.expect("claim"));
    assert_eq!(
        claim_live(&pool, &claim(&key)).await.expect("retry"),
        ClaimOutcome::InFlight
    );
    let mut later = claim(&key);
    later.dedup_key = format!("{:064x}", 0xdeadbeefu64);
    later.started_at = "2026-10-19T20:00:00Z".to_owned();
    claimed(claim_live(&pool, &later).await.expect("new instant"));
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn failed_send_releases_the_claim_for_the_retry() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x9e17bfa9a053696fu64);
    let token = claimed(claim_live(&pool, &claim(&key)).await.expect("claim"));
    assert!(
        !release_live(&pool, &key, "stale-owner-token")
            .await
            .expect("release wrong token"),
        "releasing with a foreign token must report false"
    );
    assert!(release_live(&pool, &key, &token).await.expect("release"));
    let retry_token = claimed(claim_live(&pool, &claim(&key)).await.expect("retry"));
    assert_ne!(retry_token, token, "a fresh claim must mint a new token");
    assert!(
        !release_live(&pool, &format!("{:064x}", 0u64), &retry_token)
            .await
            .expect("release missing"),
        "releasing an unknown key must report false"
    );
    cleanup(pool, &schema).await;
}

async fn age_delivered(pool: &Pool<Postgres>, key: &str, days_ago: i64) {
    sqlx::query(
        "UPDATE stream_live_claims SET delivered_at = clock_timestamp() - make_interval(days => $2::int) WHERE dedup_key = $1",
    )
    .bind(key)
    .bind(days_ago as i32)
    .execute(pool)
    .await
    .unwrap();
}

async fn row_count(pool: &Pool<Postgres>, key: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM stream_live_claims WHERE dedup_key = $1")
        .bind(key)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn age_claim(pool: &Pool<Postgres>, key: &str, seconds_ago: i64) {
    sqlx::query(
        "UPDATE stream_live_claims SET claimed_at = clock_timestamp() - make_interval(secs => $2) WHERE dedup_key = $1",
    )
    .bind(key)
    .bind(seconds_ago as f64)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn fresh_claim_cannot_be_reclaimed() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x51e551u64);
    let token = claimed(claim_live(&pool, &claim(&key)).await.expect("claim"));
    assert_eq!(
        reclaim_stale_live(&pool, &claim(&key), STALE_CLAIM_LEASE_SECS)
            .await
            .expect("reclaim fresh"),
        ClaimOutcome::InFlight
    );
    assert_eq!(
        claim_live(&pool, &claim(&key)).await.expect("retry"),
        ClaimOutcome::InFlight
    );
    assert!(
        !mark_live_send_started(&pool, &key, "stale-owner-token")
            .await
            .expect("start wrong token"),
        "starting with a foreign token must report false"
    );
    assert!(mark_live_send_started(&pool, &key, &token)
        .await
        .expect("start"));
    assert_eq!(
        reclaim_stale_live(&pool, &claim(&key), STALE_CLAIM_LEASE_SECS)
            .await
            .expect("reclaim started"),
        ClaimOutcome::Duplicate
    );
    assert_eq!(
        claim_live(&pool, &claim(&key))
            .await
            .expect("retry started"),
        ClaimOutcome::Duplicate
    );
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn stale_unposted_claim_is_taken_over_atomically() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x57a1eu64);
    let old_token = claimed(claim_live(&pool, &claim(&key)).await.expect("claim"));
    age_claim(&pool, &key, STALE_CLAIM_LEASE_SECS + 60).await;
    let new_token = claimed(claim_live(&pool, &claim(&key)).await.expect("takeover"));
    assert_ne!(new_token, old_token, "takeover must rotate the claim token");
    assert!(
        !mark_live_send_started(&pool, &key, &old_token)
            .await
            .expect("start old owner"),
        "a stale owner must not start a taken-over claim"
    );
    assert!(
        !release_live(&pool, &key, &old_token)
            .await
            .expect("release old owner"),
        "a stale owner must not release a taken-over claim"
    );
    assert!(
        !mark_live_delivered(&pool, &key, &old_token, "100000000000000006")
            .await
            .expect("stamp old owner"),
        "a stale owner must not stamp a taken-over claim"
    );
    assert_eq!(
        reclaim_stale_live(&pool, &claim(&key), STALE_CLAIM_LEASE_SECS)
            .await
            .expect("second reclaim"),
        ClaimOutcome::InFlight
    );
    assert_eq!(
        claim_live(&pool, &claim(&key)).await.expect("retry"),
        ClaimOutcome::InFlight
    );
    assert!(mark_live_send_started(&pool, &key, &new_token)
        .await
        .expect("start"));
    assert!(
        mark_live_delivered(&pool, &key, &new_token, "100000000000000006")
            .await
            .expect("stamp")
    );
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn started_claim_is_never_reclaimed_even_when_stale() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x9ead1e55u64);
    let token = claimed(claim_live(&pool, &claim(&key)).await.expect("claim"));
    assert!(mark_live_send_started(&pool, &key, &token)
        .await
        .expect("start"));
    assert!(
        !mark_live_send_started(&pool, &key, &token)
            .await
            .expect("restart"),
        "send start must be idempotent"
    );
    assert!(
        !release_live(&pool, &key, &token)
            .await
            .expect("release started"),
        "a started row must survive release_live"
    );
    age_claim(&pool, &key, STALE_CLAIM_LEASE_SECS + 3600).await;
    assert_eq!(
        reclaim_stale_live(&pool, &claim(&key), STALE_CLAIM_LEASE_SECS)
            .await
            .expect("reclaim started"),
        ClaimOutcome::Duplicate
    );
    assert_eq!(
        claim_live(&pool, &claim(&key)).await.expect("retry"),
        ClaimOutcome::Duplicate
    );
    assert!(
        mark_live_delivered(&pool, &key, &token, "100000000000000006")
            .await
            .expect("late stamp")
    );
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn delivered_rows_are_never_reclaimed() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x9e17bfa9a053696fu64);
    let token = claimed(claim_live(&pool, &claim(&key)).await.expect("claim"));
    assert!(
        !mark_live_delivered(&pool, &key, "stale-owner-token", "100000000000000006")
            .await
            .expect("stamp wrong token"),
        "stamping with a foreign token must report false"
    );
    assert!(
        mark_live_delivered(&pool, &key, &token, "100000000000000006")
            .await
            .expect("stamp")
    );
    assert!(
        !release_live(&pool, &key, &token).await.expect("release"),
        "a delivered row must survive release"
    );
    assert!(
        !release_started_live(&pool, &key, &token)
            .await
            .expect("release started delivered"),
        "a delivered row must survive release_started_live"
    );
    assert_eq!(
        claim_live(&pool, &claim(&key)).await.expect("replay"),
        ClaimOutcome::Duplicate
    );
    assert!(
        !mark_live_delivered(&pool, &key, &token, "100000000000000007")
            .await
            .expect("restamp"),
        "a delivered row must not restamp"
    );
    age_claim(&pool, &key, STALE_CLAIM_LEASE_SECS + 3600).await;
    assert_eq!(
        reclaim_stale_live(&pool, &claim(&key), STALE_CLAIM_LEASE_SECS)
            .await
            .expect("reclaim delivered"),
        ClaimOutcome::Duplicate
    );
    assert!(
        !mark_live_send_started(&pool, &key, &token)
            .await
            .expect("start delivered"),
        "a delivered row must not start sending"
    );
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn started_send_that_provably_failed_releases_for_the_retry() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x5e1dfa11u64);
    let token = claimed(claim_live(&pool, &claim(&key)).await.expect("claim"));
    assert!(mark_live_send_started(&pool, &key, &token)
        .await
        .expect("start"));
    assert!(
        !release_live(&pool, &key, &token).await.expect("release"),
        "release_live must still refuse a started row"
    );
    assert!(
        !release_started_live(&pool, &key, "stale-owner-token")
            .await
            .expect("release started wrong token"),
        "releasing a started row with a foreign token must report false"
    );
    assert!(
        release_started_live(&pool, &key, &token)
            .await
            .expect("release started"),
        "a provably-unsent started row must release for its owner"
    );
    let retry_token = claimed(claim_live(&pool, &claim(&key)).await.expect("retry"));
    assert_ne!(retry_token, token, "a fresh claim must mint a new token");
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn reclaiming_a_missing_key_claims_it_fresh() {
    let (pool, schema) = setup().await;
    let key = format!("{:064x}", 0x9155119u64);
    claimed(
        reclaim_stale_live(&pool, &claim(&key), STALE_CLAIM_LEASE_SECS)
            .await
            .expect("reclaim missing"),
    );
    assert_eq!(
        claim_live(&pool, &claim(&key)).await.expect("retry"),
        ClaimOutcome::InFlight
    );
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn delivered_rows_expire_only_past_the_horizon_with_the_fence_intact() {
    let (pool, schema) = setup().await;
    const HORIZON_DAYS: i32 = 30;
    let old_delivered = format!("{:064x}", 0x0111u64);
    let fresh_delivered = format!("{:064x}", 0x0222u64);
    let old_started = format!("{:064x}", 0x0333u64);
    let old_claimed = format!("{:064x}", 0x0444u64);

    let token = claimed(
        claim_live(&pool, &claim(&old_delivered))
            .await
            .expect("claim old delivered"),
    );
    assert!(
        mark_live_delivered(&pool, &old_delivered, &token, "100000000000000011")
            .await
            .expect("stamp old delivered")
    );
    age_delivered(&pool, &old_delivered, (HORIZON_DAYS + 1).into()).await;
    let fresh_token = claimed(
        claim_live(&pool, &claim(&fresh_delivered))
            .await
            .expect("claim fresh delivered"),
    );
    assert!(
        mark_live_delivered(&pool, &fresh_delivered, &fresh_token, "100000000000000012")
            .await
            .expect("stamp fresh delivered")
    );
    let started_token = claimed(
        claim_live(&pool, &claim(&old_started))
            .await
            .expect("claim old started"),
    );
    assert!(mark_live_send_started(&pool, &old_started, &started_token)
        .await
        .expect("start old started"));
    age_claim(
        &pool,
        &old_started,
        (i64::from(HORIZON_DAYS) + 1) * 24 * 3600,
    )
    .await;
    claimed(
        claim_live(&pool, &claim(&old_claimed))
            .await
            .expect("claim old claimed"),
    );
    age_claim(
        &pool,
        &old_claimed,
        (i64::from(HORIZON_DAYS) + 1) * 24 * 3600,
    )
    .await;

    assert_eq!(
        count_expired_delivered_live(&pool, HORIZON_DAYS)
            .await
            .expect("count expired"),
        1,
        "only the stale delivered row is eligible"
    );
    assert_eq!(
        expire_delivered_live(&pool, HORIZON_DAYS)
            .await
            .expect("expire"),
        1,
        "exactly the eligible set is deleted"
    );
    assert_eq!(row_count(&pool, &old_delivered).await, 0);
    for key in [&fresh_delivered, &old_started, &old_claimed] {
        assert_eq!(
            row_count(&pool, key).await,
            1,
            "ineligible row must survive"
        );
    }
    assert_eq!(
        count_expired_delivered_live(&pool, HORIZON_DAYS)
            .await
            .expect("recount expired"),
        0,
        "a second run must find nothing eligible"
    );
    assert_eq!(
        claim_live(&pool, &claim(&fresh_delivered))
            .await
            .expect("retry fresh delivered"),
        ClaimOutcome::Duplicate
    );
    assert_eq!(
        claim_live(&pool, &claim(&old_started))
            .await
            .expect("retry old started"),
        ClaimOutcome::Duplicate
    );
    match claim_live(&pool, &claim(&old_claimed))
        .await
        .expect("retry old claimed")
    {
        ClaimOutcome::Claimed(_) => {}
        other => panic!("stale never-started claim must be taken over, got {other:?}"),
    }
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn an_old_offset_spelling_keeps_its_send_fence_and_lease() {
    let (pool, schema) = setup().await;
    let mut old = claim(&"a".repeat(64));
    old.started_at = "2026-10-12T22:00:00.000+02:00".into();
    let canonical = claim(&"b".repeat(64));
    let token = claimed(claim_live(&pool, &old).await.unwrap());
    assert_eq!(
        claim_live(&pool, &canonical).await.unwrap(),
        ClaimOutcome::InFlight
    );
    age_claim(&pool, &old.dedup_key, STALE_CLAIM_LEASE_SECS + 1).await;
    let new_token = claimed(claim_live(&pool, &canonical).await.unwrap());
    assert!(!mark_live_send_started(&pool, &old.dedup_key, &token)
        .await
        .unwrap());
    assert!(
        mark_live_send_started(&pool, &canonical.dedup_key, &new_token)
            .await
            .unwrap()
    );
    assert_eq!(
        claim_live(&pool, &old).await.unwrap(),
        ClaimOutcome::Duplicate
    );
    let mut later = claim(&"c".repeat(64));
    later.started_at = "2026-10-12T20:00:00.000000001Z".into();
    claimed(claim_live(&pool, &later).await.unwrap());
    cleanup(pool, &schema).await;
}

#[tokio::test]
async fn retry_of_started_unconfirmed_claim_warns_and_counts_while_delivered_stays_quiet() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl<'a> MakeWriter<'a> for Capture {
        type Writer = CaptureWriter;
        fn make_writer(&'a self) -> Self::Writer {
            CaptureWriter(Arc::clone(&self.0))
        }
    }
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("capture").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn suppressed_count() -> u64 {
        let text = two_bot_core::metrics::global().render(None);
        text.lines()
            .find_map(|line| {
                line.strip_prefix("two_bot_unconfirmed_posts_suppressed_total{kind=\"go_live\"} ")
                    .and_then(|value| value.parse::<u64>().ok())
            })
            .expect("go_live suppressed counter present")
    }

    let (pool, schema) = setup().await;
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let key_unconfirmed = "d".repeat(64);
    let token_unconfirmed = claimed(claim_live(&pool, &claim(&key_unconfirmed)).await.unwrap());
    assert!(
        mark_live_send_started(&pool, &key_unconfirmed, &token_unconfirmed)
            .await
            .unwrap()
    );
    let before = suppressed_count();
    assert_eq!(
        claim_live(&pool, &claim(&key_unconfirmed)).await.unwrap(),
        ClaimOutcome::Duplicate
    );
    assert!(suppressed_count() >= before + 1);
    let text = String::from_utf8_lossy(&capture.0.lock().expect("capture")).into_owned();
    let warn_line = text
        .lines()
        .find(|line| line.contains("WARN") && line.contains("unconfirmed_claim_suppressed"))
        .unwrap_or_else(|| panic!("expected unconfirmed_claim_suppressed WARN, got: {text}"));
    for forbidden in [
        "123456",
        "ourgamenight",
        "777",
        &key_unconfirmed,
        &token_unconfirmed,
    ] {
        assert!(
            !warn_line.contains(forbidden),
            "warn must not leak {forbidden}: {warn_line}"
        );
    }

    // A delivered row dedupes silently without incrementing or warning again.
    let key_delivered = "e".repeat(64);
    let mut delivered_claim = claim(&key_delivered);
    delivered_claim.started_at = "2026-10-12T20:05:00Z".into();
    let token_delivered = claimed(claim_live(&pool, &delivered_claim).await.unwrap());
    assert!(
        mark_live_send_started(&pool, &key_delivered, &token_delivered)
            .await
            .unwrap()
    );
    assert!(mark_live_delivered(
        &pool,
        &key_delivered,
        &token_delivered,
        "100000000000000099"
    )
    .await
    .unwrap());
    assert_eq!(
        claim_live(&pool, &delivered_claim).await.unwrap(),
        ClaimOutcome::Duplicate
    );
    let warns = String::from_utf8_lossy(&capture.0.lock().expect("capture"))
        .lines()
        .filter(|line| line.contains("unconfirmed_claim_suppressed"))
        .count();
    assert_eq!(warns, 1);

    cleanup(pool, &schema).await;
}
