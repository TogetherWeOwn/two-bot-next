//! Regression for #1336: every failed welcome gave the gateway the same error, whatever the cause.

use super::*;

/// The gateway's error when Discord is down, or else when a settings table is missing.
async fn failed_welcome(discord_is_down: bool) -> String {
    let db = TestDb::new().await;
    let down = Arc::new(AtomicBool::new(discord_is_down));
    let mock = discord(down, PauseAt::UnavailableMember).await;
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
async fn a_failed_welcome_says_why_it_failed() {
    let discord = failed_welcome(true).await;
    assert!(
        discord.contains("onboarding worker failed (discord)"),
        "{discord}"
    );
    let settings = failed_welcome(false).await;
    assert!(
        settings.contains("onboarding worker failed (settings)"),
        "{settings}"
    );
}
