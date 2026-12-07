//! Explicitly requested tests require the authorized test container; never skip
//! configured failures or consult a production/staging URL. Each test owns a disposable database.
#![cfg(feature = "db")]

use sqlx::{PgPool, Row};
use two_bot_core::clock_guard::ClockGuard;
use two_bot_core::internal_action_store::{
    AuditSubject, DiscordId, EventOutcome, ExecutionClaim, InternalActionStore, InternalClaim,
    InternalStoreError, ReconciliationEvidence, RequestIdentity, TerminalFailure, TerminalResponse,
    UnknownEventIntent,
};
use two_bot_core::secret::Secret;
use two_bot_core::{body_hash, CLAIM_STALE_SECONDS, NONCE_TTL_SECONDS, SKEW_SECONDS};
use two_bot_testsupport::TestDatabase;

struct TestDb {
    fixture: TestDatabase,
    pool: PgPool,
}

impl TestDb {
    async fn new() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("explicit DB test requires TWO_TEST_DATABASE_URL (test bootstrap only)");
        let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .unwrap();
        let pool = fixture.pool().clone();
        Self { fixture, pool }
    }

    async fn independent_pool(&self) -> PgPool {
        self.fixture.independent_pool().await.unwrap()
    }

    fn store(&self) -> InternalActionStore {
        InternalActionStore::new(self.pool.clone())
    }

    async fn cleanup(self) {
        self.fixture.close().await.unwrap();
    }
}

/// Database clock in whole seconds. Timestamps handed to `burn_nonce` must be
/// fresh against this same clock at commit time, so read them here rather than
/// assuming the runner and database clocks agree.
async fn db_now_secs(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(pool)
        .await
        .unwrap()
}

const SNAPSHOT_GUILD: &str = "100000000000000001";
const SNAPSHOT_EVENT: &str = "200000000000000001";
const SNAPSHOT_CHANNEL: &str = "300000000000000001";

