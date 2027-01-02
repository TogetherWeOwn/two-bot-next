//! User-deletion requests serialize with `GatewaySessionStore::hold_record`
//! and fence buffered pre-deletion writes after completion (#3880).
//!
//! Fixed fake snowflakes and disposable databases only.

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use two_bot_core::automod::AutomodFilter;
use two_bot_core::automod_runtime::{
    AutomodMatch, DeliveryKey, FunnelDisposition, MessageDeliveryKind, MessageSubject,
};
use two_bot_core::automod_store::{AutomodStore, ClaimResult};
use two_bot_core::community::Classification;
use two_bot_core::community_store::{record_fact, FactWrite};
use two_bot_core::format_iso_millis;
use two_bot_core::leveling_store::award_message;
use two_bot_core::voice_seeding_store::Credit;
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::retention::{
    fulfill_user_deletion, request_user_deletion, run_retention, RetentionMode,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const GUILD_U64: u64 = 1_545_644_954_272_137_297;
const MEMBER: &str = "200000000000000007";
const MEMBER_U64: u64 = 200_000_000_000_000_007;
const CHANNEL: &str = "300000000000000001";
const CHANNEL_U64: u64 = 300_000_000_000_000_001;

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the retention database suite"
            );
            eprintln!("SKIP retention erasure fence: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

async fn wait_for_advisory_waiter(pool: &PgPool, handle: &tokio::task::JoinHandle<()>) {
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
            assert!(
                !handle.is_finished(),
                "user deletion finished without waiting for hold_record"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("user deletion never waited on member_erasure advisory lock");
}

fn message_fact(suffix: &str, at_ms: i64) -> FactWrite {
    FactWrite {
        guild_id: GUILD.to_owned(),
        event_type: "message_created".to_owned(),
        source_event_id: format!("msg-{suffix}"),
        actor_id: Some(MEMBER.to_owned()),
        occurred_at: format_iso_millis(at_ms),
        source: "discord_gateway".to_owned(),
        classification: Classification {
            classification: "eligible_human".to_owned(),
            classifier_version: "v1".to_owned(),
            matched_rule: "human".to_owned(),
        },
        metadata: None,
        idempotency_key: format!("fact-{suffix}"),
    }
}

#[tokio::test]
async fn fulfill_user_deletion_waits_for_hold_record_and_deletes_its_row() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0);
    let mut held = store.hold_record().await.unwrap();
    let request_id = request_user_deletion(pool, GUILD, MEMBER).await.unwrap();

    let deleting = tokio::spawn({
        let pool = pool.clone();
        async move {
            fulfill_user_deletion(&pool, &request_id).await.unwrap();
        }
    });
    wait_for_advisory_waiter(pool, &deleting).await;

    sqlx::query("INSERT INTO xp_cooldowns VALUES ($1, $2, 'message', now())")
        .bind(GUILD)
        .bind(MEMBER)
        .execute(&mut *held)
        .await
        .unwrap();
    held.commit().await.unwrap();
    deleting.await.unwrap();

    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM xp_cooldowns")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn run_retention_waits_for_hold_record_and_deletes_its_row() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0);
    let mut held = store.hold_record().await.unwrap();
    request_user_deletion(pool, GUILD, MEMBER).await.unwrap();

    let deleting = tokio::spawn({
        let pool = pool.clone();
        async move {
            let report = run_retention(&pool, RetentionMode::Execute).await.unwrap();
            assert_eq!(report.deletions_completed, 1);
        }
    });
    wait_for_advisory_waiter(pool, &deleting).await;

    sqlx::query("INSERT INTO xp_cooldowns VALUES ($1, $2, 'message', now())")
        .bind(GUILD)
        .bind(MEMBER)
        .execute(&mut *held)
        .await
        .unwrap();
    held.commit().await.unwrap();
    deleting.await.unwrap();

    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM xp_cooldowns")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.close().await.unwrap();
}

#[tokio::test]
async fn completed_deletion_refuses_pre_deletion_buffered_writes_only() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let request_id = request_user_deletion(pool, GUILD, MEMBER).await.unwrap();
    fulfill_user_deletion(pool, &request_id).await.unwrap();

    let completed_ms: i64 = sqlx::query_scalar(
        "SELECT floor(EXTRACT(EPOCH FROM completed_at) * 1000)::bigint
         FROM retention_deletion_requests WHERE request_id = $1",
    )
    .bind(&request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let before_ms = completed_ms - 60_000;
    let before_u64 = u64::try_from(before_ms).unwrap();

    let award = award_message(
        pool,
        GUILD,
        MEMBER,
        &format_iso_millis(before_ms),
        Some(CHANNEL),
        None,
        false,
    )
    .await
    .unwrap();
    assert_eq!(award.awarded, 0);

    Credit::Solo(CHANNEL_U64, (MEMBER_U64, before_u64 - 300_000..before_u64))
        .persist(pool, GUILD_U64)
        .await
        .unwrap();

    let fact_stored = record_fact(pool, &message_fact("before", before_ms))
        .await
        .unwrap();
    assert!(!fact_stored);

    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM xp_awards),
                (SELECT count(*) FROM member_levels),
                (SELECT count(*) FROM voice_seeding_daily),
                (SELECT count(*) FROM community_facts)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0, 0));

    let after_ms = completed_ms + 60_000;
    let spanning_voice = FactWrite {
        event_type: "voice_session_ended".to_owned(),
        metadata: Some(
            serde_json::json!({
                "startKnown": true,
                "startedAt": format_iso_millis(before_ms),
                "channelId": CHANNEL,
            })
            .to_string(),
        ),
        ..message_fact("spanning-voice", after_ms)
    };
    assert!(!record_fact(pool, &spanning_voice).await.unwrap());
    let spanning_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM community_facts")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(spanning_rows, 0);

    let after_award = award_message(
        pool,
        GUILD,
        MEMBER,
        &format_iso_millis(after_ms),
        Some(CHANNEL),
        None,
        false,
    )
    .await
    .unwrap();
    assert!(after_award.awarded > 0);
    assert!(record_fact(pool, &message_fact("after", after_ms))
        .await
        .unwrap());

    db.close().await.unwrap();
}

