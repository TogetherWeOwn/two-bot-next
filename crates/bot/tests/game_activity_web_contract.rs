use two_bot::voice_rooms::game_activity::{persist_guild, GameActivityCollector};
use two_bot_core::{
    apply_web_contract,
    game_activity::{ActivitySnapshot, ActivityType, PresenceDelta},
};
use two_bot_testsupport::TestDatabase;

fn observe(collector: &GameActivityCollector, guild: u64, member: u64, game: &str, at: i64) {
    collector.observe_presence(
        guild,
        PresenceDelta {
            user_key: member.to_string(),
            observed_at_ms: at,
            activities: vec![ActivitySnapshot {
                activity_type: ActivityType::Playing,
                name: game.to_owned(),
                application_id: None,
                details: Some("private-profile-text".to_owned()),
                state: None,
                party_size: None,
                assets: false,
                button_labels: Vec::new(),
                button_urls: Vec::new(),
                stream_url: None,
            }],
        },
    );
    collector.observe_join(guild, member, at);
}

#[tokio::test]
async fn website_reports_only_eligible_guild_game_cohorts() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    let pool = db.pool();
    apply_web_contract(pool).await.unwrap();
    sqlx::raw_sql(
        "UPDATE web_contract_meta SET guild_id = '7';
         INSERT INTO privacy_opt_outs (guild_id, member_id, opted_out_at)
             VALUES ('7', '42', now() - interval '1 hour');
         INSERT INTO member_exclusions (guild_id, member_id, reason, updated_at)
             VALUES ('7', '43', 'raid', now()::text);
         INSERT INTO game_activity_guild_aggregates (guild_id, game, session_count)
             VALUES ('7', 'Apex Legends', 1000), ('7', 'War Thunder', 1000);
         UPDATE game_activity_guild_aggregates
         SET web_sample_at = now() - interval '192 hours',
             web_sessions_by_day = jsonb_build_object((today - 31)::text, 999, (today - 8)::text, 7)
         FROM (SELECT (now() AT TIME ZONE 'UTC')::date - DATE '1970-01-01' AS today) days
         WHERE guild_id = '7' AND game = 'Apex Legends';",
    )
    .execute(pool)
    .await
    .unwrap();
    let now: i64 = sqlx::query_scalar("SELECT (extract(epoch FROM now()) * 1000)::bigint - 1000")
        .fetch_one(pool)
        .await
        .unwrap();

    let collector = GameActivityCollector::new();
    for member in [42, 43, 44, 45, 46] {
        observe(&collector, 7, member, "Apex Legends", now);
    }
    for member in [51, 52, 53] {
        observe(&collector, 7, member, "private-username-123456789", now);
        observe(&collector, 8, member, "Minecraft", now);
    }
    observe(&collector, 7, 47, "Fortnite", now);
    for guild in [7, 8] {
        persist_guild(pool, &collector, guild, 900_000, now)
            .await
            .unwrap();
    }

    let read = || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT to_jsonb(game) FROM web_v1.guild_game_activity game",
        )
        .fetch_all(pool)
    };
    let games = read().await.unwrap();
    let [game] = games.as_slice() else {
        panic!("expected exactly one public game")
    };
    let last_active = game["last_active_at"].as_str().unwrap();
    assert!(last_active.ends_with(":00:00.000Z"));
    assert_eq!(
        *game,
        serde_json::json!({
            "game_slug": "apex-legends",
            "game_name": "Apex Legends",
            "active_presence_count": 3,
            "active_voice_count": 3,
            "session_count_7d": 3,
            "session_count_30d": 10,
            "last_active_at": last_active,
        })
    );
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ('7', '44')")
        .execute(pool)
        .await
        .unwrap();
    let game = &read().await.unwrap()[0];
    assert!(game["active_presence_count"].is_null());
    assert!(game["active_voice_count"].is_null());
    assert_eq!(game["session_count_30d"], 10);
    sqlx::query(
        "UPDATE game_activity_guild_aggregates
         SET web_sessions_by_day = jsonb_build_object(
             ((now() AT TIME ZONE 'UTC')::date - DATE '1970-01-01' - 30)::text, 99)
         WHERE guild_id = '7' AND game = 'Apex Legends'",
    )
    .execute(pool)
    .await
    .unwrap();
    assert!(read().await.unwrap().is_empty());
    db.close().await.unwrap();
}
