#![cfg(feature = "db")]

use two_bot_core::leveling_store as store;
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1_545_644_954_272_137_297;
const A: u64 = 100_000_000_000_000_001;
const B: u64 = 100_000_000_000_000_002;

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated test database")
}

#[tokio::test]
async fn spark_pair_and_member_caps_serialize_with_atomic_leveling(
) -> Result<(), store::LevelingStoreError> {
    use sqlx::raw_sql;
    use two_bot_core::voice_seeding::SparkCandidate;
    use two_bot_core::voice_seeding_store::record_spark;

    let fixture = database().await;
    let pool = fixture.pool();
    let execute = |sql: &'static str| raw_sql(sql).execute(pool);
    let day_ms = 86_400_000;
    let now = two_bot_core::funnel::now_millis_for_test() as u64;
    let midnight = now / day_ms * day_ms - day_ms;
    let award = |channel, candidate| record_spark(pool, GUILD, channel, candidate);
    let spark = |starter_id, joiner_id, mature: u64| SparkCandidate {
        starter_id,
        joiner_id,
        solo_eligible_since_ms: mature - 420_000,
        overlap_since_ms: mature - 300_000,
    };
    let first = spark(A, B, midnight - 60_000);
    let reversed = spark(B, A, midnight - 60_000);
    execute(include_str!("fixtures/spark_ceiling.sql")).await?;
    assert!(award(1, first).await?.is_none());
    execute(include_str!("fixtures/spark_rollback.sql")).await?;
    sqlx::query(include_str!("fixtures/spark_seasonal_ceiling.sql"))
        .bind(two_bot_core::leveling::season_id_for_ms(
            first.matured_at_ms() as i64,
        ))
        .execute(pool)
        .await?;
    assert!(award(1, first).await?.is_none());
    execute(include_str!("fixtures/spark_seasonal_rollback.sql")).await?;

    let (one, two) = tokio::join!(award(1, first), award(2, reversed),);
    let (one, two) = (one?, two?);
    assert_ne!(one.is_some(), two.is_some());
    let winner = one.or(two).unwrap();
    assert_eq!([winner[0].awarded, winner[1].awarded], [75, 50]);
    assert!(award(1, first).await?.is_none());
    assert!(award(2, spark(B, A, midnight + 60_000)).await?.is_none());
    let accepted = spark(B, A, midnight + 14_340_000);
    assert!(award(2, accepted).await?.is_some());

    let time = midnight + 18_000_000;
    let (c, d, e) = tokio::join!(
        award(3, spark(A, B + 1, time)),
        award(4, spark(B + 2, A, time)),
        award(5, spark(A, B + 3, time)),
    );
    assert_eq!([c?, d?, e?].iter().flatten().count(), 2);
    execute(include_str!("fixtures/spark_totals.sql")).await?;
    let other = |candidate| record_spark(pool, GUILD + 1, 2, candidate);
    let mut short = accepted;
    short.solo_eligible_since_ms += 1;
    assert!(other(short).await?.is_none());
    let reversed = other(accepted).await?.expect("credit in the other guild");
    assert_eq!(reversed.map(|award| award.awarded), [75, 50]);
    assert!(other(spark(B, A + 2, midnight - 2 * day_ms))
        .await?
        .is_some());
    execute(include_str!("fixtures/spark_gap.sql")).await?;
    assert!(other(spark(B, A + 3, midnight - day_ms)).await?.is_some());
    execute(include_str!("fixtures/spark_bridge.sql")).await?;
    let now = sqlx::query_scalar::<_, i64>(
        "SELECT floor(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint",
    )
    .fetch_one(pool)
    .await? as u64;
    for (mature, accepted) in [
        (now - 90 * day_ms, false),
        (now + 120_000, false),
        (now + 10_000, true),
    ] {
        assert_eq!(other(spark(B, A + 4, mature)).await?.is_some(), accepted);
    }
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn solo_flush_is_capped_idempotent_and_split_at_utc_midnight(
) -> Result<(), store::LevelingStoreError> {
    use two_bot_core::lobby_beacon_store::set_permanent_quiet;
    use two_bot_core::voice_seeding_store::{
        grant_founding_regular, leaderboard_opted_out, record_solo, set_leaderboard_opt_out,
    };

    let fixture = database().await;
    let pool = fixture.pool();
    let (guild, member) = (GUILD, A);
    let midnight = two_bot_core::funnel::now_millis_for_test().div_euclid(86_400_000) as u64
        * 86_400_000
        - 86_400_000;
    let flush = (member, midnight - 1_350_000..midnight + 3_750_000);
    let amounts: Vec<_> = record_solo(pool, guild, 1, flush.clone(), 60)
        .await?
        .into_iter()
        .map(|award| award.awarded)
        .collect();
    assert_eq!(amounts, [40, 120]);
    assert!(record_solo(pool, guild, 1, flush, 60).await?.is_empty());
    sqlx::query("UPDATE member_season_xp SET decayed_weeks = 1")
        .execute(pool)
        .await?;
    let seasonal_state = || {
        sqlx::query_as::<_, (String, i64, time::OffsetDateTime, i32)>(
            "SELECT season_id, seasonal_xp, updated_at, decayed_weeks FROM member_season_xp
             WHERE guild_id = $1 AND member_id = $2 ORDER BY season_id",
        )
        .bind(guild.to_string())
        .bind(member.to_string())
        .fetch_all(pool)
    };
    let seasonal_before_cap = seasonal_state().await?;
    let capped = record_solo(
        pool,
        guild,
        1,
        (member, midnight + 3_750_000..midnight + 4_050_000),
        60,
    )
    .await?;
    assert_eq!(capped[0].awarded, 0);
    assert_eq!(seasonal_state().await?, seasonal_before_cap);
    let days: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT eligible_solo_seconds, solo_xp_awarded FROM voice_seeding_daily ORDER BY utc_day",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(days, [(1350, 40), (4050, 120)]);
    let streak: (i32, i32) = sqlx::query_as(
        "SELECT current_streak_days, best_streak_days FROM member_voice_seeding_stats",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(streak, (2, 2));
    sqlx::raw_sql(include_str!("fixtures/solo_credit_accounting.sql"))
        .execute(pool)
        .await?;

    let seed = record_solo(pool, guild, 1, (B, midnight..midnight + 300_000), 60).await?;
    assert_eq!(seed[0].awarded, 10);
    let overlap = (B, midnight - 300_000..midnight + 300_000);
    assert!(record_solo(pool, guild, 1, overlap, 60).await?.is_empty());
    sqlx::raw_sql(include_str!("fixtures/solo_overlap_rollback.sql"))
        .execute(pool)
        .await?;

    let cumulative_member = B + 1;
    for completed in 1..=3 {
        let end = midnight + completed * 300_000;
        let block = (cumulative_member, end - 300_000..end);
        let awards = record_solo(pool, guild, 1, block, 60).await?;
        assert_eq!(awards[0].awarded, 10);
        let qualified: bool = sqlx::query_scalar(
            "SELECT qualified_starter_day FROM voice_seeding_daily WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(guild.to_string())
        .bind(cumulative_member.to_string())
        .fetch_one(pool)
        .await?;
        assert_eq!(qualified, completed == 3);
    }
    let cumulative_streak: (i32, i32) = sqlx::query_as(
        "SELECT current_streak_days, best_streak_days FROM member_voice_seeding_stats WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(guild.to_string())
    .bind(cumulative_member.to_string())
    .fetch_one(pool)
    .await?;
    assert_eq!(cumulative_streak, (1, 1));

    assert!(grant_founding_regular(pool, guild, member, "fixture").await?);
    assert!(!grant_founding_regular(pool, guild, member, "fixture").await?);
    let beacon_quiet = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM member_beacon_opt_outs WHERE guild_id = $1 AND member_id = $2)",
        )
        .bind(guild.to_string())
        .bind(member.to_string())
        .fetch_one(pool)
    };
    set_permanent_quiet(pool, guild, member, true).await?;
    assert!(beacon_quiet().await?);
    assert!(!leaderboard_opted_out(pool, guild, member).await?);
    set_permanent_quiet(pool, guild, member, false).await?;
    assert!(set_leaderboard_opt_out(pool, guild, member, true).await?);
    assert!(leaderboard_opted_out(pool, guild, member).await?);
    assert!(!beacon_quiet().await?);
    assert!(set_leaderboard_opt_out(pool, guild, member, false).await?);
    fixture.close().await.expect("drop test database");
    Ok(())
}

#[tokio::test]
async fn analytics_opt_out_suppresses_solo_and_either_spark_role() {
    use two_bot_core::voice_seeding::SparkCandidate;
    use two_bot_core::voice_seeding_store::Credit;

    let fixture = database().await;
    let pool = fixture.pool();
    let now = two_bot_core::funnel::now_millis_for_test() as u64;
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD.to_string())
        .bind(B.to_string())
        .execute(pool)
        .await
        .unwrap();
    Credit::Solo(1, (B, now - 300_000..now))
        .persist(pool, GUILD)
        .await
        .unwrap();
    for (starter_id, joiner_id) in [(A, B), (B, A)] {
        let candidate = SparkCandidate {
            starter_id,
            joiner_id,
            solo_eligible_since_ms: now - 420_000,
            overlap_since_ms: now - 300_000,
        };
        Credit::Spark(1, candidate)
            .persist(pool, GUILD)
            .await
            .unwrap();
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM xp_awards")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    fixture.close().await.unwrap();
}
