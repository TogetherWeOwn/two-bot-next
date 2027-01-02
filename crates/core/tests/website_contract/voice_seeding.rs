use super::connect;
use sqlx::{Pool, Postgres};

const PROJECTIONS: [&str; 2] = [
    "SELECT DISTINCT member_id FROM web_v1.member_voice_seeding ORDER BY member_id",
    "SELECT DISTINCT member_id FROM web_v1.voice_seeding_leaderboard ORDER BY member_id",
];

async fn assert_visible_members(pool: &Pool<Postgres>, expected: &[&str]) {
    for projection in PROJECTIONS {
        let members: Vec<String> = sqlx::query_scalar(projection)
            .fetch_all(pool)
            .await
            .unwrap();
        assert_eq!(members, expected, "{projection}");
    }
}

#[tokio::test]
async fn both_member_projections_filter_bots_exclusions_and_opt_outs() {
    let fixture = connect().await;
    let pool = fixture.pool();
    sqlx::raw_sql(
        "UPDATE web_contract_meta SET guild_id = '1' WHERE singleton;
         INSERT INTO members (guild_id, member_id, is_bot) VALUES
           ('1', '101', false), ('1', '102', false), ('1', '103', false),
           ('1', '104', false), ('1', '105', true), ('2', '101', true), ('2', '106', false);
         INSERT INTO voice_seeding_daily
           (guild_id, member_id, utc_day, season_id, eligible_solo_seconds, qualified_starter_day)
         SELECT guild_id, member_id, '2026-08-02', '2026-Q3', 900, true FROM members;
         INSERT INTO voice_seeding_daily
           (guild_id, member_id, utc_day, season_id, eligible_solo_seconds, qualified_starter_day)
         VALUES ('1', '107', '2026-08-02', '2026-Q3', 900, true);",
    )
    .execute(pool)
    .await
    .unwrap();
    // Nobody until staff confirm that every hide of this guild is known.
    assert_visible_members(pool, &[]).await;
    let known = "SELECT support_hides_confirmed, web_list,
                        web_hides_digest = encode(sha256('101'), 'hex')
                 FROM web_v1.leaderboard_visibility WHERE guild_id = '1'";
    let state: (bool, Option<String>, bool) = sqlx::query_as(known).fetch_one(pool).await.unwrap();
    assert_eq!(state, (false, None, false));
    sqlx::query(two_bot_testsupport::KNOWN_HIDES)
        .bind("1")
        .execute(pool)
        .await
        .unwrap();
    assert_visible_members(pool, &["101", "102", "103", "104"]).await;
    sqlx::raw_sql(
        "INSERT INTO member_exclusions (guild_id, member_id, reason, updated_at) VALUES
           ('1', '102', 'raid', '2026-08-02T00:00:00Z'), ('2', '101', 'raid', '2026-08-02T00:00:00Z');
         INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ('1', '103'), ('2', '101');
         INSERT INTO leaderboard_hides (guild_id, member_id) VALUES ('1', '104'), ('2', '101');",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_visible_members(pool, &["101"]).await;
    let hidden = "SELECT member_id FROM web_v1.leaderboard_hidden_members ORDER BY member_id";
    let members: Vec<String> = sqlx::query_scalar(hidden).fetch_all(pool).await.unwrap();
    assert_eq!(members, ["103", "104"]);
    sqlx::query("DELETE FROM leaderboard_hides WHERE guild_id = '1' AND member_id = '104'")
        .execute(pool)
        .await
        .unwrap();
    assert_visible_members(pool, &["101", "104"]).await;
    // The website applies its own hides itself, so its copy never comes back.
    sqlx::raw_sql(
        "INSERT INTO leaderboard_hides (guild_id, member_id, source)
         VALUES ('1', '101', 'web'), ('1', '104', 'support')",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_visible_members(pool, &["101"]).await;
    let members: Vec<String> = sqlx::query_scalar(hidden).fetch_all(pool).await.unwrap();
    assert_eq!(members, ["103", "104"]);
    let state: (bool, Option<String>, bool) = sqlx::query_as(known).fetch_one(pool).await.unwrap();
    let list = "2026-12-20T00:00:00.000000Z".to_owned();
    assert_eq!(state, (true, Some(list), true));
    let rev = "SELECT hides_revision FROM web_v1.leaderboard_hide_revision";
    let r0: i64 = sqlx::query_scalar(rev).fetch_one(pool).await.unwrap();
    assert!(r0 > 0);
    // Changes through the legacy view and all four underlying tables advance hides_revision.
    sqlx::query(
        "INSERT INTO leaderboard_hides (guild_id, member_id, source) VALUES ('1', '104', 'discord')",
    )
    .execute(pool)
    .await
    .unwrap();
    let r_discord: i64 = sqlx::query_scalar(rev).fetch_one(pool).await.unwrap();
    assert!(r_discord > r0, "{r_discord} must exceed {r0}");
    sqlx::query("DELETE FROM member_leaderboard_opt_outs WHERE guild_id = $1 AND member_id = $2")
        .bind("1")
        .bind("104")
        .execute(pool)
        .await
        .unwrap();
    let r1: i64 = sqlx::query_scalar(rev).fetch_one(pool).await.unwrap();
    assert!(r1 > r_discord, "{r1} must exceed {r_discord}");
    sqlx::query("DELETE FROM privacy_opt_outs WHERE guild_id = '1' AND member_id = '103'")
        .execute(pool)
        .await
        .unwrap();
    let r2: i64 = sqlx::query_scalar(rev).fetch_one(pool).await.unwrap();
    assert!(r2 > r1, "{r2} must exceed {r1}");
    sqlx::query("DELETE FROM member_exclusions WHERE guild_id = '1' AND member_id = '102'")
        .execute(pool)
        .await
        .unwrap();
    let r3: i64 = sqlx::query_scalar(rev).fetch_one(pool).await.unwrap();
    assert!(r3 > r2, "{r3} must exceed {r2}");
    sqlx::query("UPDATE web_contract_meta SET web_hides_synced_at = now() WHERE singleton")
        .execute(pool)
        .await
        .unwrap();
    let r4: i64 = sqlx::query_scalar(rev).fetch_one(pool).await.unwrap();
    assert!(r4 > r3, "{r4} must exceed {r3}");
    fixture.close().await.unwrap();
}

#[tokio::test]
async fn voice_seeding_projects_seasonal_progress_lifetime_totals_and_badges() {
    let fixture = connect().await;
    let pool = fixture.pool();
    sqlx::raw_sql(include_str!("../fixtures/voice_seeding_profile.sql"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(two_bot_testsupport::KNOWN_HIDES)
        .bind("1")
        .execute(pool)
        .await
        .unwrap();

    let tiers: Vec<(String, i64, i64, String)> = sqlx::query_as(
        "SELECT member_id, rooms_sparked_season, solo_seed_days_season, lobby_starter_tier
         FROM web_v1.member_voice_seeding WHERE season_id = '2020-Q2' ORDER BY member_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        tiers,
        [
            ("101".into(), 10, 10, "igniter".into()),
            ("102".into(), 0, 5, "spark".into()),
            ("103".into(), 25, 9, "beacon".into()),
        ],
    );
    let profile: (i32, i32, i32, i32, bool, String) = sqlx::query_as(
        "SELECT rooms_sparked_lifetime, sparks_joined_lifetime, current_streak_days,
                best_streak_days, is_founding_regular, updated_at
         FROM web_v1.member_voice_seeding WHERE member_id = '101' AND season_id = '2020-Q2'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        profile,
        (15, 3, 0, 10, true, "2020-07-07T00:00:00.000Z".into())
    );
    let badge_only: (i64, bool, String) = sqlx::query_as(
        r#"SELECT rooms_sparked_season, is_founding_regular, lobby_starter_tier
         FROM web_v1.member_voice_seeding
         WHERE member_id = '104'
           AND season_id = to_char(date_trunc('week', now() AT TIME ZONE 'UTC'), 'YYYY-"Q"Q')"#,
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(badge_only, (0, true, "none".into()));
    let active_streak: i32 = sqlx::query_scalar(
        "SELECT current_streak_days FROM web_v1.member_voice_seeding
         WHERE member_id = '102' AND season_id = '2020-Q2'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(active_streak, 5);

    let board: Vec<(String, i64, i64, i32, bool)> = sqlx::query_as(
        "SELECT season_id, rooms_sparked, solo_seed_days, current_streak_days, is_founding_regular
         FROM web_v1.voice_seeding_leaderboard
         WHERE member_id = '101' AND season_id IN ('2020-Q2', '2020-Q3', 'all')
         ORDER BY season_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        board,
        [
            ("2020-Q2".into(), 10, 10, 0, true),
            ("2020-Q3".into(), 2, 1, 0, true),
            ("all".into(), 15, 11, 0, true),
        ]
    );
    fixture.close().await.unwrap();
}

#[tokio::test]
async fn guild_summary_is_a_single_guild_aggregate_with_a_rolling_30_day_window() {
    let fixture = connect().await;
    let pool = fixture.pool();
    let summary = || {
        sqlx::query_as::<_, (i64, i64, Option<String>)>(
            "SELECT * FROM web_v1.voice_seeding_guild_summary",
        )
        .fetch_one(pool)
    };
    assert_eq!(summary().await.unwrap(), (0, 0, None));
    sqlx::raw_sql(include_str!("../fixtures/voice_seeding_summary.sql"))
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        summary().await.unwrap(),
        (1, 1, Some("2026-08-02T12:00:00.000Z".into()))
    );
    fixture.close().await.unwrap();
}
