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
use two_bot_core::leveling_store::seasonal_leaderboard;
use two_bot_core::voice_seeding_store::{replace_web_hides, set_support_coverage, WebHides};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::retention::{
    handle_guild_delete, request_user_deletion, run_retention, RetentionMode, RetentionReport,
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
    assert_eq!(dry.guild_rows_purged, 7, "includes the music deletion code");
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
    sqlx::query(
        "UPDATE retention_guild_purge_queue SET enqueued_at = clock_timestamp() - interval '2 hours' WHERE guild_id = $1",
    )
    .bind(GONE_GUILD)
    .execute(pool)
    .await
    .unwrap();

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

/// A guild purge takes every hide of that guild, and nothing shows whose they
/// were. Whatever guild the database is bound to, that guild's boards and profile
/// voice line stay closed for good: no staff confirmation, website list or contract
/// replay reopens them. Another guild opens as before with its hides honored, steps
/// given for one guild never open another, and purge counts and the dry run are
/// unchanged.
#[tokio::test]
async fn guild_purge_closes_that_guild_for_good_and_no_other() {
    const NEVER_PURGED: &str = "333333333333333335";
    const SEASON: &str = "2026-Q4";
    let mut purged = Vec::new();
    for bound_to in [Some(GONE_GUILD), None, Some(OTHER_GUILD)] {
        let Some(db) = database().await else { return };
        let pool = db.pool();
        two_bot_core::apply_web_contract(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO leaderboard_hides (guild_id, member_id, source)
             VALUES ($1, $3, 'discord'), ($1, $3, 'web'), ($1, $3, 'support'), ($2, $3, 'discord')",
        )
        .bind(GONE_GUILD)
        .bind(OTHER_GUILD)
        .bind(MEMBER)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(two_bot_testsupport::KNOWN_HIDES)
            .bind(GONE_GUILD)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE web_contract_meta SET guild_id = $1")
            .bind(bound_to)
            .execute(pool)
            .await
            .unwrap();
        let listed = "SELECT count(*) FROM web_contract_meta, unnest(purged_guild_ids) AS guild
                      WHERE guild = '333333333333333333'";
        handle_guild_delete(pool, GONE_GUILD, None).await.unwrap();

        let dry = run_retention(pool, RetentionMode::DryRun).await.unwrap();
        assert_eq!(count(pool, listed).await, 0, "the dry run changes nothing");
        let live = run_retention(pool, RetentionMode::Execute).await.unwrap();
        assert_eq!(live.guild_rows_purged, dry.guild_rows_purged);
        assert_eq!(
            (live.guild_purges_failed, live.guild_purges_deferred),
            (0, 0)
        );
        purged.push(live.guild_rows_purged);
        assert_eq!(
            count(pool, "SELECT count(*) FROM leaderboard_hides").await,
            1,
            "only the other guild's hide survives"
        );
        assert_eq!(count(pool, listed).await, 1, "bound to {bound_to:?}");

        // Members of both guilds come back with new activity, and everything that
        // could vouch for the hides again tries to.
        for guild in [GONE_GUILD, OTHER_GUILD] {
            for member in [MEMBER, PENDING_MEMBER] {
                sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
                    .bind(guild)
                    .bind(member)
                    .execute(pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO member_season_xp (guild_id, season_id, member_id, seasonal_xp, updated_at)
                     VALUES ($1, $3, $2, 100, now())",
                )
                .bind(guild)
                .bind(member)
                .bind(SEASON)
                .execute(pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO voice_seeding_daily
                       (guild_id, member_id, utc_day, season_id, sparks_started, qualified_starter_day)
                     VALUES ($1, $2, (now() AT TIME ZONE 'UTC')::date,
                             to_char(date_trunc('week', now() AT TIME ZONE 'UTC'), 'YYYY-\"Q\"Q'), 1, true)",
                )
                .bind(guild)
                .bind(member)
                .execute(pool)
                .await
                .unwrap();
            }
        }
        two_bot_core::apply_web_contract(pool).await.unwrap();
        two_bot_store::apply_web_contract(pool).await.unwrap();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        for (step, guild) in [GONE_GUILD, OTHER_GUILD].into_iter().enumerate() {
            let id: u64 = guild.parse().unwrap();
            let at = now_ms + step as i64;
            let landed = replace_web_hides(pool, id, at, &[MEMBER.to_owned()])
                .await
                .unwrap();
            let confirmed = set_support_coverage(pool, id, true).await.unwrap();
            let list = two_bot_core::funnel::format_iso_millis(at);
            let board = seasonal_leaderboard(pool, guild, SEASON, 25, Some(&list))
                .await
                .map(|rows| {
                    rows.into_iter()
                        .map(|row| row.member_id)
                        .collect::<Vec<_>>()
                });
            let serves = bound_to.is_none_or(|bound| bound == guild);
            let opens = serves && guild == OTHER_GUILD;
            // The purged guild's list is refused whatever the binding, and no
            // member ID of it comes back.
            let outcome = match (guild == GONE_GUILD, serves) {
                (true, _) => WebHides::GuildPurged,
                (false, true) => WebHides::Applied,
                (false, false) => WebHides::Refused,
            };
            assert_eq!(
                (landed, confirmed),
                (outcome, opens),
                "{guild} bound to {bound_to:?}"
            );
            match board {
                Ok(shown) => assert!(
                    opens && shown == [PENDING_MEMBER],
                    "{guild} shows {shown:?}"
                ),
                Err(_) => assert!(!opens, "{guild} bound to {bound_to:?} stays closed"),
            }
        }
        let gone_hides =
            "SELECT count(*) FROM leaderboard_hides WHERE guild_id = '333333333333333333'";
        assert_eq!(count(pool, gone_hides).await, 0, "bound to {bound_to:?}");

        // What the website reads, as counter and event writes bind each guild.
        for guild in [GONE_GUILD, OTHER_GUILD, NEVER_PURGED] {
            sqlx::query("UPDATE web_contract_meta SET guild_id = $1")
                .bind(guild)
                .execute(pool)
                .await
                .unwrap();
            let website: (bool, i64) = sqlx::query_as(
                "SELECT (SELECT support_hides_confirmed FROM web_v1.leaderboard_visibility),
                        (SELECT count(*) FROM web_v1.member_voice_seeding)",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            let confirmed_for_it = guild == OTHER_GUILD && bound_to != Some(GONE_GUILD);
            assert_eq!(
                website,
                (confirmed_for_it, i64::from(confirmed_for_it)),
                "website bound to {guild} after binding {bound_to:?}"
            );
        }
        db.close().await.unwrap();
    }
    assert!(
        purged.iter().all(|rows| *rows == purged[0]),
        "the hold is not counted as purged rows, got {purged:?}"
    );
}