fn automod_key(message_id: &str) -> DeliveryKey {
    DeliveryKey {
        guild_id: GUILD.to_owned(),
        message_id: message_id.to_owned(),
        kind: MessageDeliveryKind::Create,
        dry_run: false,
        request_hash: format!("hash-{message_id}"),
    }
}

fn automod_subject(message_id: &str) -> MessageSubject {
    MessageSubject {
        guild_id: GUILD.to_owned(),
        channel_id: CHANNEL.to_owned(),
        message_id: message_id.to_owned(),
        author_id: MEMBER.to_owned(),
    }
}

#[tokio::test]
async fn completed_deletion_refuses_pre_deletion_automod_violations_only() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let automod = AutomodStore::new(pool.clone());
    let request_id = request_user_deletion(pool, GUILD, MEMBER).await.unwrap();
    fulfill_user_deletion(pool, &request_id).await.unwrap();

    let completed_ms: i64 = sqlx::query_scalar(
        "SELECT floor(EXTRACT(EPOCH FROM completed_at) * 1000)::bigint
         FROM retention_deletion_requests WHERE request_id = $1",
    )
    .bind(&request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    let before_iso = format_iso_millis(completed_ms - 60_000);
    let after_iso = format_iso_millis(completed_ms + 60_000);

    let ClaimResult::Acquired(claim) = automod.claim(&automod_key("4001")).await.unwrap() else {
        panic!("expected fresh claim");
    };
    let subject = automod_subject("4001");
    let matched = AutomodMatch {
        subject: subject.clone(),
        filter: AutomodFilter::BadWords,
        funnel: FunnelDisposition::CaptureOnly,
    };
    assert!(automod.preserve_match(&claim, &matched).await.unwrap());
    assert!(automod
        .record_violation(&claim, &subject, AutomodFilter::BadWords, &before_iso)
        .await
        .is_err());
    drop(claim);
    assert!(automod
        .record_unclaimed_violation(
            &automod_subject("4002"),
            AutomodFilter::BadWords,
            &before_iso,
        )
        .await
        .is_err());

    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM automod_delivery_claims),
                (SELECT count(*) FROM automod_processed_messages),
                (SELECT count(*) FROM automod_violations)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));

    let ClaimResult::Acquired(after_claim) = automod.claim(&automod_key("4003")).await.unwrap()
    else {
        panic!("expected fresh claim after deletion");
    };
    let after = automod
        .record_violation(
            &after_claim,
            &automod_subject("4003"),
            AutomodFilter::BadWords,
            &after_iso,
        )
        .await
        .unwrap();
    assert_eq!((after.count, after.inserted), (1, true));
    drop(after_claim);
    let unclaimed = automod
        .record_unclaimed_violation(
            &automod_subject("4004"),
            AutomodFilter::BadWords,
            &after_iso,
        )
        .await
        .unwrap();
    assert_eq!((unclaimed.count, unclaimed.inserted), (2, true));

    db.close().await.unwrap();
}

#[tokio::test]
async fn erase_member_fences_guarded_automod_and_voice_seeding() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO gateway_sessions
           (guild_id, shard_id, session_id, seq, resume_url, updated_at, verified_checkpoint)
         VALUES ($1, 0, 'sess-1', 1, 'wss://example.invalid', now(), 'sess-1:1')",
    )
    .bind(GUILD)
    .execute(pool)
    .await
    .unwrap();

    let session = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0);
    let automod = AutomodStore::new(pool.clone());
    automod.set_record_guard(Arc::new({
        let session = session.clone();
        move || {
            let session = session.clone();
            Box::pin(async move { session.hold_record().await })
        }
    }));

    let now_ms: i64 =
        sqlx::query_scalar("SELECT floor(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(pool)
            .await
            .unwrap();
    let end_u64 = u64::try_from(now_ms).unwrap() - 60_000;
    let start_u64 = end_u64 - 300_000;
    let credit = Credit::Solo(CHANNEL_U64, (MEMBER_U64, start_u64..end_u64));

    // A credit written inside `hold_record` finishes before `erase_member` and is erased.
    let held = session.hold_record().await.unwrap();
    let erasing = tokio::spawn({
        let pool = pool.clone();
        async move {
            erase_member(&pool, GUILD, MEMBER, ErasureMode::Execute { actor: "ops" })
                .await
                .unwrap();
        }
    });
    wait_for_advisory_waiter(pool, &erasing).await;
    credit.persist_in(held, GUILD_U64).await.unwrap();
    erasing.await.unwrap();

    // After `erase_member` cleared `verified_checkpoint`, both automod and Voice Seeding refuse.
    let now_iso = format_iso_millis(now_ms);
    assert!(automod.claim(&automod_key("5001")).await.is_err());
    assert!(automod
        .record_unclaimed_violation(&automod_subject("5002"), AutomodFilter::BadWords, &now_iso,)
        .await
        .is_err());
    assert!(session.hold_record().await.is_err());

    let counts: (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM automod_delivery_claims),
                (SELECT count(*) FROM automod_processed_messages),
                (SELECT count(*) FROM automod_violations),
                (SELECT count(*) FROM voice_seeding_daily),
                (SELECT count(*) FROM member_levels),
                (SELECT count(*) FROM xp_awards)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0, 0, 0, 0));

    db.close().await.unwrap();
}
