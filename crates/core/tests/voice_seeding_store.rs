#![cfg(feature = "db")]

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
