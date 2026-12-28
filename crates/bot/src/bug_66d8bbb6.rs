use crate::join_risk_runtime::{SettingsSource, StoreSettings};
use crate::tuning_test_support::vars;
use two_bot_core::join_risk_store::{JoinRiskClaim, JoinRiskStore};
use two_bot_core::raid::{JoinRiskInput, JoinRiskPolicy};
use two_bot_cutover::parse::date_to_snowflake;
use two_bot_cutover::STAGING_GUILD_ID;
use two_bot_testsupport::TestDatabase;

async fn second_join(elapsed_ms: i64) -> (u64, u8, bool, bool) {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    let deployment = vars(&[
        ("TWO_JOIN_RISK_WINDOW_SECONDS", "60.00000000000001"),
        ("TWO_JOIN_RISK_THRESHOLD", "2"),
        ("DISCORD_STAFF_ALERT_CHANNEL_ID", "123456789012345678"),
    ]);
    let settings = StoreSettings::new(
        db.pool().clone(),
        STAGING_GUILD_ID.parse().unwrap(),
        deployment,
    )
    .current()
    .await
    .unwrap();
    assert!(settings.tuning.window_seconds() > 60.0);
    let policy = JoinRiskPolicy::new(
        STAGING_GUILD_ID.into(),
        settings.tuning.window_seconds(),
        settings.tuning.threshold(),
        settings.bulk_join_window_until_ms,
    )
    .unwrap();
    let store = JoinRiskStore::from_pool(db.pool().clone());
    let record = async |now_ms: i64| {
        let created_ms = now_ms - 2 * 86_400_000;
        let input = JoinRiskInput {
            guild_id: STAGING_GUILD_ID.into(),
            member_id: date_to_snowflake(created_ms as u64),
            member_is_bot: false,
            account_created_at_ms: created_ms,
            joined_at_ms: Some(now_ms),
            source: "unknown".into(),
        };
        let observation = policy.prepare(&input, now_ms).unwrap();
        let JoinRiskClaim::Persisted {
            join_count,
            evidence,
        } = store.record(observation, now_ms).await.unwrap()
        else {
            panic!("distinct joins must both persist");
        };
        (
            join_count,
            evidence.score,
            evidence.flagged,
            evidence.staff_message(true).is_some(),
        )
    };

    // The gateway worker reads SystemTime directly. Fix both processing times here.
    let first_ms = 1_785_578_400_000;
    assert_eq!(record(first_ms).await, (1, 1, false, false));
    let second = record(first_ms + elapsed_ms).await;
    db.close().await.unwrap();
    second
}

#[tokio::test]
async fn control_staff_get_an_alert_for_joins_just_under_a_minute_apart() {
    assert_eq!(second_join(59_999).await, (2, 3, true, true));
}

/// bug 66d8bbb6: Staff should get an alert for joins a minute apart when the window exceeds a minute.
#[tokio::test]
async fn bug_66d8bbb6_staff_get_an_alert_for_joins_a_minute_apart_in_a_longer_window() {
    assert_eq!(
        second_join(60_000).await,
        (2, 3, true, true),
        "bug 66d8bbb6"
    );
}
