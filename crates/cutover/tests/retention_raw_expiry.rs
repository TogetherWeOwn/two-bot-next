//! Raw-expiry acceptance, independent of the earlier retention suites.
//!
//! Funnel fixtures use the producer's typed values, not the historical
//! `voice_session_started` / `voice_session_ended` spellings in `events`.
//! Raw fixtures use Twilight's actual dispatch names and the merged capture
//! schema. Main has no public raw-capture writer; these tests do not claim
//! producer wiring or installed ingest-role privileges have been verified.
//!
//! `event_time` is the persisted event/observation timestamp; `received_at`
//! records insertion. Presence has no Discord source timestamp: its original
//! observation time must not be replaced by a retry/backfill insertion time.
//! A successful manual sweep is not proof of a live maximum-age guarantee.
//! Deterministic deadline/budget cases live in `retention_raw_expiry_bounds`;
//! startup, cadence and cancellation must reuse the existing runtime lifecycle.

#[path = "support/raw_expiry.rs"]
mod support;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use sqlx::PgPool;
use support::{insert_capture, snapshot, with_database, GUILD_A, GUILD_B, MEMBER};
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};
use tokio::runtime::Handle;
use twilight_model::gateway::event::EventType as Dispatch;
use two_bot_core::funnel::EventType;
use two_bot_core::member_moderation::{ClaimState, MemberModerationStore};
use two_bot_core::member_moderation_store::PgMemberModerationStore;
use two_bot_cutover::retention::{
    cancel_guild_purge, handle_guild_delete, request_user_deletion, run_retention,
    run_retention_with_cutover, RetentionMode, V12Cutover,
};

async fn now(pool: &PgPool) -> OffsetDateTime {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await
        .expect("read fixture clock")
}

