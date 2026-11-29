#![cfg(feature = "db")]

use two_bot_core::leveling_store as store;
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1_545_644_954_272_137_297;
const A: u64 = 100_000_000_000_000_001;
const B: u64 = 100_000_000_000_000_002;

#[tokio::test]
async fn spark_pair_and_member_caps_serialize_with_atomic_leveling(
) -> Result<(), store::LevelingStoreError> {
    use sqlx::raw_sql;
    use two_bot_core::voice_seeding::SparkCandidate;
    use two_bot_core::voice_seeding_store::record_spark;

    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated test database");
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
    let totals: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM voice_spark_events),
                (SELECT sum(voice_xp)::bigint FROM member_levels),
                (SELECT sum(seasonal_xp)::bigint FROM member_season_xp),
                (SELECT sum(xp) FROM xp_awards WHERE source = 'voice_spark')",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(totals, (4, 500, 500, 500));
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
