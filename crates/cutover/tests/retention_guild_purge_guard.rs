//! Guild-purge replay-guard regression (Builder-owned, TOG-24247).
//!
//! `purge_guild` must check unresolved replay guards across the entire guild
//! before deleting any guild rows; a guarded guild stays queued with rows
//! untouched until the guards settle. This file is owned by the purge-guard
//! fix, not the Test Author's `retention_windows` acceptance suite, which is
//! left unmodified.
//!
//! Fixed fake snowflakes only. Disposable test databases via
//! `two-bot-testsupport`; never staging or production bindings, never real
//! user data, no secrets in code or comments.

use sqlx::PgPool;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::retention::{
    handle_guild_delete, register_external_guild, request_user_deletion, run_retention,
    run_retention_with_cutover, RetentionMode, RetentionReport, V12Cutover,
};
use two_bot_testsupport::TestDatabase;

const GONE_GUILD: &str = "333333333333333333";
const OTHER_GUILD: &str = "333333333333333334";
const MEMBER: &str = "444444444444444444";
const PENDING_MEMBER: &str = "555555555555555555";
const GUARDED_OTHER: &str = "666666666666666666";

async fn database() -> Option<TestDatabase> {
    let url = match std::env::var("TWO_TEST_DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the retention database suite"
            );
            eprintln!("SKIP retention integration: TWO_TEST_DATABASE_URL not set");
            return None;
        }
    };
    Some(
        TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .unwrap(),
    )
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn external_guild_admission_and_departure_remain_guild_scoped() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let home = OTHER_GUILD;
    let other_external = "333333333333333335";
    let guilds = [GONE_GUILD, home, other_external];
    for guild in guilds {
        sqlx::query(
            "INSERT INTO event_store (guild_id, event_type, user_id, event_time, dedup_key)
             SELECT $1, kind, $2, now(), $1 || kind FROM unnest(ARRAY[
                  'VOICE_STATE_UPDATE', 'GUILD_AUDIT_LOG_ENTRY_CREATE', 'MESSAGE_POLL_VOTE_ADD'
             ]) AS events(kind)",
        )
        .bind(guild)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
    }
    let captures = || async {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT guild_id, count(*) FROM event_store GROUP BY guild_id ORDER BY guild_id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let settings = || async {
        sqlx::query_as::<_, (String, bool, bool, bool)>(
            "SELECT guild_id, presence_enabled, activity_enabled, voice_enabled
             FROM guild_analytics_settings ORDER BY guild_id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    let initial_captures = captures().await;
    assert_eq!(initial_captures.len(), guilds.len());

    register_external_guild(pool, GONE_GUILD).await.unwrap();
    assert_eq!(
        settings().await,
        [(GONE_GUILD.to_owned(), false, false, false)]
    );
    sqlx::query("UPDATE guild_analytics_settings SET voice_enabled = TRUE WHERE guild_id = $1")
        .bind(GONE_GUILD)
        .execute(pool)
        .await
        .unwrap();
    let configured = settings().await;

    assert!(!handle_guild_delete(pool, GONE_GUILD, Some(true))
        .await
        .unwrap());
    assert_eq!(
        count(pool, "SELECT count(*) FROM retention_guild_purge_queue").await,
        0
    );
    handle_guild_delete(pool, GONE_GUILD, None).await.unwrap();
    // Force seeding to fail after cancellation would have run. The same
    // departure remains pending until a complete rejoin can commit.
    sqlx::query("ALTER TABLE guild_analytics_settings ADD CONSTRAINT fixture_seed_refusal CHECK (FALSE) NOT VALID")
        .execute(pool)
        .await
        .unwrap();
    assert!(register_external_guild(pool, GONE_GUILD).await.is_err());
    assert_eq!(
        count(pool, "SELECT count(*) FROM retention_guild_purge_queue").await,
        1
    );
    sqlx::query("ALTER TABLE guild_analytics_settings DROP CONSTRAINT fixture_seed_refusal")
        .execute(pool)
        .await
        .unwrap();
    register_external_guild(pool, GONE_GUILD).await.unwrap();
    register_external_guild(pool, GONE_GUILD).await.unwrap();
    assert_eq!(
        count(pool, "SELECT count(*) FROM retention_guild_purge_queue").await,
        0
    );
    assert_eq!(settings().await, configured);

    handle_guild_delete(pool, GONE_GUILD, Some(false))
        .await
        .unwrap();
    handle_guild_delete(pool, GONE_GUILD, None).await.unwrap();
    assert_eq!(
        count(pool, "SELECT count(*) FROM retention_guild_purge_queue").await,
        1
    );
    let v12 = V12Cutover::from_setting(Some("2026-01-01T00:00:00Z"));
    let dry = run_retention_with_cutover(pool, RetentionMode::DryRun, v12)
        .await
        .unwrap();
    assert_eq!(dry.guild_rows_purged, 3);
    assert_eq!(captures().await, initial_captures);
    let execute = run_retention_with_cutover(pool, RetentionMode::Execute, v12)
        .await
        .unwrap();
    assert_eq!(
        (execute.guild_rows_purged, execute.guild_purges_failed),
        (3, 0)
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM retention_guild_purge_queue").await,
        0
    );
    assert_eq!(
        captures().await,
        [(home.to_owned(), 3), (other_external.to_owned(), 3)]
    );
    assert_eq!(settings().await, configured);
    db.close().await.unwrap();
}

#[tokio::test]
async fn guild_purge_removes_omitted_instance_fences_and_references_together() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap();
    for (guild, event, channel) in [
        (GONE_GUILD, "200000000000000001", "300000000000000001"),
        (OTHER_GUILD, "200000000000000002", "300000000000000002"),
    ] {
        sqlx::query(
            "INSERT INTO event_instance_windows
             (guild_id, event_id, instance_starts_at, starts_at, ends_at, status, observed_at)
             VALUES ($1, $2, '2026-11-03T09:00:00Z', '2026-11-03T09:00:00Z', NULL, 'missing', '2026-11-03T10:00:00.000Z')",
        ).bind(guild).bind(event).execute(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO event_voice_channels (event_id, instance_starts_at, starts_at, voice_channel_id)
             VALUES ($1, '2026-11-03T09:00:00Z', '2026-11-03T09:00:00Z', $2)",
        ).bind(event).bind(channel).execute(db.pool()).await.unwrap();
        sqlx::query("INSERT INTO internal_event_keys (guild_id, event_key, event_id) VALUES ($1, 'fixture', $2)")
            .bind(guild).bind(event).execute(db.pool()).await.unwrap();
        // A delayed span has no mirror parent, but still has durable guild
        // scope for member erasure and guild deletion through its instance.
        sqlx::query("INSERT INTO event_voice_presence (event_id, instance, user_id, joined_at) VALUES ($1, '2026-11-03T09:00:00Z', $2, NOW())")
            .bind(event).bind(MEMBER).execute(db.pool()).await.unwrap();
        sqlx::query("INSERT INTO event_attendance_windows (guild_id, event_key, event_id, instance_starts_at, starts_at, ends_at) VALUES ($1, 'fixture', $2, '2026-11-03T09:00:00Z', NOW(), NOW() + interval '1 hour')")
            .bind(guild).bind(event).execute(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO event_voice_sessions (guild_id, member_id, channel_id, joined_at, left_at, event_keys)
             VALUES ($1, $2, $4, NOW(), NOW(), ARRAY['fixture']),
                    ($1, $3, $4, NOW(), NULL, ARRAY['fixture'])",
        )
        .bind(guild)
        .bind(PENDING_MEMBER)
        .bind(MEMBER)
        .bind(channel)
        .execute(db.pool())
        .await
        .unwrap();
    }
    for mode in [
        ErasureMode::DryRun,
        ErasureMode::Execute { actor: "fixture" },
    ] {
        let report = erase_member(db.pool(), GONE_GUILD, PENDING_MEMBER, mode)
            .await
            .unwrap();
        assert_eq!(
            report
                .iter()
                .find(|row| row.table == "event_voice_sessions")
                .unwrap()
                .rows,
            1
        );
    }
    assert_eq!(
        session_members(db.pool()).await,
        vec![
            (GONE_GUILD.to_owned(), MEMBER.to_owned()),
            (OTHER_GUILD.to_owned(), MEMBER.to_owned()),
            (OTHER_GUILD.to_owned(), PENDING_MEMBER.to_owned()),
        ]
    );
    assert_eq!(
        count(db.pool(), "SELECT count(*) FROM event_attendance_windows").await,
        2
    );
    handle_guild_delete(db.pool(), GONE_GUILD, None)
        .await
        .unwrap();
    let dry = run_retention(db.pool(), RetentionMode::DryRun)
        .await
        .unwrap();
    let live = run_retention(db.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!(dry.guild_rows_purged, 6);
    assert_eq!(live.guild_rows_purged, dry.guild_rows_purged);
    assert_eq!(
        session_members(db.pool()).await,
        vec![
            (OTHER_GUILD.to_owned(), MEMBER.to_owned()),
            (OTHER_GUILD.to_owned(), PENDING_MEMBER.to_owned()),
        ]
    );
    assert_eq!(
        (live.guild_purges_failed, live.guild_purges_deferred),
        (0, 0)
    );
    for table in [
        "event_instance_windows",
        "event_voice_channels",
        "internal_event_keys",
        "event_voice_presence",
        "event_attendance_windows",
    ] {
        let sql = format!("SELECT count(*) FROM {table}");
        let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(remaining, 1, "the other guild's {table} survives");
    }
    db.close().await.unwrap();
}

async fn session_members(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT guild_id, member_id FROM event_voice_sessions ORDER BY guild_id, member_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn attendance_ttl_counts_and_prunes_before_guild_purge() {
    let Some(db) = database().await else { return };
    // Freeze now() across pool transactions at a date whose 90-day window
    // crosses spring-forward. Keep public first for erasure schema discovery.
    sqlx::query(
        "CREATE FUNCTION public.now() RETURNS timestamptz LANGUAGE sql STABLE
         AS $$ SELECT TIMESTAMPTZ '2025-03-17 12:00:00+00' $$",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let test_pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET search_path = public, pg_catalog")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("SET TIME ZONE 'America/New_York'")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(db.pool().connect_options().as_ref().clone())
        .await
        .unwrap();
    let pool = &test_pool;
    let calendar_cutoff_is_early: bool =
        sqlx::query_scalar("SELECT now() - interval '90 days' = now() - interval '2159 hours'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(calendar_cutoff_is_early);
    // Both guilds have older window history under the same key. The window
    // for the remaining guild must outlive its expired sessions.
    sqlx::query(
        "INSERT INTO event_attendance_windows
         (guild_id, event_key, event_id, instance_starts_at, starts_at, ends_at)
         SELECT g, 'fixture', g, now() - interval '100 days', now() - interval '100 days',
                now() - interval '99 days' FROM unnest(ARRAY[$1::text, $2::text]) AS guilds(g)",
    )
    .bind(GONE_GUILD)
    .bind(OTHER_GUILD)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO event_voice_sessions (guild_id, member_id, channel_id, joined_at, left_at, event_keys)
         VALUES ($1, $3, '1', now() - interval '2160 hours 1 microsecond', NULL, ARRAY['fixture']),
                ($1, $3, '2', now() - interval '2160 hours', NULL, ARRAY['fixture']),
                ($1, $4, '3', now() - interval '1 day', NULL, ARRAY['fixture']),
                ($2, $3, '4', now() - interval '2160 hours 1 microsecond', now(), ARRAY['fixture']),
                ($2, $4, '5', now() - interval '2160 hours' + interval '1 microsecond', NULL, ARRAY['fixture']),
                ($2, $4, '6', now() - interval '2160 hours', NULL, ARRAY['fixture'])",
    )
    .bind(GONE_GUILD)
    .bind(OTHER_GUILD)
    .bind(MEMBER)
    .bind(PENDING_MEMBER)
    .execute(pool)
    .await
    .unwrap();
    request_user_deletion(pool, GONE_GUILD, PENDING_MEMBER)
        .await
        .unwrap();
    assert!(handle_guild_delete(pool, GONE_GUILD, None).await.unwrap());

    let dry = run_retention(pool, RetentionMode::DryRun).await.unwrap();
    assert_eq!(
        dry.attendance_raw_deleted, 2,
        "only sessions strictly older than 90 elapsed days by join time"
    );
    assert_eq!(
        dry.guild_rows_purged, 2,
        "only the exact-cutoff session and its window"
    );
    assert_eq!(dry.deletions_completed, 1);
    assert_eq!(
        count(pool, "SELECT count(*) FROM event_voice_sessions").await,
        6
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM event_attendance_windows").await,
        2
    );

    let live = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(live.attendance_raw_deleted, dry.attendance_raw_deleted);
    assert_eq!(live.guild_rows_purged, dry.guild_rows_purged);
    assert_eq!(live.deletions_completed, dry.deletions_completed);
    assert_eq!(live.total_deleted(), 4);
    let survivors: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT s.guild_id, s.member_id, s.channel_id FROM event_voice_sessions s
         JOIN event_attendance_windows w ON w.guild_id = s.guild_id AND w.event_key = ANY(s.event_keys)
         ORDER BY s.channel_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        survivors,
        ["5", "6"].map(|channel| (
            OTHER_GUILD.to_owned(),
            PENDING_MEMBER.to_owned(),
            channel.to_owned()
        ))
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM event_voice_sessions").await,
        2
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM event_attendance_windows").await,
        1
    );
    let repeat = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(repeat.total_deleted(), 0);
    assert_eq!(repeat.deletions_completed, 0);
    test_pool.close().await;
    db.close().await.unwrap();
}

/// A queued guild purge with an unresolved replay guard deletes nothing and
/// stays queued; once the guard settles the purge proceeds.
#[tokio::test]
async fn guild_purge_with_unresolved_guard_keeps_rows_queued() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
        .bind(GONE_GUILD)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
         VALUES ($1, $2, 150, 150, now())",
    )
    .bind(GONE_GUILD)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count, bot_floor)
         VALUES ($1, to_char(now() - interval '1 day', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), 10, NULL)",
    )
    .bind(GONE_GUILD)
    .execute(pool)
    .await
    .unwrap();
    // In-flight idempotency intent for the departed guild.
    sqlx::query(
        "INSERT INTO internal_idempotency
           (caller_hash, key_hash, action, payload_hash, state, guild_id, actor_id, target_id)
         VALUES (repeat('a', 64), repeat('b', 64), 'role.assign', repeat('c', 64), 'unknown', $1, $2, $2)",
    )
    .bind(GONE_GUILD)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    assert!(
        handle_guild_delete(pool, GONE_GUILD, None).await.unwrap(),
        "a real removal enqueues a purge"
    );
    // Backdate the queue row so the deferred-age signal has a known floor.
    sqlx::query(
        "UPDATE retention_guild_purge_queue SET enqueued_at = clock_timestamp() - interval '2 hours' WHERE guild_id = $1",
    )
    .bind(GONE_GUILD)
    .execute(pool)
    .await
    .unwrap();

    // The dry run must preview exactly what the live run will do: no rows,
    // no failure, one guard deferral with the queue age attached.
    let dry: RetentionReport = run_retention(pool, RetentionMode::DryRun).await.unwrap();
    assert_eq!(
        dry.guild_rows_purged, 0,
        "the dry run must not report a guarded guild's rows as purged, got {dry:?}"
    );
    assert_eq!(
        dry.guild_purges_failed, 0,
        "a guard deferral is not a failure, got {dry:?}"
    );
    assert_eq!(
        dry.guild_purges_deferred, 1,
        "the dry run must report the guarded guild as deferred, got {dry:?}"
    );
    assert!(
        dry.guild_purges_deferred_oldest_secs >= 7200,
        "the dry run must report the queue age, got {dry:?}"
    );

    let report: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(
        report.guild_rows_purged, 0,
        "a guarded purge must delete nothing, got {report:?}"
    );
    assert_eq!(
        report.guild_purges_failed, 0,
        "a guard deferral is not a failure, got {report:?}"
    );
    assert_eq!(
        report.guild_purges_deferred, 1,
        "a guarded purge must stay queued as deferred, got {report:?}"
    );
    assert_eq!(
        (dry.guild_rows_purged, dry.guild_purges_deferred),
        (report.guild_rows_purged, report.guild_purges_deferred),
        "the live run must delete and defer exactly what the dry run reported, dry {dry:?} vs live {report:?}"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM internal_idempotency WHERE guild_id = '333333333333333333'"
        )
        .await,
        1,
        "the in-flight intent must survive the guarded purge"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '333333333333333333'"
        )
        .await,
        1,
        "the guild's rows must survive the guarded purge"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM presence_probe WHERE guild_id = '333333333333333333'"
        )
        .await,
        1,
        "the guild's probe rows must survive the guarded purge"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM retention_guild_purge_queue WHERE guild_id = '333333333333333333'"
        )
        .await,
        1,
        "the guarded guild must stay queued"
    );

    // Settle the fence; the next run must purge the guild.
    sqlx::query(
        "UPDATE internal_idempotency SET state = 'completed', response_code = 'success',
         http_status = 200, resource_id = actor_id, affected = 1 WHERE guild_id = $1 AND actor_id = $2",
    )
    .bind(GONE_GUILD)
    .bind(MEMBER)
    .execute(pool)
    .await
    .unwrap();
    let settled: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert!(
        settled.guild_rows_purged > 0,
        "the settled purge must delete rows, got {settled:?}"
    );
    assert_eq!(
        (settled.guild_purges_failed, settled.guild_purges_deferred),
        (0, 0),
        "the settled purge must report no failure and no deferral, got {settled:?}"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM retention_guild_purge_queue WHERE guild_id = '333333333333333333'"
        )
        .await,
        0,
        "the settled guild must dequeue"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM member_levels WHERE guild_id = '333333333333333333'"
        )
        .await,
        0,
        "the settled guild's rows must go"
    );
    db.close().await.unwrap();
}

