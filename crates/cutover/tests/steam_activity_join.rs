#[path = "fixtures/steam_databases.rs"]
mod fixture;

use fixture::SteamDatabases;
use two_bot_cutover::steam_import::{refresh, RefreshError};

const GUILD: &str = "1545644954272137297";

#[tokio::test]
async fn fixture_contract_requires_v1_and_replaces_all_rows(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = SteamDatabases::create().await? else {
        return Ok(());
    };
    let mut reader = db.reader().await?;
    let target = db.bot.pool();
    refresh(&mut reader, target, GUILD).await?;
    sqlx::query("UPDATE fixture_contract SET version = '2.0'")
        .execute(db.web.pool())
        .await?;
    assert_eq!(
        refresh(&mut reader, target, GUILD).await,
        Err(RefreshError::Contract)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM steam_member_games")
        .fetch_one(target)
        .await?;
    assert_eq!(count, 4);
    sqlx::query("UPDATE fixture_contract SET version = '1.0'")
        .execute(db.web.pool())
        .await?;
    sqlx::query("UPDATE fixture_links SET opted_in = false")
        .execute(db.web.pool())
        .await?;
    refresh(&mut reader, target, GUILD).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM steam_member_games")
        .fetch_one(target)
        .await?;
    assert_eq!(count, 0);
    drop(reader);
    db.close().await
}
