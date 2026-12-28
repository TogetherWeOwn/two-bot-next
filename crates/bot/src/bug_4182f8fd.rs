use crate::join_risk_runtime::{SettingsSource, StoreSettings};
use two_bot_core::join_risk_store::{JoinRiskClaim, JoinRiskStore};
use two_bot_core::raid::{JoinRiskInput, JoinRiskPolicy};
use two_bot_cutover::parse::date_to_snowflake;
use two_bot_cutover::settings::SettingsStore;
use two_bot_cutover::STAGING_GUILD_ID;
use two_bot_testsupport::TestDatabase;

async fn second_join(window_seconds: &str) -> (u64, u8, bool) {
    let url = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    let settings = SettingsStore::new(db.pool());
    for (key, value) in [
        ("TWO_JOIN_RISK_WINDOW_SECONDS", window_seconds),
        ("TWO_JOIN_RISK_THRESHOLD", "2"),
        ("DISCORD_STAFF_ALERT_CHANNEL_ID", "123456789012345678"),
    ] {
        settings
            .set(STAGING_GUILD_ID, key, Some(value.into()), "fixture")
            .await
            .unwrap();
    }
    let guild = STAGING_GUILD_ID.parse().unwrap();
    let live = StoreSettings::new(db.pool().clone(), guild, Default::default())
        .current()
        .await
        .unwrap();
    assert_eq!(
        live.tuning.window_seconds(),
        window_seconds.parse::<f64>().unwrap()
    );
    assert_eq!(live.tuning.threshold(), 2.0);
    assert!(live.staff_channel.is_some());
    let policy = JoinRiskPolicy::new(
        STAGING_GUILD_ID.into(),
        live.tuning.window_seconds(),
        live.tuning.threshold(),
        live.bulk_join_window_until_ms,
    )
    .unwrap();
    let store = JoinRiskStore::from_pool(db.pool().clone());
    // The worker reads SystemTime. Pass fixed processing times at its store boundary.
    let record = |now_ms: i64| {
        let created = now_ms - 2 * 86_400_000;
        let input = JoinRiskInput {
            guild_id: STAGING_GUILD_ID.into(),
            member_id: date_to_snowflake(created as u64),
            member_is_bot: false,
            account_created_at_ms: created,
            joined_at_ms: Some(now_ms),
            source: "unknown".into(),
        };
        store.record(policy.prepare(&input, now_ms).unwrap(), now_ms)
    };
    const NOW: i64 = 1_790_780_400_000;
    assert!(matches!(
        record(NOW - 60_000).await.unwrap(),
        JoinRiskClaim::Persisted { join_count: 1, .. }
    ));
    let JoinRiskClaim::Persisted {
        evidence,
        join_count,
    } = record(NOW).await.unwrap()
    else {
        panic!("distinct second join was treated as a duplicate");
    };
    db.close().await.unwrap();
    (
        join_count,
        evidence.score,
        evidence.staff_message(true).is_some(),
    )
}

#[tokio::test]
async fn control_two_joins_a_minute_apart_alert_staff_with_a_60_0005_second_window() {
    assert_eq!(second_join("60.0005").await, (2, 3, true));
}

/// bug 4182f8fd: staff get an alert when both joins fall just inside the window.
#[tokio::test]
async fn bug_4182f8fd_staff_get_an_alert_when_both_joins_fall_just_inside_the_window() {
    assert_eq!(
        second_join("60.0000001").await,
        (2, 3, true),
        "bug 4182f8fd"
    );
}