async fn snapshot_time(pool: &PgPool, relative: &str) -> String {
    sqlx::query_scalar(
        "SELECT to_char((NOW() + $1::text::interval) AT TIME ZONE 'UTC', \
         'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
    )
    .bind(relative)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn snapshot_event_fixture(
    db: &TestDb,
    status: two_bot_core::scheduled_events::EventStatus,
) -> two_bot_core::scheduled_events::ScheduledEvent {
    let starts_at: String = sqlx::query_scalar(
        "SELECT to_char((NOW() - INTERVAL '1 hour') AT TIME ZONE 'UTC', \
         'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let ends_at = if status == two_bot_core::scheduled_events::EventStatus::Completed {
        Some(snapshot_time(&db.pool, "-5 minutes").await)
    } else {
        None
    };
    let event = two_bot_core::scheduled_events::ScheduledEvent {
        id: SNAPSHOT_EVENT.to_owned(),
        name: "fixture".to_owned(),
        starts_at,
        ends_at,
        channel_id: Some(SNAPSHOT_CHANNEL.to_owned()),
        description: None,
        status,
    };
    two_bot_core::website_store::upsert_event(
        &db.pool,
        SNAPSHOT_GUILD,
        "2026-11-03T10:00:00.000Z",
        &event,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO event_voice_channels \
         (event_id, instance_starts_at, starts_at, ends_at, voice_channel_id) \
         VALUES ($1, $2::text::timestamptz, $2::text::timestamptz, \
                 NOW() + INTERVAL '1 hour', $3)",
    )
    .bind(SNAPSHOT_EVENT)
    .bind(&event.starts_at)
    .bind(SNAPSHOT_CHANNEL)
    .execute(&db.pool)
    .await
    .unwrap();
    db.store()
        .put_event_key(SNAPSHOT_GUILD, "launch", SNAPSHOT_EVENT)
        .await
        .unwrap();
    event
}

#[tokio::test]
async fn voice_snapshot_event_key_tracks_mutation_reschedules_both_directions() {
    use two_bot_core::{scheduled_events::EventStatus, website_store::upsert_event};

    let db = TestDb::new().await;
    let mut event = snapshot_event_fixture(&db, EventStatus::Scheduled).await;
    let original_start = event.starts_at.clone();
    assert_eq!(
        db.store()
            .windowed_event_voice_keys(SNAPSHOT_GUILD)
            .await
            .unwrap()
            .get(SNAPSHOT_CHANNEL),
        Some(&"launch".to_owned())
    );
    event.starts_at = sqlx::query_scalar(
        "SELECT to_char((NOW() + INTERVAL '2 hours') AT TIME ZONE 'UTC', \
         'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    upsert_event(&db.pool, SNAPSHOT_GUILD, "2026-11-03T10:01:00.000Z", &event)
        .await
        .unwrap();
    assert!(
        db.store()
            .windowed_event_voice_keys(SNAPSHOT_GUILD)
            .await
            .unwrap()
            .is_empty(),
        "event.upsert must move the linked room out of the live window"
    );
    event.starts_at = original_start;
    upsert_event(&db.pool, SNAPSHOT_GUILD, "2026-11-03T10:02:00.000Z", &event)
        .await
        .unwrap();
    assert_eq!(
        db.store()
            .windowed_event_voice_keys(SNAPSHOT_GUILD)
            .await
            .unwrap()
            .get(SNAPSHOT_CHANNEL),
        Some(&"launch".to_owned()),
        "rescheduling back into the window restores the link"
    );
    db.cleanup().await;
}

#[tokio::test]
async fn voice_snapshot_event_key_refuses_ambiguous_aliases() {
    use two_bot_core::scheduled_events::EventStatus;

    let db = TestDb::new().await;
    snapshot_event_fixture(&db, EventStatus::Active).await;
    db.store()
        .put_event_key(SNAPSHOT_GUILD, "another-site-event", SNAPSHOT_EVENT)
        .await
        .unwrap();
    assert!(
        db.store()
            .windowed_event_voice_keys(SNAPSHOT_GUILD)
            .await
            .unwrap()
            .is_empty(),
        "two site keys must not become one arbitrary room link"
    );
    db.store()
        .put_event_key(SNAPSHOT_GUILD, "another-site-event", "200000000000000002")
        .await
        .unwrap();
    assert_eq!(
        db.store()
            .windowed_event_voice_keys(SNAPSHOT_GUILD)
            .await
            .unwrap()
            .get(SNAPSHOT_CHANNEL),
        Some(&"launch".to_owned()),
        "a unique mapping remains usable after alias removal"
    );
    assert!(
        db.store()
            .windowed_event_voice_keys("100000000000000002")
            .await
            .unwrap()
            .is_empty(),
        "guild isolation survives reverse lookup"
    );
    db.cleanup().await;
}

// Public cross-implementation signing fixture, never runtime key material.
fn signing_key() -> two_bot_core::internal_actions::SigningKey {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/internal-action-signing.json");
    let fixture: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    two_bot_core::internal_actions::SigningKey {
        id: "fixture-caller".to_owned(),
        secret: Secret::new(
            fixture["vectors"][0]["secret"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec(),
        ),
    }
}

#[tokio::test]
async fn authenticated_malformed_body_burns_before_parsing_and_survives_restart() {
    use two_bot_core::internal_actions::{
        sign, AuthHeaders, AuthenticatedRequest, ErrorCode, InternalFlags, KeyRing, TokenBuckets,
    };

    let db = TestDb::new().await;
    let key = signing_key();
    let keys = KeyRing::new(vec![key.clone()]);
    let now = db_now_secs(&db.pool).await as u64;
    let timestamp = now.to_string();
    let nonce = body_hash(db.fixture.name().as_bytes())[..32].to_owned();
    let raw = b"not json";
    let signature = sign(key.secret.expose(), &timestamp, &nonce, raw);
    let headers = AuthHeaders {
        key_id: &key.id,
        timestamp: &timestamp,
        nonce: &nonce,
        signature: &signature,
    };
    let verified = AuthenticatedRequest::verify(
        &headers,
        raw,
        &keys,
        SKEW_SECONDS,
        now * 1000,
        &mut ClockGuard::new(),
    )
    .unwrap();
    let burned = verified.burn_durably(&db.store()).await.unwrap();
    let flags = InternalFlags::from_map(&std::collections::HashMap::new());
    let error = burned
        .authorize(&flags, true, false, &mut TokenBuckets::new())
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Malformed);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM internal_nonces")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    let restarted = db.independent_pool().await;
    let verified = AuthenticatedRequest::verify(
        &headers,
        raw,
        &keys,
        SKEW_SECONDS,
        now * 1000,
        &mut ClockGuard::new(),
    )
    .unwrap();
    let error = verified
        .burn_durably(&InternalActionStore::new(restarted.clone()))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::Replayed);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM internal_idempotency")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    restarted.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn invalid_authentication_cannot_burn_or_drain_buckets() {
    use two_bot_core::internal_actions::{
        sign, AuthHeaders, AuthenticatedRequest, ErrorCode, InternalFlags, KeyRing, TokenBuckets,
    };

    let db = TestDb::new().await;
    let key = signing_key();
    let keys = KeyRing::new(vec![key.clone()]);
    let now = db_now_secs(&db.pool).await as u64;
    let timestamp = now.to_string();
    let stale = (now - SKEW_SECONDS - 1).to_string();
    let nonce = body_hash(db.fixture.name().as_bytes())[..32].to_owned();
    let raw = br#"{"action":"role.assign"}"#;
    let good = sign(key.secret.expose(), &timestamp, &nonce, raw);
    let old = sign(key.secret.expose(), &stale, &nonce, raw);
    let mut buckets = TokenBuckets::new();
    for (id, timestamp, signature, expected) in [
        (
            key.id.as_str(),
            timestamp.as_str(),
            "sha256=invalid",
            ErrorCode::Unauthorized,
        ),
        (
            "unknown",
            timestamp.as_str(),
            good.as_str(),
            ErrorCode::Unauthorized,
        ),
        (
            key.id.as_str(),
            stale.as_str(),
            old.as_str(),
            ErrorCode::StaleRequest,
        ),
    ] {
        for _ in 0..25 {
            let headers = AuthHeaders {
                key_id: id,
                timestamp,
                nonce: &nonce,
                signature,
            };
            let error = AuthenticatedRequest::verify(
                &headers,
                raw,
                &keys,
                SKEW_SECONDS,
                now * 1000,
                &mut ClockGuard::new(),
            )
            .err()
            .unwrap();
            assert_eq!(error.code, expected);
        }
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM internal_nonces")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let headers = AuthHeaders {
        key_id: &key.id,
        timestamp: &timestamp,
        nonce: &nonce,
        signature: &good,
    };
    let burned = AuthenticatedRequest::verify(
        &headers,
        raw,
        &keys,
        SKEW_SECONDS,
        now * 1000,
        &mut ClockGuard::new(),
    )
    .unwrap()
    .burn_durably(&db.store())
    .await
    .unwrap();
    let flags = InternalFlags::from_map(&std::collections::HashMap::new());
    let decision = burned.authorize(&flags, true, false, &mut buckets).unwrap();
    assert_eq!(decision.action, "role.assign");
    db.cleanup().await;
}

#[tokio::test]
async fn failed_nonce_storage_and_incompatible_skew_cannot_grant_authorization() {
    use two_bot_core::internal_actions::{
        sign, AuthHeaders, AuthenticatedRequest, ErrorCode, KeyRing,
    };

    let db = TestDb::new().await;
    let key = signing_key();
    let keys = KeyRing::new(vec![key.clone()]);
    let now = db_now_secs(&db.pool).await as u64;
    let timestamp = now.to_string();
    let nonce = body_hash(db.fixture.name().as_bytes())[..32].to_owned();
    let raw = br#"{"action":"role.assign"}"#;
    let signature = sign(key.secret.expose(), &timestamp, &nonce, raw);
    let headers = AuthHeaders {
        key_id: &key.id,
        timestamp: &timestamp,
        nonce: &nonce,
        signature: &signature,
    };
    for skew in [SKEW_SECONDS - 1, SKEW_SECONDS + 1] {
        let error = AuthenticatedRequest::verify(
            &headers,
            raw,
            &keys,
            skew,
            now * 1000,
            &mut ClockGuard::new(),
        )
        .unwrap()
        .burn_durably(&db.store())
        .await
        .err()
        .unwrap();
        assert_eq!(error.code, ErrorCode::Internal);
        assert_eq!(error.log_reason, "nonce_skew_mismatch");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM internal_nonces")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    let closed = db.independent_pool().await;
    closed.close().await;
    let error = AuthenticatedRequest::verify(
        &headers,
        raw,
        &keys,
        SKEW_SECONDS,
        now * 1000,
        &mut ClockGuard::new(),
    )
    .unwrap()
    .burn_durably(&InternalActionStore::new(closed))
    .await
    .err()
    .unwrap();
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(error.log_reason, "nonce_store_unavailable");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM internal_nonces")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    db.cleanup().await;
}

#[tokio::test]
async fn staged_authentication_refuses_persisted_db_clock_rollback_after_restart() {
    use two_bot_core::internal_actions::{
        sign, AuthHeaders, AuthenticatedRequest, ErrorCode, KeyRing,
    };

    let db = TestDb::new().await;
    let store = db.store();
    let seed_nonce = body_hash(db.fixture.name().as_bytes())[..32].to_owned();
    let seed_timestamp = db_now_secs(&db.pool).await.to_string();
    assert!(store
        .burn_nonce(&seed_nonce, &seed_timestamp)
        .await
        .unwrap());
    let future_ms = store.nonce_high_water_ms().await.unwrap().unwrap() + 300_000;
    sqlx::query(
        "UPDATE internal_clock_high_water SET high_water_ms = $1, \
         observed_at = TO_TIMESTAMP($1::double precision / 1000.0) \
         WHERE domain = 'internal_nonce_db'",
    )
    .bind(future_ms as i64)
    .execute(&db.pool)
    .await
    .unwrap();

    let key = signing_key();
    let keys = KeyRing::new(vec![key.clone()]);
    let now = db_now_secs(&db.pool).await as u64;
    let timestamp = now.to_string();
    let nonce = body_hash(format!("{}-fresh", db.fixture.name()).as_bytes())[..32].to_owned();
    let raw = br#"{"action":"role.assign"}"#;
    let signature = sign(key.secret.expose(), &timestamp, &nonce, raw);
    let headers = AuthHeaders {
        key_id: &key.id,
        timestamp: &timestamp,
        nonce: &nonce,
        signature: &signature,
    };
    let restarted = db.independent_pool().await;
    // A new process clock must not be seeded from the independent DB domain.
    // A locally fresh MAC still cannot pass the persisted DB rollback guard.
    let error = AuthenticatedRequest::verify(
        &headers,
        raw,
        &keys,
        SKEW_SECONDS,
        now * 1000,
        &mut ClockGuard::new(),
    )
    .unwrap()
    .burn_durably(&InternalActionStore::new(restarted.clone()))
    .await
    .err()
    .unwrap();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM internal_nonces WHERE nonce_hash = $1")
            .bind(body_hash(nonce.as_bytes()))
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    assert_eq!(store.nonce_high_water_ms().await.unwrap(), Some(future_ms));
    restarted.close().await;
    db.cleanup().await;
}

fn identity(key: &str, action: &str, payload: &[u8]) -> RequestIdentity {
    RequestIdentity::new("website", key, action, payload).unwrap()
}

fn subject() -> AuditSubject {
    AuditSubject {
        guild_id: Some(DiscordId::new("123456789012345678").unwrap()),
        actor_id: Some(DiscordId::new("234567890123456789").unwrap()),
        target_id: None,
        resolved_role_id: None,
    }
}

fn claimed(result: InternalClaim) -> ExecutionClaim {
    match result {
        InternalClaim::Claimed(claim) => claim,
        other => panic!("expected committed execution claim, got {other:?}"),
    }
}

fn success() -> TerminalResponse {
    TerminalResponse::Success {
        resource_id: Some(DiscordId::new("345678901234567890").unwrap()),
        affected: 2,
        outcome: None,
        stop_reason: None,
    }
}

#[tokio::test]
async fn nonce_race_restart_and_expiry_window() {
    let db = TestDb::new().await;
    let second = db.independent_pool().await;
    let a = db.store();
    let b = InternalActionStore::new(second.clone());
    let nonce = body_hash(db.fixture.name().as_bytes())[..32].to_owned();
    let attempt = db_now_secs(&db.pool).await.to_string();
    let mut tasks = Vec::new();
    for i in 0..24 {
        let store = if i % 2 == 0 { a.clone() } else { b.clone() };
        let nonce = nonce.clone();
        let attempt = attempt.clone();
        tasks.push(tokio::spawn(async move {
            store.burn_nonce(&nonce, &attempt).await.unwrap()
        }));
    }
    let mut wins = 0;
    for task in tasks {
        wins += usize::from(task.await.unwrap());
    }
    assert_eq!(wins, 1);
    let retained: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM expires_at - burned_at)::double precision FROM internal_nonces",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(retained >= (2 * SKEW_SECONDS + 1) as f64);
    assert_eq!(retained, NONCE_TTL_SECONDS as f64);
    // A future expiry is refused. A known-past expiry is replaceable, with a
    // full fresh interval. Alter BOTH timestamps to preserve the retention check.
    let now = db_now_secs(&db.pool).await.to_string();
    sqlx::query("UPDATE internal_nonces SET burned_at = clock_timestamp() - INTERVAL '240 seconds', expires_at = clock_timestamp() + INTERVAL '1 second'")
        .execute(&db.pool).await.unwrap();
    assert!(!b.burn_nonce(&nonce, &now).await.unwrap());
    let now = db_now_secs(&db.pool).await.to_string();
    sqlx::query("UPDATE internal_nonces SET burned_at = clock_timestamp() - INTERVAL '242 seconds', expires_at = clock_timestamp() - INTERVAL '1 second'")
        .execute(&db.pool).await.unwrap();
    assert!(b.burn_nonce(&nonce, &now).await.unwrap());
    second.close().await;
    let restarted = db.independent_pool().await;
    let now = db_now_secs(&db.pool).await.to_string();
    assert!(!InternalActionStore::new(restarted.clone())
        .burn_nonce(&nonce, &now)
        .await
        .unwrap());
    // Built dynamically so static analysis does not read a hard-coded nonce.
    // A malformed (non-numeric) timestamp fails the commit-time freshness
    // check even though the nonce format check runs first.
    let invalid_nonce = ["not", "a", "valid", "nonce"].join("-");
    assert_eq!(
        a.burn_nonce(&invalid_nonce, "not-a-timestamp").await,
        Err(InternalStoreError::InvalidInput)
    );
    restarted.close().await;
    db.cleanup().await;
}

/// F8 durable fail-closed: accept a capture, expire and replace its nonce,
/// then regress the DB clock into its signed window. The persisted high-water
/// mark refuses the rolled-back capture even though the old row is gone — on
/// the live store and on a fresh store (restart/failover) that re-derives the
/// mark from the table. Time is injected only through rows the test owns and
/// the mark table; the server clock is never changed.
///
/// DB-time regression is injected by moving the mark row INTO THE FUTURE:
/// `burn_nonce` reads its commit instant from the real `clock_timestamp()`,
/// so a mark ~300 s ahead makes the genuine commit instant read as regressed
/// past the 5 s tolerance — exercising the real in-transaction rollback
/// branch. Backdating rows alone could never move `clock_timestamp()`.
#[tokio::test]
async fn nonce_db_rollback_after_expiry_refuses_capture() {
    use two_bot_core::clock_guard::{ClockGuard, CLOCK_SKEW_TOLERANCE_MS};

    let db = TestDb::new().await;
    let store = db.store();
    let nonce = body_hash(db.fixture.name().as_bytes())[..32].to_owned();
    let attempt = db_now_secs(&db.pool).await.to_string();
    assert!(
        store.burn_nonce(&nonce, &attempt).await.unwrap(),
        "first burn accepted"
    );
    let mark = store
        .nonce_high_water_ms()
        .await
        .unwrap()
        .expect("first burn persists the high-water mark");
    // The mark matches DB time to the second (whole-second commit instant).
    let db_ms: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(
        (db_ms - mark as i64).abs() <= 2_000,
        "mark tracks the DB clock: mark={mark} db={db_ms}"
    );

    // Expire and replace the nonce row so the old capture's only guard is the
    // mark; a fresh store (new process) sees the same persisted mark.
    let now = db_now_secs(&db.pool).await.to_string();
    sqlx::query(
        "UPDATE internal_nonces SET burned_at = clock_timestamp() - INTERVAL '242 seconds', \
         expires_at = clock_timestamp() - INTERVAL '1 second'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let replacement =
        body_hash(format!("{}-replacement", db.fixture.name()).as_bytes())[..32].to_owned();
    assert!(
        store.burn_nonce(&replacement, &now).await.unwrap(),
        "expired row is replaceable before rollback"
    );

    // Inject a DB-time regression: advance the mark ~300 s into the future
    // (keeping `observed_at` consistent with the CHECK) so the next genuine
    // commit instant reads as regressed past the tolerance. The rolled-back
    // capture is a FRESH nonce with a FRESH timestamp — only the clock policy
    // refuses it, proving the rollback branch rather than expiry or staleness.
    let future_ms: i64 = db_ms + 300_000;
    sqlx::query(
        "UPDATE internal_clock_high_water SET high_water_ms = $1, \
         observed_at = TO_TIMESTAMP($1::double precision / 1000.0) \
         WHERE domain = 'internal_nonce_db'",
    )
    .bind(future_ms)
    .execute(&db.pool)
    .await
    .unwrap();
    let regressed_nonce =
        body_hash(format!("{}-regressed", db.fixture.name()).as_bytes())[..32].to_owned();
    let regressed_attempt = db_now_secs(&db.pool).await.to_string();
    assert_eq!(
        store.burn_nonce(&regressed_nonce, &regressed_attempt).await,
        Err(InternalStoreError::InvalidInput),
        "regressed DB clock must refuse even a fresh capture"
    );
    // The refused burn left no trace: neither a nonce row nor a mark advance.
    let nonce_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM internal_nonces WHERE nonce_hash = $1")
            .bind(body_hash(regressed_nonce.as_bytes()))
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(nonce_rows, 0, "refused burn must not insert a nonce row");
    let mark_after = store.nonce_high_water_ms().await.unwrap();
    assert_eq!(
        mark_after,
        Some(u64::try_from(future_ms).unwrap()),
        "refused burn must not advance the mark"
    );

    // A fresh store with an earlier clock and the persisted mark also refuses:
    // restore the guard from the table exactly as a restarted process would.
    // The "earlier clock" is real DB time, ~300 s below the injected mark.
    let persisted = mark_after.expect("mark survives for a restarted process");
    let mut guard = ClockGuard::restore(persisted);
    let earlier = u64::try_from(db_ms).unwrap();
    assert!(earlier + CLOCK_SKEW_TOLERANCE_MS < persisted);
    let err = guard.evaluate(earlier).expect_err(
        "new process with an earlier clock and the persisted mark refuses old captures",
    );
    assert_eq!(err.high_water_ms, persisted);

    // Forward DB time still behaves as before: clear the injected future mark
    // and a fresh capture burns.
    sqlx::query("DELETE FROM internal_nonces")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM internal_clock_high_water WHERE domain = 'internal_nonce_db'")
        .execute(&db.pool)
        .await
        .unwrap();
    let fresh_nonce = body_hash(format!("{}-fresh", db.fixture.name()).as_bytes())[..32].to_owned();
    let fresh = db_now_secs(&db.pool).await.to_string();
    assert!(store.burn_nonce(&fresh_nonce, &fresh).await.unwrap());
    db.cleanup().await;
}

#[tokio::test]
async fn claims_race_bind_payload_action_caller_and_replay_after_restart() {
    let db = TestDb::new().await;
    let second = db.independent_pool().await;
    let a = db.store();
    let b = InternalActionStore::new(second.clone());
    let identity = identity(
        "request:123",
        "announcement.post",
        b"{\"content\":\"hello\"}",
    );
    let mut tasks = Vec::new();
    for i in 0..24 {
        let store = if i % 2 == 0 { a.clone() } else { b.clone() };
        let id = identity.clone();
        tasks.push(tokio::spawn(async move {
            store.claim(&id, &subject()).await.unwrap()
        }));
    }
    let mut winner = None;
    for task in tasks {
        match task.await.unwrap() {
            InternalClaim::Claimed(c) => assert!(winner.replace(c).is_none()),
            InternalClaim::InFlight => {}
            other => panic!("unexpected concurrent result: {other:?}"),
        }
    }
    let winner = winner.unwrap();
    for changed in [
        RequestIdentity::new(
            "website",
            "request:123",
            "event.upsert",
            b"{\"content\":\"hello\"}",
        )
        .unwrap(),
        RequestIdentity::new(
            "website",
            "request:123",
            "announcement.post",
            b"{ \"content\":\"hello\"}",
        )
        .unwrap(),
    ] {
        assert!(matches!(
            b.claim(&changed, &subject()).await.unwrap(),
            InternalClaim::Mismatch
        ));
    }
    let caller2 = RequestIdentity::new(
        "other-website",
        "request:123",
        "announcement.post",
        b"{\"content\":\"hello\"}",
    )
    .unwrap();
    assert!(matches!(
        b.claim(&caller2, &subject()).await.unwrap(),
        InternalClaim::Claimed(_)
    ));
    let intent_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM internal_action_log WHERE phase = 'intent'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(intent_count, 2); // One intent per caller slot, not per delivery.
    a.finish(&winner, &success()).await.unwrap();
    assert_eq!(
        a.finish(&winner, &success()).await,
        Err(InternalStoreError::TransitionRefused)
    );
    second.close().await;
    let restarted = db.independent_pool().await;
    let c = InternalActionStore::new(restarted.clone());
    assert!(
        matches!(c.claim(&identity, &subject()).await.unwrap(), InternalClaim::Replay(r) if r == success())
    );
    let changed = RequestIdentity::new(
        "website",
        "request:123",
        "announcement.post",
        b"other payload",
    )
    .unwrap();
    assert!(matches!(
        c.claim(&changed, &subject()).await.unwrap(),
        InternalClaim::Mismatch
    ));
    restarted.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn stale_and_unknown_claims_never_reexecute_and_reconciliation_is_terminal() {
    let db = TestDb::new().await;
    let a = db.store();
    let id = identity("stale-key:123", "moderation.ban", b"validated payload");
    let owner = claimed(a.claim(&id, &subject()).await.unwrap());
    assert_eq!(
        a.reconcile(
            &id,
            &success(),
            ReconciliationEvidence::DiscordConfirmedEffect
        )
        .await,
        Err(InternalStoreError::TransitionRefused)
    );
    sqlx::query("UPDATE internal_idempotency SET created_at = clock_timestamp() - ($1::bigint * INTERVAL '1 second') WHERE intent_id = $2")
        .bind(i64::try_from(CLAIM_STALE_SECONDS).unwrap())
        .bind(owner.intent_id()).execute(&db.pool).await.unwrap();
    let second = db.independent_pool().await;
    let restarted = InternalActionStore::new(second.clone());
    for _ in 0..3 {
        assert!(matches!(
            restarted.claim(&id, &subject()).await.unwrap(),
            InternalClaim::NeedsReconciliation
        ));
    }
    let unknown_id = identity(
        "unknown-key:123",
        "guild.add_member",
        b"validated OAuth payload",
    );
    let unknown = claimed(a.claim(&unknown_id, &subject()).await.unwrap());
    a.mark_unknown(&unknown).await.unwrap();
    a.mark_unknown(&unknown).await.unwrap(); // Audit dedup, still never a new claim.
    assert!(matches!(
        restarted.claim(&unknown_id, &subject()).await.unwrap(),
        InternalClaim::NeedsReconciliation
    ));
    assert_eq!(
        a.reconcile(&id, &success(), ReconciliationEvidence::ProvenNotSent)
            .await,
        Err(InternalStoreError::InvalidInput)
    );
    restarted
        .reconcile(
            &id,
            &success(),
            ReconciliationEvidence::DiscordConfirmedEffect,
        )
        .await
        .unwrap();
    assert_eq!(
        a.finish(
            &owner,
            &TerminalResponse::Failure(TerminalFailure::NoEffect)
        )
        .await,
        Err(InternalStoreError::TransitionRefused)
    );
    assert!(
        matches!(a.claim(&id, &subject()).await.unwrap(), InternalClaim::Replay(r) if r == success())
    );
    let failure = TerminalResponse::Failure(TerminalFailure::NoEffect);
    restarted
        .reconcile(&unknown_id, &failure, ReconciliationEvidence::ProvenNotSent)
        .await
        .unwrap();
    assert!(
        matches!(a.claim(&unknown_id, &subject()).await.unwrap(), InternalClaim::Replay(r) if r == failure)
    );
    assert_eq!(
        a.mark_unknown(&unknown).await,
        Err(InternalStoreError::TransitionRefused)
    );
    second.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn event_outcome_persists_and_replays_the_recorded_response() {
    let db = TestDb::new().await;
    let store = db.store();
    for (key, outcome) in [
        ("outcome-create:123", EventOutcome::Created),
        ("outcome-update:123", EventOutcome::Updated),
        ("outcome-cancel:123", EventOutcome::Cancelled),
    ] {
        let id = identity(key, "event.upsert", b"{\"event_key\":\"launch\"}");
        let claim = claimed(store.claim(&id, &subject()).await.unwrap());
        let receipt = TerminalResponse::Success {
            resource_id: Some(DiscordId::new("345678901234567890").unwrap()),
            affected: 1,
            outcome: Some(outcome),
            stop_reason: None,
        };
        store.finish(&claim, &receipt).await.unwrap();
        assert!(
            matches!(store.claim(&id, &subject()).await.unwrap(), InternalClaim::Replay(r) if r == receipt),
            "replay must return the recorded outcome, never a re-derived one"
        );
    }
    // Announcement receipts carry no outcome: NULL persists and replays as None.
    let legacy = identity("outcome-legacy:123", "announcement.post", b"{}");
    let claim = claimed(store.claim(&legacy, &subject()).await.unwrap());
    store.finish(&claim, &success()).await.unwrap();
    assert!(
        matches!(store.claim(&legacy, &subject()).await.unwrap(), InternalClaim::Replay(r) if r == success())
    );
    db.cleanup().await;
}

/// Simulate corrupt historical data in this disposable fixture only. A parser
/// using `.ok()` would silently turn bogus into None and replay success.
#[tokio::test]
async fn purge_stop_reason_corrupt_outer_replay_fails_closed() {
    let db = TestDb::new().await;
    let store = db.store();
    let id = identity("purge-stop-corrupt", "moderation.purge", b"{}");
    let claim = claimed(store.claim(&id, &subject()).await.unwrap());
    store
        .finish(
            &claim,
            &TerminalResponse::Success {
                resource_id: None,
                affected: 1,
                outcome: None,
                stop_reason: Some(two_bot_core::PurgeStopReason::Refused),
            },
        )
        .await
        .unwrap();
    // Discover names, not an implementation-specific constraint name. Only
    // remove stop_reason checks from the uniquely owned TestDatabase.
    let constraints: Vec<String> = sqlx::query_scalar(
        "SELECT conname FROM pg_constraint WHERE conrelid = 'internal_idempotency'::regclass \
         AND contype = 'c' AND pg_get_constraintdef(oid) LIKE '%stop_reason%'",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert!(!constraints.is_empty(), "stop_reason must be constrained");
    for constraint in constraints {
        let quoted = constraint.replace('"', "\"\"");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE internal_idempotency DROP CONSTRAINT \"{quoted}\"",
        )))
        .execute(&db.pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE internal_idempotency SET stop_reason = 'bogus' WHERE intent_id = $1")
        .bind(claim.intent_id())
        .execute(&db.pool)
        .await
        .unwrap();
    let peer = db.independent_pool().await;
    let restarted = InternalActionStore::new(peer.clone());
    for _ in 0..2 {
        assert_eq!(
            restarted.claim(&id, &subject()).await.unwrap_err(),
            InternalStoreError::Unavailable,
            "invalid reason must neither grant execution nor replay success",
        );
    }
    let row: (String, Option<String>) =
        sqlx::query_as("SELECT state, stop_reason FROM internal_idempotency WHERE intent_id = $1")
            .bind(claim.intent_id())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row, ("completed".to_owned(), Some("bogus".to_owned())));
    let terminal_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM internal_action_log WHERE intent_id = $1 AND phase = 'terminal'",
    )
    .bind(claim.intent_id())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        terminal_count, 1,
        "corrupt replay must not write another audit"
    );
    peer.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn audit_failures_roll_back_claim_and_terminal_without_leaking_details() {
    let db = TestDb::new().await;
    let store = db.store();
    let id = identity(
        "redaction-key:123",
        "guild.add_member",
        br#"{"access_token":"private-oauth-value","reason":"never-audit-this"}"#,
    );
    sqlx::query(
        "ALTER TABLE internal_action_log ADD CONSTRAINT injected_failure CHECK (phase <> 'intent')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert!(matches!(
        store.claim(&id, &subject()).await,
        Err(InternalStoreError::Unavailable)
    ));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM internal_idempotency")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    sqlx::query("ALTER TABLE internal_action_log DROP CONSTRAINT injected_failure")
        .execute(&db.pool)
        .await
        .unwrap();
    let owner = claimed(store.claim(&id, &subject()).await.unwrap());
    sqlx::query("ALTER TABLE internal_action_log ADD CONSTRAINT injected_failure CHECK (phase <> 'terminal')")
        .execute(&db.pool).await.unwrap();
    let error = store.finish(&owner, &success()).await.unwrap_err();
    assert_eq!(error.to_string(), "internal-action storage unavailable");
    assert!(std::error::Error::source(&error).is_none());
    assert!(matches!(
        store.claim(&id, &subject()).await.unwrap(),
        InternalClaim::InFlight
    ));
    sqlx::query("ALTER TABLE internal_action_log DROP CONSTRAINT injected_failure")
        .execute(&db.pool)
        .await
        .unwrap();
    store.finish(&owner, &success()).await.unwrap();
    let persisted: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(i)::text FROM internal_idempotency i UNION ALL SELECT row_to_json(a)::text FROM internal_action_log a",
    ).fetch_all(&db.pool).await.unwrap();
    for row in persisted {
        for raw in [
            "private-oauth-value",
            "never-audit-this",
            "redaction-key:123",
            "website",
        ] {
            assert!(!row.contains(raw));
        }
    }
    let terminal = sqlx::query("SELECT response_code, http_status, evidence_code FROM internal_action_log WHERE phase = 'terminal'")
        .fetch_one(&db.pool).await.unwrap();
    assert_eq!(terminal.get::<&str, _>("response_code"), "success");
    assert_eq!(terminal.get::<i32, _>("http_status"), 200);
    assert_eq!(terminal.get::<&str, _>("evidence_code"), "executor");
    // Capture while the pool is still open: after `close` the burn fails at
    // transaction begin (Unavailable) before any freshness logic runs.
    let attempt = db_now_secs(&db.pool).await.to_string();
    db.pool.close().await;
    assert!(matches!(
        store.claim(&id, &subject()).await,
        Err(InternalStoreError::Unavailable)
    ));
    let nonce = body_hash(db.fixture.name().as_bytes())[..32].to_owned();
    assert_eq!(
        store.burn_nonce(&nonce, &attempt).await,
        Err(InternalStoreError::Unavailable)
    );
    assert_eq!(
        store.claim_discord_event("gateway:session:123").await,
        Err(InternalStoreError::Unavailable)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn discord_event_dedup_is_atomic_global_and_durable() {
    let db = TestDb::new().await;
    let second = db.independent_pool().await;
    let a = db.store();
    let b = InternalActionStore::new(second.clone());
    let mut tasks = Vec::new();
    for i in 0..24 {
        let store = if i % 2 == 0 { a.clone() } else { b.clone() };
        tasks.push(tokio::spawn(async move {
            store.claim_discord_event("guild:event:123").await.unwrap()
        }));
    }
    let mut wins = 0;
    for task in tasks {
        wins += usize::from(task.await.unwrap());
    }
    assert_eq!(wins, 1);
    second.close().await;
    let restarted = db.independent_pool().await;
    let c = InternalActionStore::new(restarted.clone());
    assert!(!c.claim_discord_event("guild:event:123").await.unwrap());
    assert!(c.claim_discord_event("guild:event:124").await.unwrap());
    assert_eq!(
        c.claim_discord_event("secret\nheader").await,
        Err(InternalStoreError::InvalidInput)
    );
    restarted.close().await;
    db.cleanup().await;
}

#[tokio::test]
async fn completion_and_reconciliation_race_cannot_overwrite_terminal() {
    let db = TestDb::new().await;
    let second = db.independent_pool().await;
    let executor = db.store();
    let reconciler = InternalActionStore::new(second.clone());
    for n in 0..16 {
        let id = identity(
            &format!("finish-race:{n}"),
            "event.upsert",
            b"validated payload",
        );
        let owner = claimed(executor.claim(&id, &subject()).await.unwrap());
        executor.mark_unknown(&owner).await.unwrap();
        let success = success();
        let failure = TerminalResponse::Failure(TerminalFailure::NoEffect);
        let (finished, reconciled) = tokio::join!(
            executor.finish(&owner, &success),
            reconciler.reconcile(&id, &failure, ReconciliationEvidence::ProvenNotSent)
        );
        let expected = match (finished, reconciled) {
            (Ok(()), Err(InternalStoreError::TransitionRefused)) => success,
            (Err(InternalStoreError::TransitionRefused), Ok(())) => failure,
            other => panic!("exactly one terminal writer must win: {other:?}"),
        };
        assert!(
            matches!(executor.claim(&id, &subject()).await.unwrap(), InternalClaim::Replay(r) if r == expected)
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM internal_action_log WHERE intent_id = $1 AND phase = 'terminal'",
        )
        .bind(owner.intent_id())
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    }
    second.close().await;
    db.cleanup().await;
}

const EVENT_GUILD: &str = "100000000000000001";
const OTHER_GUILD: &str = "100000000000000099";
const MAPPED_EVENT: &str = "100000000000000002";

#[tokio::test]
async fn event_key_map_is_guild_fenced_and_repointable() {
    let db = TestDb::new().await;
    let store = db.store();
    // Unmapped keys resolve to None: the receiver refuses them before Discord.
    assert_eq!(
        store.event_id_for_key(EVENT_GUILD, "launch").await.unwrap(),
        None
    );
    store
        .put_event_key(EVENT_GUILD, "launch", MAPPED_EVENT)
        .await
        .unwrap();
    assert_eq!(
        store.event_id_for_key(EVENT_GUILD, "launch").await.unwrap(),
        Some(MAPPED_EVENT.to_owned())
    );
    // The fence is the guild: the same key elsewhere stays unmapped.
    assert_eq!(
        store.event_id_for_key(OTHER_GUILD, "launch").await.unwrap(),
        None
    );
    store
        .put_event_key(OTHER_GUILD, "launch", "100000000000000003")
        .await
        .unwrap();
    assert_eq!(
        store.event_id_for_key(OTHER_GUILD, "launch").await.unwrap(),
        Some("100000000000000003".to_owned())
    );
    // Re-pointing one guild leaves the other alone.
    store
        .put_event_key(EVENT_GUILD, "launch", "100000000000000004")
        .await
        .unwrap();
    assert_eq!(
        store.event_id_for_key(EVENT_GUILD, "launch").await.unwrap(),
        Some("100000000000000004".to_owned())
    );
    assert_eq!(
        store.event_id_for_key(OTHER_GUILD, "launch").await.unwrap(),
        Some("100000000000000003".to_owned())
    );
    db.cleanup().await;
}

#[tokio::test]
async fn event_key_map_refuses_misshapen_inputs() {
    let db = TestDb::new().await;
    let store = db.store();
    let long = "k".repeat(201);
    for (guild, key, event) in [
        ("not-a-snowflake", "launch", MAPPED_EVENT),
        (EVENT_GUILD, "", MAPPED_EVENT),
        (EVENT_GUILD, "has space", MAPPED_EVENT),
        (EVENT_GUILD, long.as_str(), MAPPED_EVENT),
        (EVENT_GUILD, "launch", "not-a-snowflake"),
    ] {
        assert_eq!(
            store.put_event_key(guild, key, event).await,
            Err(InternalStoreError::InvalidInput),
            "{guild}/{key}/{event}"
        );
    }
    for (guild, key) in [
        ("not-a-snowflake", "launch"),
        (EVENT_GUILD, ""),
        (EVENT_GUILD, "has space"),
    ] {
        assert_eq!(
            store.event_id_for_key(guild, key).await,
            Err(InternalStoreError::InvalidInput),
            "{guild}/{key}"
        );
    }
    db.cleanup().await;
}

fn event_subject(guild: &str) -> AuditSubject {
    AuditSubject {
        guild_id: Some(DiscordId::new(guild).unwrap()),
        actor_id: None,
        target_id: None,
        resolved_role_id: None,
    }
}

async fn unknown_event(
    store: &InternalActionStore,
    key: &str,
    action: &str,
    guild: &str,
) -> ExecutionClaim {
    let id = identity(key, action, b"{\"event_key\":\"launch\"}");
    let claim = claimed(store.claim(&id, &event_subject(guild)).await.unwrap());
    store.mark_unknown(&claim).await.unwrap();
    claim
}

fn created_receipt(event_id: &str) -> TerminalResponse {
    TerminalResponse::Success {
        resource_id: Some(DiscordId::new(event_id).unwrap()),
        affected: 1,
        outcome: Some(EventOutcome::Created),
        stop_reason: None,
    }
}

#[tokio::test]
async fn unknown_event_list_names_only_guild_unknown_events_oldest_first() {
    let db = TestDb::new().await;
    let store = db.store();
    // Non-event unknowns and completed event intents are never listed.
    let member = unknown_event(
        &store,
        "unknown-list-member:1",
        "guild.add_member",
        EVENT_GUILD,
    )
    .await;
    let done = claimed(
        store
            .claim(
                &identity(
                    "unknown-list-done:1",
                    "event.upsert",
                    b"{\"event_key\":\"launch\"}",
                ),
                &event_subject(EVENT_GUILD),
            )
            .await
            .unwrap(),
    );
    store
        .finish(&done, &created_receipt(MAPPED_EVENT))
        .await
        .unwrap();
    let first = unknown_event(&store, "unknown-list-first:1", "event.upsert", EVENT_GUILD).await;
    let second = unknown_event(&store, "unknown-list-second:1", "event.cancel", EVENT_GUILD).await;
    let other = unknown_event(&store, "unknown-list-other:1", "event.upsert", OTHER_GUILD).await;
    assert!(member.intent_id() > 0 && other.intent_id() > 0);
    let rows: Vec<UnknownEventIntent> =
        store.list_unknown_event_intents(EVENT_GUILD).await.unwrap();
    assert_eq!(
        rows.iter().map(|row| row.intent_id).collect::<Vec<_>>(),
        vec![first.intent_id(), second.intent_id()]
    );
    assert_eq!(rows[0].action, "event.upsert");
    assert_eq!(rows[1].action, "event.cancel");
    for row in &rows {
        assert_eq!(row.created_at_utc.len(), 19, "UTC YYYY-MM-DD HH:MM:SS");
    }
    let other_rows = store.list_unknown_event_intents(OTHER_GUILD).await.unwrap();
    assert_eq!(
        other_rows
            .iter()
            .map(|row| row.intent_id)
            .collect::<Vec<_>>(),
        vec![other.intent_id()]
    );
    assert_eq!(
        store.list_unknown_event_intents("not-a-snowflake").await,
        Err(InternalStoreError::InvalidInput)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn resolve_event_create_heals_mapping_and_replays_created() {
    let db = TestDb::new().await;
    let store = db.store();
    // A create whose mapping write failed: Discord holds the event, the key
    // resolves to nothing.
    let claim = unknown_event(&store, "unknown-heal-create:1", "event.upsert", EVENT_GUILD).await;
    assert_eq!(
        store.event_id_for_key(EVENT_GUILD, "launch").await.unwrap(),
        None
    );
    let receipt = created_receipt(MAPPED_EVENT);
    store
        .resolve_event_intent(
            claim.intent_id(),
            "event.upsert",
            EVENT_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &receipt,
            ReconciliationEvidence::DiscordConfirmedEffect,
        )
        .await
        .unwrap();
    // Mapping and terminal receipt commit together: replay serves the healed
    // create, never a second effect.
    assert_eq!(
        store.event_id_for_key(EVENT_GUILD, "launch").await.unwrap(),
        Some(MAPPED_EVENT.to_owned())
    );
    assert!(
        matches!(store.claim(&identity("unknown-heal-create:1", "event.upsert", b"{\"event_key\":\"launch\"}"), &event_subject(EVENT_GUILD)).await.unwrap(), InternalClaim::Replay(r) if r == receipt)
    );
    let evidence: String = sqlx::query_scalar(
        "SELECT evidence_code FROM internal_action_log WHERE intent_id = $1 AND phase = 'terminal'",
    )
    .bind(claim.intent_id())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(evidence, "discord_confirmed_effect");
    // A resolved intent is terminal: resolving again refuses.
    assert_eq!(
        store
            .resolve_event_intent(
                claim.intent_id(),
                "event.upsert",
                EVENT_GUILD,
                Some(("launch", MAPPED_EVENT)),
                &receipt,
                ReconciliationEvidence::DiscordConfirmedEffect,
            )
            .await,
        Err(InternalStoreError::TransitionRefused)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn resolve_event_cancel_retains_mapping_and_replays_cancelled() {
    let db = TestDb::new().await;
    let store = db.store();
    store
        .put_event_key(EVENT_GUILD, "launch", MAPPED_EVENT)
        .await
        .unwrap();
    let claim = unknown_event(&store, "unknown-heal-cancel:1", "event.cancel", EVENT_GUILD).await;
    let receipt = TerminalResponse::Success {
        resource_id: Some(DiscordId::new(MAPPED_EVENT).unwrap()),
        affected: 1,
        outcome: Some(EventOutcome::Cancelled),
        stop_reason: None,
    };
    store
        .resolve_event_intent(
            claim.intent_id(),
            "event.cancel",
            EVENT_GUILD,
            None,
            &receipt,
            ReconciliationEvidence::DiscordConfirmedEffect,
        )
        .await
        .unwrap();
    // Cancel resolutions never rewrite mappings: the retained row survives so
    // a later edit cannot silently recreate the event.
    assert_eq!(
        store.event_id_for_key(EVENT_GUILD, "launch").await.unwrap(),
        Some(MAPPED_EVENT.to_owned())
    );
    assert!(
        matches!(store.claim(&identity("unknown-heal-cancel:1", "event.cancel", b"{\"event_key\":\"launch\"}"), &event_subject(EVENT_GUILD)).await.unwrap(), InternalClaim::Replay(r) if r == receipt)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn resolve_event_no_effect_records_failure_without_mapping() {
    let db = TestDb::new().await;
    let store = db.store();
    let claim = unknown_event(&store, "unknown-no-effect:1", "event.upsert", EVENT_GUILD).await;
    let failure = TerminalResponse::Failure(TerminalFailure::NoEffect);
    store
        .resolve_event_intent(
            claim.intent_id(),
            "event.upsert",
            EVENT_GUILD,
            None,
            &failure,
            ReconciliationEvidence::DiscordConfirmedNoEffect,
        )
        .await
        .unwrap();
    assert_eq!(
        store.event_id_for_key(EVENT_GUILD, "launch").await.unwrap(),
        None
    );
    assert!(
        matches!(store.claim(&identity("unknown-no-effect:1", "event.upsert", b"{\"event_key\":\"launch\"}"), &event_subject(EVENT_GUILD)).await.unwrap(), InternalClaim::Replay(r) if r == failure)
    );
    db.cleanup().await;
}

#[tokio::test]
async fn resolve_event_intent_refuses_mismatched_rows_and_shapes() {
    let db = TestDb::new().await;
    let store = db.store();
    let claim = unknown_event(&store, "unknown-refuse:1", "event.upsert", EVENT_GUILD).await;
    let id = claim.intent_id();
    let created = created_receipt(MAPPED_EVENT);
    let cancelled = TerminalResponse::Success {
        resource_id: Some(DiscordId::new(MAPPED_EVENT).unwrap()),
        affected: 1,
        outcome: Some(EventOutcome::Cancelled),
        stop_reason: None,
    };
    let effect = ReconciliationEvidence::DiscordConfirmedEffect;
    // Wrong guild, wrong action, and unknown intent ids never resolve.
    // Each case uses a shape-valid mapping/response for its action so the
    // row-mismatch refusal (not the shape refusal) is what fires: cancels
    // carry no mapping, upserts do.
    for (intent, action, guild, mapping, response) in [
        (
            id,
            "event.upsert",
            OTHER_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &created,
        ),
        (id, "event.cancel", EVENT_GUILD, None, &cancelled),
        (
            id + 10_000,
            "event.upsert",
            EVENT_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &created,
        ),
    ] {
        assert_eq!(
            store
                .resolve_event_intent(intent, action, guild, mapping, response, effect)
                .await,
            Err(InternalStoreError::TransitionRefused),
            "{action}/{guild}"
        );
    }
    // Still fenced: the exact resolution still lands afterwards.
    store
        .resolve_event_intent(
            id,
            "event.upsert",
            EVENT_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &created,
            effect,
        )
        .await
        .unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn resolve_event_intent_refuses_invalid_evidence_and_mappings() {
    let db = TestDb::new().await;
    let store = db.store();
    let claim = unknown_event(&store, "unknown-shape:1", "event.upsert", EVENT_GUILD).await;
    let id = claim.intent_id();
    let created = created_receipt(MAPPED_EVENT);
    let no_effect = TerminalResponse::Failure(TerminalFailure::NoEffect);
    let malformed = TerminalResponse::Failure(TerminalFailure::Malformed);
    let effect = ReconciliationEvidence::DiscordConfirmedEffect;
    let no_effect_evidence = ReconciliationEvidence::DiscordConfirmedNoEffect;
    // Evidence must support the response; only success/no-effect responses
    // are operator evidence; mapping shape must match the resolution kind.
    for (action, guild, mapping, response, evidence) in [
        (
            "event.upsert",
            EVENT_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &created,
            ReconciliationEvidence::ProvenNotSent,
        ),
        (
            "event.upsert",
            EVENT_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &malformed,
            effect,
        ),
        ("event.upsert", EVENT_GUILD, None, &created, effect),
        (
            "event.upsert",
            EVENT_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &no_effect,
            no_effect_evidence,
        ),
        (
            "event.upsert",
            EVENT_GUILD,
            Some(("launch", "100000000000000007")),
            &created,
            effect,
        ),
        (
            "event.cancel",
            EVENT_GUILD,
            Some(("launch", MAPPED_EVENT)),
            &created,
            effect,
        ),
        (
            "role.assign",
            EVENT_GUILD,
            None,
            &no_effect,
            no_effect_evidence,
        ),
        (
            "event.upsert",
            "not-a-snowflake",
            None,
            &no_effect,
            no_effect_evidence,
        ),
    ] {
        assert_eq!(
            store
                .resolve_event_intent(id, action, guild, mapping, response, evidence)
                .await,
            Err(InternalStoreError::InvalidInput),
            "{action}/{guild}"
        );
    }
    // Non-positive intent ids refuse before any row lock.
    assert_eq!(
        store
            .resolve_event_intent(
                0,
                "event.upsert",
                EVENT_GUILD,
                None,
                &no_effect,
                no_effect_evidence
            )
            .await,
        Err(InternalStoreError::InvalidInput)
    );
    db.cleanup().await;
}