/// Seed two members in the queued guild with a pending user-deletion request
/// for `PENDING_MEMBER` only. The guarded member holds no request: its guard
/// row must still defer the guild purge in both modes.
async fn seed_unrelated_pending(pool: &PgPool) {
    for member in [PENDING_MEMBER, GUARDED_OTHER] {
        sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
            .bind(GONE_GUILD)
            .bind(member)
            .execute(pool)
            .await
            .unwrap();
    }
    request_user_deletion(pool, GONE_GUILD, PENDING_MEMBER)
        .await
        .unwrap();
    assert!(
        handle_guild_delete(pool, GONE_GUILD, None).await.unwrap(),
        "a real removal enqueues a purge"
    );
}

/// An unrelated pending deletion must not hide another member's unresolved
/// guard: the dry run and the live run must both defer the guild with rows
/// untouched, and the guard row must survive.
async fn assert_unrelated_pending_still_defers(pool: &PgPool, guard_count_sql: &'static str) {
    let dry: RetentionReport = run_retention(pool, RetentionMode::DryRun).await.unwrap();
    assert_eq!(
        dry.guild_rows_purged, 0,
        "an unrelated pending deletion must not let the dry run purge a guarded guild, got {dry:?}"
    );
    assert_eq!(
        dry.guild_purges_failed, 0,
        "a guard deferral is not a failure, got {dry:?}"
    );
    assert_eq!(
        dry.guild_purges_deferred, 1,
        "the dry run must defer the guarded guild, got {dry:?}"
    );
    let live: RetentionReport = run_retention(pool, RetentionMode::Execute).await.unwrap();
    assert_eq!(
        live.guild_rows_purged, 0,
        "an unrelated pending deletion must not let the live run purge a guarded guild, got {live:?}"
    );
    assert_eq!(
        (live.guild_purges_failed, live.guild_purges_deferred),
        (0, 1),
        "the guarded guild must stay queued as deferred, got {live:?}"
    );
    assert_eq!(
        (dry.guild_rows_purged, dry.guild_purges_deferred),
        (live.guild_rows_purged, live.guild_purges_deferred),
        "the live run must defer exactly what the dry run reported, dry {dry:?} vs live {live:?}"
    );
    assert_eq!(
        count(pool, guard_count_sql).await,
        1,
        "the other member's guard row must survive the deferred purge"
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM retention_guild_purge_queue WHERE guild_id = '333333333333333333'"
        )
        .await,
        1,
        "the guarded guild must stay queued"
    );
}

