use two_bot_cutover::{
    db::CutoverDb,
    member_erasure::{erase_member, ErasureMode},
    privacy::opt_out_member,
    retention::{fulfill_user_deletion, request_user_deletion},
    steam_import::{refresh, RefreshError, RefreshOutcome},
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const MEMBER_A: &str = "123456789012345678";
const MEMBER_B: &str = "123456789012345679";
const MEMBER_C: &str = "123456789012345680";

#[tokio::test]
async fn fixture_import_validates_replaces_and_respects_privacy(
) -> Result<(), Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI requires a disposable database"
        );
        return Ok(());
    };
    let bot = TestDatabase::create(&url, &sqlx::migrate!("./migrations")).await?;
    let web = TestDatabase::create(&url, &sqlx::migrate::Migrator::with_migrations(vec![])).await?;
    sqlx::raw_sql(include_str!("fixtures/steam_bot_v1.sql"))
        .execute(web.pool())
        .await?;
    let mut reader = web.pool().acquire().await?;
    let target = bot.pool();
    sqlx::query("SET ROLE two_bot_reader")
        .execute(&mut *reader)
        .await?;
    let refreshed = |count| {
        Ok(RefreshOutcome::Refreshed {
            links: count,
            games: count,
        })
    };
    assert_eq!(refresh(&mut reader, target, GUILD).await, refreshed(4));

    sqlx::query("UPDATE fixture_contract SET version = '2.0'")
        .execute(web.pool())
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
        .execute(web.pool())
        .await?;

    opt_out_member(
        &CutoverDb::from_pool(target.clone()),
        GUILD,
        MEMBER_A,
        "fixture",
    )
    .await?;
    let request_id = request_user_deletion(target, GUILD, MEMBER_B).await?;
    fulfill_user_deletion(target, &request_id).await?;
    erase_member(
        target,
        GUILD,
        MEMBER_C,
        ErasureMode::Execute { actor: "fixture" },
    )
    .await?;
    assert_eq!(refresh(&mut reader, target, GUILD).await, refreshed(1));
    sqlx::query("UPDATE fixture_links SET opted_in = false")
        .execute(web.pool())
        .await?;
    assert_eq!(refresh(&mut reader, target, GUILD).await, refreshed(0));
    let remaining: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM steam_member_links), (SELECT count(*) FROM steam_member_games)",
    ).fetch_one(target).await?;
    assert_eq!(remaining, (0, 0));
    drop(reader);
    web.close().await?;
    bot.close().await?;
    Ok(())
}