async fn seed_funnel_voice(pool: &PgPool) {
    for (guild, prefix) in [(GUILD_A, "a"), (GUILD_B, "b")] {
        for kind in [EventType::VoiceSessionStart, EventType::VoiceSessionEnd] {
            for (age_days, suffix) in [(31, "old"), (1, "fresh")] {
                sqlx::query(
                    "INSERT INTO events
                     (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
                     VALUES ($1, $2, $3, now() - make_interval(days => $4), 'gateway', '{}', $5)",
                )
                .bind(kind.as_str())
                .bind(MEMBER)
                .bind(guild)
                .bind(age_days)
                .bind(format!("raw-{prefix}-{}-{suffix}", kind.as_str()))
                .execute(pool)
                .await
                .expect("seed real funnel event values");
            }
        }
    }
}

async fn seed_capture_windows(pool: &PgPool) {
    let received = now(pool).await;
    for (guild, prefix) in [(GUILD_A, "a"), (GUILD_B, "b")] {
        for (kind, label, old_days, fresh_days) in [
            (Dispatch::PresenceUpdate, "presence", 31, 29),
            (Dispatch::VoiceStateUpdate, "voice-state", 31, 29),
            (Dispatch::VoiceServerUpdate, "voice-server", 31, 29),
            (Dispatch::MessageCreate, "message", 31, 29),
            (Dispatch::GuildAuditLogEntryCreate, "audit", 46, 44),
            (Dispatch::MessagePollVoteAdd, "poll-add", 91, 89),
            (Dispatch::MessagePollVoteRemove, "poll-remove", 91, 89),
        ] {
            for (days, suffix) in [(old_days, "old"), (fresh_days, "fresh")] {
                assert_eq!(
                    insert_capture(
                        pool,
                        kind,
                        guild,
                        &format!("{prefix}-{label}-{suffix}"),
                        received - Duration::days(days),
                        received,
                    )
                    .await,
                    1
                );
            }
        }
    }
}

async fn capture_rows(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT dedup_key, to_jsonb(e)::text FROM event_store e ORDER BY dedup_key")
        .fetch_all(pool)
        .await
        .expect("read complete capture rows")
}

async fn seed_protected(pool: &PgPool) {
    sqlx::raw_sql(include_str!("fixtures/raw_expiry_protected.sql"))
        .execute(pool)
        .await
        .expect("seed retained aggregate, audit and replay state");
}

async fn protected_rows(pool: &PgPool) -> Vec<(String, String)> {
    let retained = [
        "member_levels",
        "member_ranks",
        "events",
        "guild_settings_audit",
        "privacy_opt_outs",
        "privacy_opt_out_audit",
        "guild_analytics_settings",
        "moderation_idempotency",
        "moderation_channel_executions",
        "internal_idempotency",
        "retention_guild_purge_queue",
        "retention_deletion_requests",
    ];
    snapshot(pool)
        .await
        .into_iter()
        .filter(|(table, _)| retained.contains(&table.as_str()))
        .collect()
}

#[tokio::test]
async fn capture_expiry_uses_event_time_despite_recent_receipt_in_both_guilds() {
    with_database(|pool| async move {
        seed_capture_windows(&pool).await;
        let before = capture_rows(&pool).await;
        let keep = [
            "a-audit-fresh",
            "a-message-fresh",
            "a-poll-add-fresh",
            "a-poll-remove-fresh",
            "a-presence-fresh",
            "a-voice-server-fresh",
            "a-voice-state-fresh",
            "b-audit-fresh",
            "b-message-fresh",
            "b-poll-add-fresh",
            "b-poll-remove-fresh",
            "b-presence-fresh",
            "b-voice-server-fresh",
            "b-voice-state-fresh",
        ];
        let expected: Vec<_> = before
            .into_iter()
            .filter(|(key, _)| keep.contains(&key.as_str()))
            .collect();
        assert_eq!(
            expected.len(),
            keep.len(),
            "fixture must include every survivor"
        );
        let report = run_retention(&pool, RetentionMode::Execute)
            .await
            .expect("execute raw capture expiry");
        assert_eq!(
            (
                report.presence_raw_deleted,
                report.voice_raw_deleted,
                report.audit_cache_deleted,
                report.analytics_raw_deleted
            ),
            (2, 4, 2, 6),
            "count actual expired rows, including anonymous voice-server rows"
        );
        assert_eq!(
            capture_rows(&pool).await,
            expected,
            "survivors must be byte-identical"
        );
        let again = run_retention(&pool, RetentionMode::Execute)
            .await
            .expect("repeat raw capture expiry");
        assert_eq!(again.total_deleted(), 0);
        assert_eq!(capture_rows(&pool).await, expected);
    })
    .await;
}

#[tokio::test]
async fn dry_run_reports_each_raw_class_without_mutating_data_queues_or_receipts() {
    with_database(|pool| async move {
        seed_funnel_voice(&pool).await;
        seed_capture_windows(&pool).await;
        seed_protected(&pool).await;
        const QUEUED_GUILD: &str = "666666666666666666";
        sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
            .bind(QUEUED_GUILD)
            .bind(MEMBER)
            .execute(&pool)
            .await
            .expect("seed queued member");
        handle_guild_delete(&pool, QUEUED_GUILD, None)
            .await
            .expect("enqueue fixture guild purge");
        request_user_deletion(&pool, QUEUED_GUILD, MEMBER)
            .await
            .expect("enqueue fixture deletion");
        let before = snapshot(&pool).await;
        let dry = run_retention(&pool, RetentionMode::DryRun)
            .await
            .expect("dry-run retention");
        assert_eq!(
            snapshot(&pool).await,
            before,
            "dry-run changed rows or sequences"
        );
        assert_eq!(
            (
                dry.presence_raw_deleted,
                dry.voice_raw_deleted,
                dry.audit_cache_deleted,
                dry.analytics_raw_deleted
            ),
            (2, 8, 2, 6),
            "would-delete counts include both raw capture and real funnel voice names"
        );
        let repeated = run_retention(&pool, RetentionMode::DryRun)
            .await
            .expect("repeat dry-run");
        assert_eq!(repeated.total_deleted(), dry.total_deleted());
        assert_eq!(snapshot(&pool).await, before);
    })
    .await;
}

#[tokio::test]
async fn raw_expiry_preserves_aggregates_audits_receipts_and_effect_suppression_fences() {
    with_database(|pool| async move {
        seed_capture_windows(&pool).await;
        seed_protected(&pool).await;
        let protected_before = protected_rows(&pool).await;
        let report = run_retention(&pool, RetentionMode::Execute)
            .await
            .expect("expire raw rows beside retained state");
        let protected_after = protected_rows(&pool).await;
        assert_eq!(
            protected_after, protected_before,
            "age expiry changed retained state"
        );
        assert_eq!(
            report.total_deleted(),
            14,
            "preservation must not be a no-op expiry"
        );

        let ledger = PgMemberModerationStore::new(pool.clone(), GUILD_A);
        let replay = ledger
            .claim(
                GUILD_A,
                "raw-retained-release",
                "warn",
                "operator_released",
                "2026-10-13T12:00:00Z",
            )
            .await
            .expect("read retained replay decision");
        assert!(
            matches!(replay, ClaimState::Replayed { outcome } if outcome == "operator_released")
        );
        let original = ledger
            .claim(
                GUILD_A,
                "raw-retained-release",
                "warn",
                "original-request",
                "2026-10-13T12:00:00Z",
            )
            .await
            .expect("refuse old effect after expiry");
        assert!(
            matches!(original, ClaimState::Mismatch),
            "old Discord effect became claimable"
        );
        for family in [
            "voice_session_start",
            "PRESENCE_UPDATE",
            "VOICE_STATE_UPDATE",
        ] {
            assert!(
                two_bot_core::privacy::ingestion_blocked(&pool, GUILD_A, Some(MEMBER), family)
                    .await
                    .expect("check retained opt-out")
            );
            assert!(!two_bot_core::privacy::ingestion_blocked(
                &pool,
                GUILD_B,
                Some(MEMBER),
                family
            )
            .await
            .expect("check cross-guild isolation"));
        }
    })
    .await;
}

#[tokio::test]
async fn real_append_only_audit_guard_remains_active_after_expiry() {
    with_database(|pool| async move {
        seed_capture_windows(&pool).await;
        seed_protected(&pool).await;
        for after_expiry in [false, true] {
            if after_expiry {
                run_retention(&pool, RetentionMode::Execute)
                    .await
                    .expect("expiry must not attempt immutable audit mutation");
            }
            for statement in [
                "DELETE FROM guild_settings_audit WHERE false",
                "UPDATE guild_settings_audit SET actor = actor WHERE false",
            ] {
                let error = sqlx::query(statement).execute(&pool).await.expect_err(
                    "the real statement-level append-only trigger must reject even zero rows",
                );
                assert_eq!(
                    error
                        .as_database_error()
                        .and_then(|error| error.code())
                        .as_deref(),
                    Some("P0001"),
                    "must be the append-only trigger, not an unrelated fixture/setup error"
                );
            }
        }
        let retained: i64 = sqlx::query_scalar("SELECT count(*) FROM guild_settings_audit")
            .fetch_one(&pool)
            .await
            .expect("read immutable audit count");
        assert_eq!(retained, 1);
    })
    .await;
}

#[tokio::test]
async fn raw_failure_rolls_back_without_false_success_and_retry_is_idempotent() {
    with_database(|pool| async move {
        let received = now(&pool).await;
        insert_capture(&pool, Dispatch::PresenceUpdate, GUILD_A, "retry-presence",
            received - Duration::days(31), received).await;
        insert_capture(&pool, Dispatch::VoiceStateUpdate, GUILD_B, "retry-voice",
            received - Duration::days(31), received).await;
        seed_protected(&pool).await;
        sqlx::raw_sql(
            "CREATE TABLE raw_expiry_wedge (id BIGINT PRIMARY KEY REFERENCES event_store(id));
             INSERT INTO raw_expiry_wedge SELECT id FROM event_store WHERE dedup_key = 'retry-voice';",
        ).execute(&pool).await.expect("install disposable failure fixture");
        let before = capture_rows(&pool).await;
        let retained = protected_rows(&pool).await;
        let refused = run_retention(&pool, RetentionMode::Execute).await;
        assert!(refused.is_err(), "raw deletion failure must not report success");
        assert_eq!(capture_rows(&pool).await, before, "failed raw batch partially committed");
        assert_eq!(protected_rows(&pool).await, retained, "failure altered fences or receipts");
        sqlx::query("DELETE FROM raw_expiry_wedge").execute(&pool).await
            .expect("remove only the disposable failure row");
        let retried = run_retention(&pool, RetentionMode::Execute).await.expect("retry raw expiry");
        assert_eq!((retried.presence_raw_deleted, retried.voice_raw_deleted), (1, 1));
        let repeated = run_retention(&pool, RetentionMode::Execute).await.expect("repeat successful expiry");
        assert_eq!(repeated.total_deleted(), 0);
    })
    .await;
}

/// A dry run counts in two steps. The bot returns, or is confirmed gone, in between.
#[tokio::test]
async fn a_dry_run_counts_each_capture_once_when_membership_changes_during_it() {
    with_database(|pool| async move {
        let received = now(&pool).await;
        insert_capture(
            &pool,
            Dispatch::PresenceUpdate,
            GUILD_A,
            "counted-once",
            received - Duration::days(31),
            received,
        )
        .await;
        handle_guild_delete(&pool, GUILD_A, None).await.unwrap();
        for out_at_first in [true, false] {
            let looks = AtomicUsize::new(0);
            let look = |guilds: &[String]| -> HashSet<String> {
                let first = looks.fetch_add(1, Ordering::SeqCst) == 0;
                let out = first == out_at_first;
                guilds.iter().filter(|_| out).cloned().collect()
            };
            let report = run_retention_with_cutover(
                &pool,
                RetentionMode::DryRun,
                V12Cutover::default(),
                look,
            )
            .await
            .unwrap();
            assert_eq!(report.total_deleted(), 1, "out at first: {out_at_first}");
        }
    })
    .await;
}

/// The gateway records a return between the two steps, so the queue row goes away.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_counts_each_capture_once_when_a_return_is_recorded_during_it() {
    with_database(|pool| async move {
        let received = now(&pool).await;
        insert_capture(
            &pool,
            Dispatch::PresenceUpdate,
            GUILD_A,
            "counted-once",
            received - Duration::days(31),
            received,
        )
        .await;
        handle_guild_delete(&pool, GUILD_A, None).await.unwrap();
        let look = |guilds: &[String]| -> HashSet<String> {
            let cancel = cancel_guild_purge(&pool, GUILD_A, None);
            tokio::task::block_in_place(|| Handle::current().block_on(cancel)).unwrap();
            guilds.iter().cloned().collect()
        };
        let report =
            run_retention_with_cutover(&pool, RetentionMode::DryRun, V12Cutover::default(), look)
                .await
                .unwrap();
        assert_eq!(report.total_deleted(), 1);
    })
    .await;
}

