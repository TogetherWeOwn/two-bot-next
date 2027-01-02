//! Round-trip and erasure-fence tests for guarded message side writes (#3969).
//!
//! Verifies that folding `member_erasure` shared locking and `gateway_sessions`
//! checking into each side write's own transaction:
//! 1. Eliminates the separate `hold_record()` + `ROLLBACK` round trips per message
//!    and beats the unguarded pre-#3720 round-trip count on `record_fact` and
//!    `award_message`.
//! 2. Preserves exact `record changed from outside` and fresh-snapshot erasure
//!    semantics across `award_message_guarded`, `record_fact_guarded`, and
//!    `AuditStore::record_batch_guarded`.
//!
//! Fixed fake snowflakes and disposable databases only.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use two_bot_core::audit::{AuditChannel, AuditEvent, AuditKind};
use two_bot_core::audit_store::AuditStore;
use two_bot_core::community::Classification;
use two_bot_core::community_store::{record_fact, record_fact_guarded, FactWrite};
use two_bot_core::format_iso_millis;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::leveling_store::{award_message, award_message_guarded};
use two_bot_core::privacy::{is_record_changed, ExpectedRecord, GatewayRecordGuard};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const MEMBER: &str = "200000000000000007";
const CHANNEL: &str = "300000000000000001";
const SESSION: &str = "session-3969";

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the message-guard database suite"
            );
            eprintln!("SKIP message guard round trips: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

fn message_fact(suffix: &str, actor: Option<&str>, at_ms: i64) -> FactWrite {
    FactWrite {
        guild_id: GUILD.to_owned(),
        event_type: "message_created".to_owned(),
        source_event_id: format!("msg-{suffix}"),
        actor_id: actor.map(str::to_owned),
        occurred_at: format_iso_millis(at_ms),
        source: format!("channel:{CHANNEL}"),
        classification: Classification {
            classification: "eligible_human".to_owned(),
            classifier_version: "v1".to_owned(),
            matched_rule: "human".to_owned(),
        },
        metadata: None,
        idempotency_key: format!("fact-{suffix}"),
    }
}

fn audit_event(entry_id: &str) -> AuditEvent {
    AuditEvent {
        entry_id: entry_id.to_owned(),
        kind: AuditKind::MessageEdit,
        channel: AuditChannel::Audit,
        guild_id: GUILD.to_owned(),
        occurred_at: "2026-10-01T00:00:00.000Z".to_owned(),
        actor_id: Some(MEMBER.to_owned()),
        target_id: None,
        source_channel_id: Some(CHANNEL.to_owned()),
        destination_channel_id: None,
        message_id: Some("900000000000000001".to_owned()),
        action: Some("message_edit".to_owned()),
        metadata_json: "{}".to_owned(),
    }
}

async fn seed_session(pool: &PgPool) -> GatewaySessionStore {
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0);
    let session = GatewaySession {
        session_id: SESSION.to_owned(),
        sequence: 1,
        resume_url: "wss://gateway.invalid".to_owned(),
        updated_at_ms: 1_790_812_800_000,
    };
    store
        .commit_dispatch(
            &session,
            two_bot_core::gateway_funnel::FunnelBatch::default(),
        )
        .await
        .unwrap();
    store
}

async fn wait_for_advisory_waiter(pool: &PgPool) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT FROM pg_locks
                     WHERE locktype = 'advisory' AND NOT granted
                       AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                 )",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("guarded write never waited on member_erasure advisory lock");
}

#[derive(Default)]
struct WireCounts {
    commands: Vec<String>,
    round_trips: usize,
}

async fn start_proxy(
    url: &str,
    delay: Duration,
) -> (PgPool, Arc<Mutex<WireCounts>>, tokio::task::JoinHandle<()>) {
    let parsed = url::Url::parse(url).unwrap();
    let upstream_host = parsed.host_str().unwrap().to_owned();
    let upstream_port = parsed.port().unwrap_or(5432);
    let username = parsed.username().to_owned();
    let database_name = parsed.path().trim_start_matches('/').to_owned();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let wire = Arc::new(Mutex::new(WireCounts::default()));
    let shared = Arc::clone(&wire);

    let proxy = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let _ = client.set_nodelay(true);
            let upstream = TcpStream::connect((upstream_host.as_str(), upstream_port))
                .await
                .unwrap();
            let _ = upstream.set_nodelay(true);
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = upstream.into_split();
            let counts = Arc::clone(&shared);

            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
            });
            tokio::spawn(async move {
                let mut header = [0_u8; 5];
                let mut body = Vec::new();
                let mut saw_work = false;
                while server_read.read_exact(&mut header).await.is_ok() {
                    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
                    let payload_len = usize::try_from(len).unwrap().saturating_sub(4);
                    body.resize(payload_len, 0);
                    if server_read.read_exact(&mut body).await.is_err() {
                        break;
                    }
                    match header[0] {
                        b'C' => {
                            saw_work = true;
                            let tag = std::str::from_utf8(&body)
                                .unwrap()
                                .trim_end_matches('\0')
                                .to_owned();
                            counts.lock().unwrap().commands.push(tag);
                        }
                        b'1' | b'2' | b'D' | b'E' | b'T' => saw_work = true,
                        b'Z' if saw_work => {
                            saw_work = false;
                            counts.lock().unwrap().round_trips += 1;
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                        }
                        _ => {}
                    }
                    if client_write.write_all(&header).await.is_err()
                        || client_write.write_all(&body).await.is_err()
                    {
                        break;
                    }
                }
            });
        }
    });

    let options = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(proxy_port)
        .username(&username)
        .database(&database_name)
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .min_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    (pool, wire, proxy)
}

