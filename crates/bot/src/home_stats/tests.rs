#![cfg(test)]

use super::*;
use two_bot_cutover::{db::CutoverDb, privacy};
use two_bot_testsupport::TestDatabase;

#[tokio::test]
async fn rolls_up_retained_events_and_reflects_privacy_changes() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none());
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("disposable database");
    let pool = fixture.pool();
    let guild = 100_000_000_000_000_001;
    let now = OffsetDateTime::now_utc();

    // Both message key shapes can exist during catch-up. Voice includes a
    // day-boundary crossing, a mute update, a channel move, a fresh IDENTIFY
    // and a long gap after a potentially missed leave.
    sqlx::query(
        "INSERT INTO event_store
             (guild_id, event_type, event_time, user_id, channel_id, message_id, dedup_key)
         SELECT CASE WHEN e.key = 'foreign' THEN '100000000000000002' ELSE $1 END,
                e.kind, $2::timestamptz - e.hours * interval '1 hour',
                e.member, e.channel, e.message, e.key
         FROM (VALUES
             ('MESSAGE_CREATE', 2, '200000000000000001', '300000000000000001', '401', 'MESSAGE_CREATE:401'),
             ('MESSAGE_CREATE', 2, '200000000000000001', '300000000000000001', '401', 'activity:message:100000000000000001:300000000000000001:401'),
             ('MESSAGE_CREATE', 1, '200000000000000002', '300000000000000002', '402', 'MESSAGE_CREATE:402'),
             ('MESSAGE_CREATE', 25, '200000000000000003', '300000000000000001', '403', 'MESSAGE_CREATE:403'),
             ('MESSAGE_CREATE', 200, '200000000000000003', '300000000000000001', '404', 'MESSAGE_CREATE:404'),
             ('MESSAGE_CREATE', 721, '200000000000000004', '300000000000000003', '405', 'expired'),
             ('MESSAGE_CREATE', 1, '200000000000000004', '300000000000000003', '406', 'foreign'),
             ('MESSAGE_CREATE', -1, '200000000000000004', '300000000000000003', '407', 'future'),
             ('GUILD_MEMBER_ADD', 2, '200000000000000001', NULL, NULL, 'join'),
             ('GUILD_MEMBER_REMOVE', 1, '200000000000000003', NULL, NULL, 'leave'),
             ('VOICE_STATE_UPDATE', 25, '200000000000000001', '300000000000000010', NULL, 'voice-presence:100000000000000001:old:1'),
             ('VOICE_STATE_UPDATE', 23, '200000000000000001', '300000000000000010', NULL, 'voice-presence:100000000000000001:old:2'),
             ('VOICE_STATE_UPDATE', 22, '200000000000000001', '300000000000000011', NULL, 'voice-presence:100000000000000001:old:3'),
             ('VOICE_STATE_UPDATE', 21, '200000000000000001', NULL, NULL, 'voice-presence:100000000000000001:old:4'),
             ('VOICE_STATE_UPDATE', 20, '200000000000000005', '300000000000000012', NULL, 'voice-presence:100000000000000001:old:5'),
             ('VOICE_STATE_UPDATE', 19, '200000000000000005', NULL, NULL, 'voice-presence:100000000000000001:new:1'),
             ('VOICE_STATE_UPDATE', 5, '200000000000000006', '300000000000000010', NULL, 'voice-presence:100000000000000001:new:2'),
             ('VOICE_STATE_UPDATE', 4, '200000000000000006', NULL, NULL, 'voice-presence:100000000000000001:new:3'),
             ('VOICE_STATE_UPDATE', 34, '200000000000000007', '300000000000000012', NULL, 'voice-presence:100000000000000001:gap:1'),
             ('VOICE_STATE_UPDATE', 20, '200000000000000007', NULL, NULL, 'voice-presence:100000000000000001:gap:2')
         ) AS e(kind, hours, member, channel, message, key)",
    )
    .bind(guild.to_string())
    .bind(now)
    .execute(pool)
    .await
    .expect("captured event shapes");

    let report = read(pool, guild, now, Range::Day).await.expect("day");
    assert_eq!(
        (report.messages, report.voice_seconds, report.active_members),
        (2, 14_400, 3)
    );
    assert_eq!((report.joins, report.leaves), (1, 1));
    assert_eq!(report.text_channels[0].channel_id, "300000000000000001");
    assert_eq!(report.text_channels[0].total, 1);
    assert_eq!(report.voice_channels[0].channel_id, "300000000000000010");
    assert_eq!(report.voice_channels[0].total, 10_800);
    let report = read(pool, guild, now, Range::Week).await.expect("week");
    assert_eq!(
        (report.messages, report.voice_seconds, report.active_members),
        (3, 18_000, 4)
    );
    let report = read(pool, guild, now, Range::Month).await.expect("month");
    assert_eq!(
        (report.messages, report.voice_seconds, report.active_members),
        (4, 18_000, 4)
    );
    assert_eq!(report.text_channels[0].total, 3);

    // Keep these captures physically present so the reader must apply privacy.
    sqlx::query(
        "INSERT INTO event_store
             (guild_id, event_type, event_time, user_id, channel_id, message_id, dedup_key,
              actor_id, target_id, inviter_id)
         SELECT $1, 'MESSAGE_CREATE', $2::timestamptz - interval '3 hours',
                CASE WHEN e.key = '414' THEN '200000000000000002'
                     ELSE '200000000000000009' END,
                '300000000000000002', e.key, e.key,
                e.actor, e.target, e.inviter
         FROM (VALUES
             ('411', '200000000000000008', NULL, NULL),
             ('412', NULL, '200000000000000008', NULL),
             ('413', NULL, NULL, '200000000000000008'),
             ('414', NULL, NULL, NULL)
         ) AS e(key, actor, target, inviter)",
    )
    .bind(guild.to_string())
    .bind(now)
    .execute(pool)
    .await
    .expect("rows surviving privacy changes");
    sqlx::query(
        "INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, '200000000000000008')",
    )
    .bind(guild.to_string())
    .execute(pool)
    .await
    .expect("opt-out suppression without a sweep");
    sqlx::query(
        "INSERT INTO retention_deletion_requests
             (request_id, guild_id, user_id, status, completed_at, receipt_id)
         VALUES ('completed', $1, '200000000000000002', 'completed',
                 $2::timestamptz - interval '2 hours', 'fixture')",
    )
    .bind(guild.to_string())
    .bind(now)
    .execute(pool)
    .await
    .expect("completed erasure between two messages");

    let db = CutoverDb::from_pool(pool.clone());
    privacy::opt_out_member(&db, &guild.to_string(), "200000000000000001", "fixture")
        .await
        .expect("opt out and erase");
    sqlx::query(
        "INSERT INTO retention_deletion_requests (request_id, guild_id, user_id)
                 VALUES ('pending', $1, '200000000000000003')",
    )
    .bind(guild.to_string())
    .execute(pool)
    .await
    .expect("pending erasure");
    let report = read(pool, guild, now, Range::Month)
        .await
        .expect("after opt out");
    assert_eq!(
        (report.messages, report.voice_seconds, report.active_members),
        (1, 3_600, 2)
    );
    assert_eq!((report.joins, report.leaves), (0, 0));
    assert_eq!(report.text_channels[0].channel_id, "300000000000000002");

    privacy::set_analytics_settings(&db, &guild.to_string(), true, false, true)
        .await
        .expect("switch off activity");
    let report = read(pool, guild, now, Range::Day)
        .await
        .expect("voice only");
    assert_eq!(
        (report.messages, report.voice_seconds, report.active_members),
        (0, 3_600, 1)
    );
    assert!(report.text_channels.is_empty());
    sqlx::query("INSERT INTO retention_guild_purge_queue (guild_id) VALUES ($1)")
        .bind(guild.to_string())
        .execute(pool)
        .await
        .expect("queue guild purge");
    let report = read(pool, guild, now, Range::Day)
        .await
        .expect("purge queued");
    assert_eq!(
        (report.messages, report.voice_seconds, report.active_members),
        (0, 0, 0)
    );
    assert!(report.voice_channels.is_empty());
    fixture.close().await.expect("drop disposable database");
}