/// Rows of every age from 0 to 59 days, in one server that stays and one that is queued for purge.
async fn check_audit_expiry(v12_age: Option<Duration>) {
    with_database(move |pool| async move {
        sqlx::query(
            "INSERT INTO operational_audit_log
             (entry_id, event_kind, guild_id, occurred_at, metadata_json, created_at)
             SELECT concat_ws('-', guild, kind, age), kind, guild, at, '{}', at
             FROM unnest($1::text[]) AS guild,
                  unnest(ARRAY['voice_join', 'voice_leave', 'voice_move', 'message_edit']) AS kind,
                  generate_series(0, 59) AS age,
                  LATERAL (SELECT now() - make_interval(days => age) AS at) AS stored",
        )
        .bind(vec![GUILD_A, GUILD_B])
        .execute(&pool)
        .await
        .unwrap();
        handle_guild_delete(&pool, GUILD_B, None).await.unwrap();
        let cutover = match v12_age {
            Some(age) => {
                let effective = now(&pool).await - age;
                let cutover = V12Cutover::from_setting(Some(&effective.format(&Rfc3339).unwrap()));
                assert!(cutover.active_at(now(&pool).await).is_some());
                cutover
            }
            None => V12Cutover::default(),
        };
        let absent = |guilds: &[String]| guilds.iter().cloned().collect();
        let before = snapshot(&pool).await;
        // Each server loses 15 other rows and 90 voice rows to age. The purge takes
        // the 135 that the queued server has left.
        for mode in [RetentionMode::DryRun, RetentionMode::Execute] {
            let report = run_retention_with_cutover(&pool, mode, cutover, absent)
                .await
                .unwrap();
            assert_eq!(
                (report.audit_cache_deleted, report.guild_rows_purged),
                (210, 135),
                "{mode:?}"
            );
            if mode == RetentionMode::DryRun {
                assert!(
                    snapshot(&pool).await == before,
                    "the dry run changed stored rows"
                );
            }
        }
        let kept: Vec<(String, String, i64, i32)> = sqlx::query_as(
            "SELECT guild_id, event_kind, count(*), max(split_part(entry_id, '-', 3)::int)
             FROM operational_audit_log GROUP BY guild_id, event_kind ORDER BY event_kind",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let expected = [
            ("message_edit", 45, 44),
            ("voice_join", 30, 29),
            ("voice_leave", 30, 29),
            ("voice_move", 30, 29),
        ];
        assert_eq!(
            kept,
            expected.map(|(kind, rows, oldest)| (GUILD_A.into(), kind.into(), rows, oldest))
        );
    })
    .await;
}

/// Regression for #3275: voice audit rows were kept for 45 days, but the privacy policy promised 30.
#[tokio::test]
async fn voice_audit_rows_expire_after_30_days_and_other_audit_rows_after_45() {
    check_audit_expiry(None).await;
}

/// Privacy Policy Version 12 keeps the 30-day promise for voice rows collected before it (#2997).
#[tokio::test]
async fn voice_audit_rows_from_before_v12_still_expire_after_30_days() {
    check_audit_expiry(Some(Duration::days(1))).await;
}