#[tokio::test]
async fn guarded_side_writes_use_fewer_round_trips_than_hold_record_and_unguarded_baseline() {
    let Some(db) = database().await else { return };
    let db_name = sqlx::query_scalar::<_, String>("SELECT current_database()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("TWO_TEST_DATABASE_URL").unwrap()).unwrap();
    url.set_path(&db_name);

    let (pool, wire, proxy) = start_proxy(url.as_str(), Duration::from_millis(5)).await;
    let store = seed_session(&pool).await;
    let guard = store.record_guard().await;

    let take = || {
        let mut guard = wire.lock().unwrap();
        (
            std::mem::take(&mut guard.commands),
            std::mem::take(&mut guard.round_trips),
        )
    };

    // Warm prepared statements on both connections.
    let warm_at = 1_790_812_800_000;
    record_fact(&pool, &message_fact("warm-a", Some(MEMBER), warm_at))
        .await
        .unwrap();
    record_fact_guarded(
        &pool,
        &message_fact("warm-b", Some(MEMBER), warm_at),
        Some(&guard),
    )
    .await
    .unwrap();
    let held = store.hold_record().await.unwrap();
    held.rollback().await.unwrap();
    award_message(
        &pool,
        GUILD,
        MEMBER,
        &format_iso_millis(warm_at),
        Some(CHANNEL),
        Some(20),
        false,
    )
    .await
    .unwrap();
    award_message_guarded(
        &pool,
        GUILD,
        MEMBER,
        &format_iso_millis(warm_at + 61_000),
        Some(CHANNEL),
        Some(20),
        false,
        &guard,
    )
    .await
    .unwrap();

    // 1. Pre-#3720 unguarded record_fact (with our single-query fact_gate_in: 5 RTTs vs 7 on 00beb592).
    let _ = take();
    let t0 = Instant::now();
    assert!(
        record_fact(&pool, &message_fact("base", Some(MEMBER), warm_at + 1000))
            .await
            .unwrap()
    );
    let base_fact_ms = t0.elapsed();
    let (base_fact_cmds, base_fact_rtts) = take();

    // 2. #3720 pattern: hold_record + record_fact + rollback.
    let _ = take();
    let t0 = Instant::now();
    let held = store.hold_record().await.unwrap();
    assert!(
        record_fact(&pool, &message_fact("hold", Some(MEMBER), warm_at + 2000))
            .await
            .unwrap()
    );
    held.rollback().await.unwrap();
    let hold_fact_ms = t0.elapsed();
    let (hold_fact_cmds, hold_fact_rtts) = take();

    // 3. New guarded path: record_fact_guarded (no hold_record transaction).
    let _ = take();
    let t0 = Instant::now();
    assert!(record_fact_guarded(
        &pool,
        &message_fact("guard", Some(MEMBER), warm_at + 3000),
        Some(&guard)
    )
    .await
    .unwrap());
    let guard_fact_ms = t0.elapsed();
    let (guard_fact_cmds, guard_fact_rtts) = take();

    eprintln!(
        "record_fact @5ms: base={base_fact_rtts} rtts {base_fact_cmds:?} ({base_fact_ms:?})\n\
         hold_record={hold_fact_rtts} rtts {hold_fact_cmds:?} ({hold_fact_ms:?})\n\
         guarded={guard_fact_rtts} rtts {guard_fact_cmds:?} ({guard_fact_ms:?})"
    );
    assert_eq!(
        hold_fact_cmds.len(),
        base_fact_cmds.len() + 4,
        "hold_record should add exactly 4 SQL commands (BEGIN, advisory lock, SELECT, ROLLBACK)"
    );
    // Pre-#3720 record_fact issued 7 SQL commands (BEGIN, LOCK, suppressed, deleted_since, category_off, INSERT, COMMIT).
    assert!(
        guard_fact_cmds.len() < 7,
        "guarded record_fact ({}) should beat pre-#3720 7-command record_fact",
        guard_fact_cmds.len()
    );
    assert!(guard_fact_cmds.len() < hold_fact_cmds.len());

    // 4. Award path: base vs hold_record vs guarded.
    let _ = take();
    let t0 = Instant::now();
    award_message(
        &pool,
        GUILD,
        MEMBER,
        &format_iso_millis(warm_at + 130_000),
        Some(CHANNEL),
        Some(20),
        false,
    )
    .await
    .unwrap();
    let base_award_ms = t0.elapsed();
    let (base_award_cmds, base_award_rtts) = take();

    let _ = take();
    let t0 = Instant::now();
    let held = store.hold_record().await.unwrap();
    award_message(
        &pool,
        GUILD,
        MEMBER,
        &format_iso_millis(warm_at + 200_000),
        Some(CHANNEL),
        Some(20),
        false,
    )
    .await
    .unwrap();
    held.rollback().await.unwrap();
    let hold_award_ms = t0.elapsed();
    let (hold_award_cmds, hold_award_rtts) = take();

    let _ = take();
    let t0 = Instant::now();
    award_message_guarded(
        &pool,
        GUILD,
        MEMBER,
        &format_iso_millis(warm_at + 270_000),
        Some(CHANNEL),
        Some(20),
        false,
        &guard,
    )
    .await
    .unwrap();
    let guard_award_ms = t0.elapsed();
    let (guard_award_cmds, guard_award_rtts) = take();

    eprintln!(
        "award_message @5ms: base={base_award_rtts} rtts ({} cmds) ({base_award_ms:?})\n\
         hold_record={hold_award_rtts} rtts ({} cmds) ({hold_award_ms:?})\n\
         guarded={guard_award_rtts} rtts ({} cmds) ({guard_award_ms:?})",
        base_award_cmds.len(),
        hold_award_cmds.len(),
        guard_award_cmds.len(),
    );
    assert_eq!(
        hold_award_cmds.len(),
        base_award_cmds.len() + 4,
        "hold_record should add exactly 4 SQL commands (BEGIN, advisory lock, SELECT, ROLLBACK)"
    );
    assert!(
        guard_award_cmds.len() < base_award_cmds.len(),
        "guarded award_message ({}) should issue fewer SQL commands than unguarded base ({})",
        guard_award_cmds.len(),
        base_award_cmds.len()
    );
    assert!(guard_award_cmds.len() < hold_award_cmds.len());

    proxy.abort();
    pool.close().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn guarded_side_writes_wait_for_erasure_and_see_cleared_checkpoint() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = seed_session(pool).await;
    let guard = store.record_guard().await;

    // 1. Concurrent erase_member holding the exclusive advisory lock:
    // guarded writes must block on member_erasure, then observe verified_checkpoint = NULL
    // on their fresh post-lock snapshot and insert nothing.
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("member_erasure:{GUILD}"))
        .execute(&mut *blocker)
        .await
        .unwrap();

    let award_task = tokio::spawn({
        let pool = pool.clone();
        let guard = guard.clone();
        async move {
            award_message_guarded(
                &pool,
                GUILD,
                MEMBER,
                "2026-10-01T00:05:00.000Z",
                Some(CHANNEL),
                Some(20),
                false,
                &guard,
            )
            .await
        }
    });
    wait_for_advisory_waiter(pool).await;

    sqlx::query("UPDATE gateway_sessions SET verified_checkpoint = NULL WHERE guild_id = $1")
        .bind(GUILD)
        .execute(&mut *blocker)
        .await
        .unwrap();
    blocker.commit().await.unwrap();

    let err = award_task.await.unwrap().unwrap_err();
    assert!(
        matches!(err, two_bot_core::leveling_store::LevelingStoreError::Db(ref e) if is_record_changed(e)),
        "expected record changed error, got {err:?}"
    );
    let levels: i64 = sqlx::query_scalar("SELECT count(*) FROM member_levels")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(levels, 0);

    // 2. Fact write (both attributed and anonymous) refuses after erasure.
    let err = record_fact_guarded(
        pool,
        &message_fact("erased-attr", Some(MEMBER), 1_790_812_800_000),
        Some(&guard),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, two_bot_core::community_store::CommunityStoreError::Db(ref e) if is_record_changed(e)),
        "expected record changed error, got {err:?}"
    );
    let err = record_fact_guarded(
        pool,
        &message_fact("erased-anon", None, 1_790_812_800_000),
        Some(&guard),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, two_bot_core::community_store::CommunityStoreError::Db(ref e) if is_record_changed(e)),
        "expected record changed error, got {err:?}"
    );
    let facts: i64 = sqlx::query_scalar("SELECT count(*) FROM community_facts")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(facts, 0);

    // 3. Audit batch write refuses after erasure.
    let audit = AuditStore::new(pool);
    let event = audit_event("audit-3969-erased");
    let err = audit
        .record_batch_guarded(&[(&event, None)], &guard)
        .await
        .unwrap_err();
    assert!(
        matches!(err, two_bot_core::audit_store::AuditStoreError::Db(ref e) if is_record_changed(e)),
        "expected record changed error, got {err:?}"
    );
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM operational_audit_log")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(audits, 0);

    // 4. Full erase_member run also fences subsequent guarded writes.
    sqlx::query("DELETE FROM gateway_sessions WHERE guild_id = $1")
        .bind(GUILD)
        .execute(pool)
        .await
        .unwrap();
    let store2 = seed_session(pool).await;
    let guard2 = store2.record_guard().await;
    erase_member(pool, GUILD, MEMBER, ErasureMode::Execute { actor: "test" })
        .await
        .unwrap();
    let err = record_fact_guarded(
        pool,
        &message_fact("post-erase", Some(MEMBER), 1_790_812_900_000),
        Some(&guard2),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, two_bot_core::community_store::CommunityStoreError::Db(ref e) if is_record_changed(e)),
        "expected record changed error, got {err:?}"
    );

    db.close().await.unwrap();
}

