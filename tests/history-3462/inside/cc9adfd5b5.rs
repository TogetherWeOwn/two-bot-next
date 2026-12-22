//! Fix c9adfd5b5 (#1336): when a welcome fails, the gateway's error says why.
//! The old error was the same line for every cause.

use super::*;

/// The gateway's error after it could not welcome a new member.
async fn failed_welcome(discord_is_down: bool) -> String {
    let db = TestDb::new().await;
    let mock = discord(
        Arc::new(AtomicBool::new(discord_is_down)),
        PauseAt::UnavailableMember,
    )
    .await;
    let mut error = String::new();
    let result = bounded(async {
        let mut gateway = gateway(false).await;
        let mut runner = spawn_onboarding(&db, &mock, &gateway.mock.url, "legacy").await;
        gateway.mock.authentication().await;
        wait_sequence(&db.store, 1).await;
        if !discord_is_down {
            sqlx::query("ALTER TABLE guild_settings RENAME TO missing")
                .execute(&db.pool)
                .await
                .unwrap();
        }
        gateway
            .send(member_add(2, false, &joined_at_wire(RECEIPT_AT)))
            .await;
        error = (&mut runner.task).await.unwrap().unwrap_err().to_string();
    })
    .await;
    cleanup(db, Some(mock), result).await;
    error
}

#[tokio::test]
async fn different_causes_give_different_errors() {
    let discord = failed_welcome(true).await;
    let settings = failed_welcome(false).await;
    assert!(discord.contains("onboarding worker failed"), "{discord}");
    assert!(settings.contains("onboarding worker failed"), "{settings}");
    assert_ne!(discord, settings);
}
