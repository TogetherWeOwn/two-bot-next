use sqlx::{PgConnection, PgPool};
use two_bot_cutover::{
    db::CutoverDb,
    member_erasure::{erase_member, ErasureMode},
    privacy::{opt_back_in, opt_out_member},
    retention::{fulfill_user_deletion, request_user_deletion},
    steam_import::{refresh, RefreshError, RefreshOutcome},
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const OTHER_GUILD: &str = "1545644954272137298";
const MEMBER_A: &str = "123456789012345678";
const MEMBER_B: &str = "123456789012345679";
const MEMBER_C: &str = "123456789012345680";
const MEMBER_D: &str = "123456789012345681";

async fn apply(web: &mut PgConnection, bot: &PgPool, links: u64, games: u64) {
    assert_eq!(
        refresh(web, bot, GUILD).await.expect("refresh fixture"),
        RefreshOutcome::Refreshed { links, games }
    );
}

async fn stored(bot: &PgPool, member: &str) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM steam_member_links WHERE guild_id = $1 AND discord_user_id = $2),
                (SELECT count(*) FROM steam_member_games WHERE guild_id = $1 AND discord_user_id = $2)",
    )
    .bind(GUILD)
    .bind(member)
    .fetch_one(bot)
    .await
    .expect("count member's snapshot rows")
}

#[derive(Debug, sqlx::FromRow)]
struct Rollup {
    app_id: i64,
    discord_user_id: Option<String>,
    steam_owners: i64,
    steam_recent_players: i64,
    steam_lifetime_minutes: i64,
    steam_reported_2w_minutes: Option<i64>,
    discord_online_owners: i64,
    discord_playing_owners: i64,
    discord_voice_owners: i64,
    discord_voice_seconds: i64,
}

async fn rollup(bot: &PgPool, app: Option<i64>) -> Vec<Rollup> {
    sqlx::query_as(include_str!("../../../sql/steam_activity_rollup.sql"))
        .bind(GUILD)
        .bind(app)
        .fetch_all(bot)
        .await
        .expect("private Steam and Discord rollup")
}

async fn check_rollups(bot: &PgPool) {
    sqlx::query(
        "INSERT INTO event_store
          (event_type, guild_id, user_id, event_time, dedup_key, presence_status, activity_type)
         VALUES ('PRESENCE_UPDATE', $1, $2, now() - interval '1 hour', 'presence:live', 'online', 0),
                ('PRESENCE_UPDATE', $1, $2, now() - interval '2 hours', 'presence:repeat', 'idle', NULL),
                ('PRESENCE_UPDATE', $1, $3, now() - interval '15 days', 'presence:old', 'online', 0),
                ('PRESENCE_UPDATE', $4, $3, now(), 'presence:other-guild', 'online', 0)",
    )
    .bind(GUILD)
    .bind(MEMBER_A)
    .bind(MEMBER_B)
    .bind(OTHER_GUILD)
    .execute(bot)
    .await
    .expect("seed presence events");
    sqlx::query(
        r#"INSERT INTO events (event_type, guild_id, member_id, occurred_at, source, metadata, idempotency_key)
           VALUES ('voice_session_end', $1, $2, now() - interval '1 hour', 'fixture',
                   '{"startKnown":true,"durationSeconds":120}', 'voice:live'),
                  ('voice_session_ended', $1, $3, now(), 'fixture', '{bad json', 'voice:invalid'),
                  ('voice_session_end', $1, $3, now(), 'fixture',
                   '{"startKnown":false,"durationSeconds":100}', 'voice:unknown-start')"#,
    )
    .bind(GUILD)
    .bind(MEMBER_A)
    .bind(MEMBER_B)
    .execute(bot)
    .await
    .expect("seed voice session ends");

    let totals = rollup(bot, None).await;
    assert_eq!(totals.len(), 2);
    assert!(totals.iter().all(|row| row.discord_user_id.is_none()));
    let game = &totals[0];
    assert_eq!(game.app_id, 10);
    assert_eq!(game.steam_owners, 2);
    assert_eq!(game.steam_recent_players, 1);
    assert_eq!(game.steam_lifetime_minutes, 300);
    assert_eq!(game.steam_reported_2w_minutes, Some(45));
    assert_eq!(game.discord_online_owners, 1);
    assert_eq!(game.discord_playing_owners, 1);
    assert_eq!(game.discord_voice_owners, 1);
    assert_eq!(game.discord_voice_seconds, 120);
    let members = rollup(bot, Some(10)).await;
    assert_eq!(members.len(), 3);
    assert_eq!(members[1].discord_user_id.as_deref(), Some(MEMBER_A));
    assert_eq!(members[1].discord_voice_seconds, 120);
    assert_eq!(members[2].discord_user_id.as_deref(), Some(MEMBER_B));
    assert_eq!(members[2].steam_reported_2w_minutes, None);
    assert_eq!(members[2].discord_voice_seconds, 0);
}