#[tokio::test]
async fn unrelated_pending_does_not_hide_internal_guard() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    // Nullable target/resource stay NULL: the per-member predicate for the
    // pending member is NULL here, so a NOT (...) exclusion would hide it.
    sqlx::query(
        "INSERT INTO internal_idempotency
           (caller_hash, key_hash, action, payload_hash, state, guild_id, actor_id)
         VALUES (repeat('a', 64), repeat('b', 64), 'role.assign', repeat('c', 64), 'unknown', $1, $2)",
    )
    .bind(GONE_GUILD)
    .bind(GUARDED_OTHER)
    .execute(pool)
    .await
    .unwrap();
    seed_unrelated_pending(pool).await;
    assert_unrelated_pending_still_defers(
        pool,
        "SELECT count(*) FROM internal_idempotency WHERE guild_id = '333333333333333333'",
    )
    .await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrelated_pending_does_not_hide_moderation_guard() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    // In-flight claim: NULL result_json with the key naming the guarded
    // member, so the pending member's predicate branch is NULL.
    sqlx::query(
        "INSERT INTO moderation_idempotency
           (guild_id, idempotency_key, action, request_hash, state, claimed_at)
         VALUES ($1, 'mod-guard-666666666666666666-k', 'warn', 'fixture', 'claimed', '2026-10-01T00:00:00Z')",
    )
    .bind(GONE_GUILD)
    .execute(pool)
    .await
    .unwrap();
    seed_unrelated_pending(pool).await;
    assert_unrelated_pending_still_defers(
        pool,
        "SELECT count(*) FROM moderation_idempotency WHERE guild_id = '333333333333333333'",
    )
    .await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrelated_pending_does_not_hide_containment_guard() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    // Active incident with no result yet: the pending member's result_json
    // branch is NULL, so a NOT (...) exclusion would hide it.
    sqlx::query(
        "INSERT INTO containment_events
           (audit_entry_id, guild_id, executor_id, action, target_id, weight, occurred_at, state, reason, created_at)
         VALUES ('guard-evt-1', $1, $2, 'ban', $2, 1, '2026-10-01T00:00:00Z', 'contain', 'fixture', '2026-10-01T00:00:00Z')",
    )
    .bind(GONE_GUILD)
    .bind(GUARDED_OTHER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO containment_incidents
           (id, guild_id, executor_id, trigger_audit_entry_id, heat, state, started_at)
         VALUES ('guard-inc-1', $1, $2, 'guard-evt-1', 3, 'containing', '2026-10-01T00:00:00Z')",
    )
    .bind(GONE_GUILD)
    .bind(GUARDED_OTHER)
    .execute(pool)
    .await
    .unwrap();
    seed_unrelated_pending(pool).await;
    assert_unrelated_pending_still_defers(
        pool,
        "SELECT count(*) FROM containment_incidents WHERE guild_id = '333333333333333333'",
    )
    .await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrelated_pending_does_not_hide_automod_guard() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    // Unsettled claim with no stored author: the pending member's author
    // predicate branch is NULL, so a NOT (...) exclusion would hide it.
    sqlx::query(
        "INSERT INTO automod_delivery_claims
           (guild_id, message_id, delivery_kind, dry_run, request_hash, mutation_started)
         VALUES ($1, 'guard-msg-1', 'create', FALSE, 'fixture', TRUE)",
    )
    .bind(GONE_GUILD)
    .execute(pool)
    .await
    .unwrap();
    seed_unrelated_pending(pool).await;
    assert_unrelated_pending_still_defers(
        pool,
        "SELECT count(*) FROM automod_delivery_claims WHERE guild_id = '333333333333333333'",
    )
    .await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrelated_pending_does_not_hide_self_role_guard() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    // Unsettled self-role effect for the other member.
    sqlx::query(
        "INSERT INTO self_role_audit
           (event_id, guild_id, panel_id, member_id, source_id, source, operation, outcome,
            added_role_ids, removed_role_ids, created_at)
         VALUES ('guard-evt-1', $1, 'p', $2, 's', 'button', 'assign', 'started', '[]', '[]', '2026-10-01T00:00:00Z')",
    )
    .bind(GONE_GUILD)
    .bind(GUARDED_OTHER)
    .execute(pool)
    .await
    .unwrap();
    seed_unrelated_pending(pool).await;
    assert_unrelated_pending_still_defers(
        pool,
        "SELECT count(*) FROM self_role_audit WHERE guild_id = '333333333333333333'",
    )
    .await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn unrelated_pending_does_not_hide_panel_claim_guard() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    // Live panel-claim lease for the other member.
    sqlx::query(
        "INSERT INTO self_role_panel_claims
           (guild_id, member_id, panel_id, claim_token, claim_generation, processing_expires_at)
         VALUES ($1, $2, 'p', 'guard-claim', 1, clock_timestamp() + interval '1 hour')",
    )
    .bind(GONE_GUILD)
    .bind(GUARDED_OTHER)
    .execute(pool)
    .await
    .unwrap();
    seed_unrelated_pending(pool).await;
    assert_unrelated_pending_still_defers(
        pool,
        "SELECT count(*) FROM self_role_panel_claims WHERE guild_id = '333333333333333333'",
    )
    .await;
    db.close().await.unwrap();
}
