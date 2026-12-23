//! packer primer FROM_DB TO_DB        make the table and store FROM_DB's made-up history as the primer
//! packer pack DB GUILD FROM BEFORE DAYS live|short-lived|ceiling
//!                                    pack every finished day in [FROM, BEFORE), DAYS to a block (see Scope)
//! packer expire DB GUILD old|v12     unpack what retention may delete, then run the bot's own retention
//! packer unpack DB GUILD             put everything back
//! packer meter DB GUILD FROM TO      show how many bits each column of those days costs
//! packer message DB GUILD MESSAGE    show one packed message

use experiment_3467::{Result, Scope, Store};
use sqlx::PgPool;
use two_bot_cutover::retention::{run_retention_with_cutover, RetentionMode, V12Cutover};

async fn open(name: &str) -> Result<PgPool> {
    if !name.starts_with("exp3467_") {
        return Err("only a loopback database named exp3467_* is allowed".into());
    }
    let port = std::env::var("PGPORT").unwrap_or_else(|_| "5432".into());
    let url = format!("postgres://agent_test@127.0.0.1:{port}/{name}?options[TimeZone]=UTC");
    Ok(PgPool::connect(&url).await?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["primer", from, to] => {
            let (from, to) = (open(from).await?, open(to).await?);
            sqlx::raw_sql(include_str!("../../up.sql"))
                .execute(&to)
                .await?;
            let guild: String = sqlx::query_scalar("SELECT guild_id FROM event_store LIMIT 1")
                .fetch_one(&from)
                .await?;
            sqlx::raw_sql(include_str!("../../up.sql"))
                .execute(&from)
                .await?;
            let store = Store::open(&from, Scope::Ceiling).await?;
            let mut db = from.acquire().await?;
            let rows = store
                .read(&mut db, &guild, "2015-01-01", "2100-01-01")
                .await?;
            sqlx::raw_sql(include_str!("../../down.sql"))
                .execute(&mut *db)
                .await?;
            Store::install(&to, rows).await
        }
        ["pack", db, guild, from, before, days, scope] => {
            let pool = open(db).await?;
            let scope = match scope {
                "live" => Scope::Live,
                "short-lived" => Scope::ShortLived,
                "ceiling" => Scope::Ceiling,
                _ => return Err("the scope is live, short-lived or ceiling".into()),
            };
            Store::open(&pool, scope)
                .await?
                .pack(&pool, guild, from, before, days.parse()?)
                .await
        }
        ["meter", db, guild, from, to] => {
            let pool = open(db).await?;
            Store::open(&pool, Scope::Live)
                .await?
                .meter(&pool, guild, from, to)
                .await
        }
        ["expire", db, guild, policy] => {
            let pool = open(db).await?;
            let packed: Option<String> =
                sqlx::query_scalar("SELECT to_regclass('packed_history')::text")
                    .fetch_one(&pool)
                    .await?;
            if packed.is_some() {
                Store::open(&pool, Scope::Live)
                    .await?
                    .thaw_for_retention(&pool, guild)
                    .await?;
            }
            let policy =
                V12Cutover::from_setting((policy == "v12").then_some("2026-01-01T00:00:00Z"));
            run_retention_with_cutover(&pool, RetentionMode::Execute, policy)
                .await
                .map_err(|error| format!("{error:?}"))?;
            Ok(())
        }
        ["unpack", db, guild] => {
            let pool = open(db).await?;
            println!(
                "{} rows back",
                Store::open(&pool, Scope::Live)
                    .await?
                    .thaw_all(&pool, guild)
                    .await?
            );
            Ok(())
        }
        ["message", db, guild, message] => {
            let pool = open(db).await?;
            println!(
                "{:?}",
                Store::open(&pool, Scope::Live)
                    .await?
                    .message(&pool, guild, message)
                    .await?
            );
            Ok(())
        }
        _ => Err("see the top of src/bin/packer.rs".into()),
    }
}