#[tokio::test]
async fn guarded_side_writes_match_other_bot_vouches_rules() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let _store = seed_session(pool).await;

    let other_guard = GatewayRecordGuard {
        guild_id: GUILD.to_owned(),
        shard_id: 0,
        stride: 1_000_000,
        expected: Some(ExpectedRecord {
            session_id: SESSION.to_owned(),
            mark: Some(format!("{SESSION}:1")),
            own: false,
        }),
    };

    // Another bot advanced normally: allowed.
    sqlx::query(
        "UPDATE gateway_sessions SET seq = 2, verified_checkpoint = $1 WHERE guild_id = $2",
    )
    .bind(format!("{SESSION}:2"))
    .bind(GUILD)
    .execute(pool)
    .await
    .unwrap();
    assert!(record_fact_guarded(
        pool,
        &message_fact("other-whole", Some(MEMBER), 1_790_812_800_000),
        Some(&other_guard),
    )
    .await
    .unwrap());

    // Another bot marked with a gap: still allowed.
    sqlx::query(
        "UPDATE gateway_sessions SET seq = 3, verified_checkpoint = $1 WHERE guild_id = $2",
    )
    .bind(format!("{SESSION}:3 gap"))
    .bind(GUILD)
    .execute(pool)
    .await
    .unwrap();
    assert!(record_fact_guarded(
        pool,
        &message_fact("other-gap", Some(MEMBER), 1_790_812_801_000),
        Some(&other_guard),
    )
    .await
    .unwrap());

    // Another bot marked with a replay: refused.
    sqlx::query(
        "UPDATE gateway_sessions SET seq = 4, verified_checkpoint = $1 WHERE guild_id = $2",
    )
    .bind(format!("{SESSION}:4 replay 2"))
    .bind(GUILD)
    .execute(pool)
    .await
    .unwrap();
    let err = record_fact_guarded(
        pool,
        &message_fact("other-replay", Some(MEMBER), 1_790_812_802_000),
        Some(&other_guard),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, two_bot_core::community_store::CommunityStoreError::Db(ref e) if is_record_changed(e)),
        "expected record changed error, got {err:?}"
    );

    // Own row refuses even a normal advance.
    let own_guard = GatewayRecordGuard {
        expected: other_guard
            .expected
            .clone()
            .map(|e| ExpectedRecord { own: true, ..e }),
        ..other_guard
    };
    sqlx::query(
        "UPDATE gateway_sessions SET seq = 5, verified_checkpoint = $1 WHERE guild_id = $2",
    )
    .bind(format!("{SESSION}:5"))
    .bind(GUILD)
    .execute(pool)
    .await
    .unwrap();
    let err = record_fact_guarded(
        pool,
        &message_fact("own-moved", Some(MEMBER), 1_790_812_803_000),
        Some(&own_guard),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, two_bot_core::community_store::CommunityStoreError::Db(ref e) if is_record_changed(e)),
        "expected record changed error, got {err:?}"
    );

    db.close().await.unwrap();
}
