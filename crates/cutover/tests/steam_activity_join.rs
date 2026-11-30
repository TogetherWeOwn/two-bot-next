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
    db.set_contract_version("2.0").await?;
    assert_eq!(
        refresh(&mut reader, target, GUILD).await,
        Err(RefreshError::Contract)
    );
    assert_eq!(db.game_count().await?, 4);
    db.empty_v1_snapshot().await?;
    refresh(&mut reader, target, GUILD).await?;
    assert_eq!(db.game_count().await?, 0);
    drop(reader);
    db.close().await
}