#[tokio::test]
async fn steam_snapshot_rollups_and_privacy_paths() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must provide the disposable Steam contract databases"
        );
        return;
    };
    let bot = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .expect("migrated bot database");
    let web = TestDatabase::create(&url, &sqlx::migrate::Migrator::with_migrations(vec![]))
        .await
        .expect("isolated web database");
    sqlx::raw_sql(include_str!("fixtures/steam_bot_v1.sql"))
        .execute(web.pool())
        .await
        .expect("install bot_v1 fixture");
    let mut reader = web
        .pool()
        .acquire()
        .await
        .expect("fixture reader connection");
    assert_eq!(
        refresh(&mut reader, bot.pool(), GUILD).await,
        Err(RefreshError::Contract),
        "the web owner credential cannot be used"
    );
    sqlx::query("SET ROLE two_bot_reader")
        .execute(&mut *reader)
        .await
        .expect("use the restricted reader role");
    assert!(sqlx::query("SELECT discord_user_id FROM fixture_links")
        .fetch_one(&mut *reader)
        .await
        .is_err());
    apply(&mut reader, bot.pool(), 4, 4).await;
    check_rollups(bot.pool()).await;

    let mut lock = bot.pool().begin().await.expect("overlap transaction");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('steam_import:' || $1, 0))")
        .bind(GUILD)
        .execute(&mut *lock)
        .await
        .expect("simulate the scheduled import already running");
    assert_eq!(
        refresh(&mut reader, bot.pool(), GUILD).await,
        Ok(RefreshOutcome::Busy)
    );
    lock.rollback().await.expect("release refresh lock");

    for bad_versions in [
        "('2.0', now())",
        "('1.0', now()), ('1.0', now())",
        "('1.0', NULL)",
    ] {
        // Only the synthetic metadata differs. The contract refuses all three
        // cases before using the changed source rows.
        let statement = format!(
            "DELETE FROM fixture_contract; INSERT INTO fixture_contract VALUES {bad_versions}"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(web.pool())
            .await
            .expect("fixture metadata");
        assert_eq!(
            refresh(&mut reader, bot.pool(), GUILD).await,
            Err(RefreshError::Contract)
        );
        assert_eq!(stored(bot.pool(), MEMBER_A).await, (1, 1));
    }
    sqlx::raw_sql(
        "DELETE FROM fixture_contract; INSERT INTO fixture_contract VALUES ('1.0', now());",
    )
    .execute(web.pool())
    .await
    .expect("restore v1 metadata");
    sqlx::query("UPDATE fixture_games SET playtime_forever_min = -1 WHERE discord_user_id = $1")
        .bind(MEMBER_A)
        .execute(web.pool())
        .await
        .expect("malformed snapshot");
    assert_eq!(
        refresh(&mut reader, bot.pool(), GUILD).await,
        Err(RefreshError::Snapshot)
    );
    assert_eq!(stored(bot.pool(), MEMBER_A).await, (1, 1));
    sqlx::query("UPDATE fixture_games SET playtime_forever_min = 230 WHERE discord_user_id = $1")
        .bind(MEMBER_A)
        .execute(web.pool())
        .await
        .expect("repair fixture snapshot");

    sqlx::query(
        "ALTER TABLE steam_member_games ADD CONSTRAINT fixture_rejects_changed_game
         CHECK (playtime_forever_min < 300)",
    )
    .execute(bot.pool())
    .await
    .expect("install destination failure fixture");
    sqlx::query("UPDATE fixture_games SET playtime_forever_min = 300 WHERE discord_user_id = $1")
        .bind(MEMBER_A)
        .execute(web.pool())
        .await
        .expect("seed a valid source snapshot the destination rejects");
    assert_eq!(
        refresh(&mut reader, bot.pool(), GUILD).await,
        Err(RefreshError::Destination)
    );
    assert_eq!(
        rollup(bot.pool(), Some(10)).await[0].steam_lifetime_minutes,
        300
    );
    sqlx::query("ALTER TABLE steam_member_games DROP CONSTRAINT fixture_rejects_changed_game")
        .execute(bot.pool())
        .await
        .expect("remove destination failure fixture");
    apply(&mut reader, bot.pool(), 4, 4).await;
    assert_eq!(
        rollup(bot.pool(), Some(10)).await[0].steam_lifetime_minutes,
        370
    );

    let privacy = CutoverDb::from_pool(bot.pool().clone());
    opt_out_member(&privacy, OTHER_GUILD, MEMBER_A, "fixture")
        .await
        .expect("other guild opt-out");
    assert_eq!(stored(bot.pool(), MEMBER_A).await, (1, 1));
    opt_out_member(&privacy, GUILD, MEMBER_A, "fixture")
        .await
        .expect("local opt-out");
    assert_eq!(stored(bot.pool(), MEMBER_A).await, (0, 0));
    apply(&mut reader, bot.pool(), 3, 3).await;
    assert_eq!(rollup(bot.pool(), Some(10)).await[0].steam_owners, 1);

    let request_id = request_user_deletion(bot.pool(), GUILD, MEMBER_B)
        .await
        .expect("same queue used by /privacy delete");
    assert!(rollup(bot.pool(), Some(10)).await.is_empty());
    fulfill_user_deletion(bot.pool(), &request_id)
        .await
        .expect("fulfill /privacy delete");
    assert_eq!(stored(bot.pool(), MEMBER_B).await, (0, 0));

    let counts = erase_member(
        bot.pool(),
        GUILD,
        MEMBER_C,
        ErasureMode::Execute { actor: "fixture" },
    )
    .await
    .expect("operator erasure");
    for table in ["steam_member_links", "steam_member_games"] {
        assert!(counts
            .iter()
            .any(|count| count.table == table && count.rows == 1));
    }
    apply(&mut reader, bot.pool(), 1, 1).await;
    assert_eq!(stored(bot.pool(), MEMBER_B).await, (0, 0));
    assert_eq!(stored(bot.pool(), MEMBER_C).await, (0, 0));
    assert_eq!(stored(bot.pool(), MEMBER_D).await, (1, 1));

    // A local opt-in needs the web view's consent as well. Unlinking removes
    // the link and game, and an empty successful snapshot clears the guild.
    assert!(opt_back_in(&privacy, GUILD, MEMBER_A)
        .await
        .expect("local opt-in"));
    sqlx::query("UPDATE fixture_links SET opted_in = false WHERE discord_user_id = $1")
        .bind(MEMBER_A)
        .execute(web.pool())
        .await
        .expect("web opt-out");
    sqlx::query("DELETE FROM fixture_links WHERE discord_user_id = $1")
        .bind(MEMBER_D)
        .execute(web.pool())
        .await
        .expect("web unlink");
    apply(&mut reader, bot.pool(), 0, 0).await;
    assert_eq!(stored(bot.pool(), MEMBER_D).await, (0, 0));
    assert!(rollup(bot.pool(), None).await.is_empty());

    sqlx::query(
        "UPDATE fixture_links SET linked_at = clock_timestamp() WHERE discord_user_id = $1",
    )
    .bind(MEMBER_C)
    .execute(web.pool())
    .await
    .expect("fresh explicitly opted-in link");
    apply(&mut reader, bot.pool(), 1, 1).await;
    assert_eq!(stored(bot.pool(), MEMBER_C).await, (1, 1));

    drop(reader);
    web.close().await.expect("close web fixture");
    bot.close().await.expect("close bot fixture");
}