#[tokio::test]
async fn history_reports_anonymous_daily_totals_for_one_guild() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none());
        return;
    };
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("disposable database");
    let pool = fixture.pool();
    let guild = 100_000_000_000_000_001;
    assert_eq!(
        history(pool, guild).await.expect("empty"),
        History::default()
    );

    sqlx::query(
        "INSERT INTO backfill_metadata_daily_counts
             (guild_id, channel_id, day, message_count, updated_at)
         VALUES ($1, '20', '2026-01-02', 3, now()), ($1, '20', '2026-01-05', 4, now()),
                ($1, '21', '2026-01-05', 5, now()), ('100000000000000002', '20', '2025-12-01', 99, now())",
    )
    .bind(guild.to_string())
    .execute(pool)
    .await
    .expect("imported totals");
    let found = history(pool, guild).await.expect("history");
    assert_eq!(
        (found.messages, found.days),
        (12, 2),
        "distinct days across channels, other guilds excluded"
    );
    assert_eq!(
        (found.first_day.as_deref(), found.last_day.as_deref()),
        (Some("2026-01-02"), Some("2026-01-05"))
    );

    let db = CutoverDb::from_pool(pool.clone());
    privacy::opt_out_member(&db, &guild.to_string(), "200000000000000001", "fixture")
        .await
        .expect("opt out");
    assert_eq!(history(pool, guild).await.expect("after opt-out"), found);

    privacy::set_analytics_settings(&db, &guild.to_string(), true, false, true)
        .await
        .expect("switch off activity");
    assert_eq!(
        history(pool, guild).await.expect("activity off"),
        History::default()
    );
    privacy::set_analytics_settings(&db, &guild.to_string(), true, true, true)
        .await
        .expect("switch activity back on");
    assert_eq!(history(pool, guild).await.expect("activity on"), found);
    sqlx::query("INSERT INTO retention_guild_purge_queue (guild_id) VALUES ($1)")
        .bind(guild.to_string())
        .execute(pool)
        .await
        .expect("queue guild purge");
    assert_eq!(
        history(pool, guild).await.expect("purge queued"),
        History::default()
    );
    fixture.close().await.expect("drop disposable database");
}
