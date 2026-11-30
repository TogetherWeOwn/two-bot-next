use sqlx::{pool::PoolConnection, PgConnection, Postgres};
use two_bot_cutover::{
    db::CutoverDb,
    member_erasure::{erase_member, ErasureMode},
    privacy::{
        opt_out_member,
        steam_import::{refresh, RefreshError},
    },
    retention::request_user_deletion,
};
use two_bot_testsupport::TestDatabase;

pub const ERASED: &str = "123456789012345678";
pub const SURVIVOR: &str = "123456789012345681";

pub struct SteamDatabases {
    pub bot: TestDatabase,
    web: TestDatabase,
}

impl SteamDatabases {
    pub async fn create(
    ) -> Result<Option<(Self, PoolConnection<Postgres>)>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI requires a disposable database"
            );
            return Ok(None);
        };
        let bot = TestDatabase::create(&url, &sqlx::migrate!("./migrations")).await?;
        let empty = sqlx::migrate::Migrator::with_migrations(vec![]);
        let web = TestDatabase::create(&url, &empty).await?;
        sqlx::raw_sql(include_str!("steam_bot_v1.sql"))
            .execute(web.pool())
            .await?;
        let databases = Self { bot, web };
        let reader = databases.reader().await?;
        Ok(Some((databases, reader)))
    }

    async fn reader(&self) -> Result<PoolConnection<Postgres>, sqlx::Error> {
        let mut connection = self.web.pool().acquire().await?;
        sqlx::query("SET ROLE two_bot_reader")
            .execute(&mut *connection)
            .await?;
        Ok(connection)
    }

    async fn set_contract_version(&self, version: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE fixture_contract SET version = $1")
            .bind(version)
            .execute(self.web.pool())
            .await?;
        Ok(())
    }

    pub async fn opt_out_all(&self) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE fixture_links SET opted_in = false")
            .execute(self.web.pool())
            .await?;
        Ok(())
    }

    pub async fn probe_incompatible_contract(
        &self,
        reader: &mut PgConnection,
        guild: &str,
    ) -> Result<(Result<(), RefreshError>, i64), Box<dyn std::error::Error>> {
        let target = self.bot.pool();
        refresh(reader, target, guild).await?;
        self.set_contract_version("2.0").await?;
        let incompatible = refresh(reader, target, guild).await;
        let count = sqlx::query_scalar("SELECT count(*) FROM steam_member_games")
            .fetch_one(target)
            .await?;
        Ok((incompatible, count))
    }

    pub async fn stage_local_privacy(&self, guild: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.set_contract_version("1.0").await?;
        let target = self.bot.pool();
        let db = CutoverDb::from_pool(target.clone());
        opt_out_member(&db, guild, "123456789012345680", "fixture:opt-out").await?;
        request_user_deletion(target, guild, "123456789012345679").await?;
        erase_member(
            target,
            guild,
            ERASED,
            ErasureMode::Execute { actor: "fixture" },
        )
        .await?;
        Ok(())
    }

    pub async fn relink_erased(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE fixture_links SET linked_at = clock_timestamp() WHERE discord_user_id = $1",
        )
        .bind(ERASED)
        .execute(self.web.pool())
        .await?;
        Ok(())
    }

    pub async fn refresh_matches(
        &self,
        reader: &mut PgConnection,
        guild: &str,
        members: &[&str],
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let target = self.bot.pool();
        refresh(reader, target, guild).await?;
        Ok(sqlx::query_scalar(
            "SELECT ARRAY(SELECT discord_user_id FROM steam_member_links WHERE guild_id = $1 ORDER BY discord_user_id) = $2::text[]
                AND ARRAY(SELECT discord_user_id FROM steam_member_games WHERE guild_id = $1 ORDER BY discord_user_id) = $2",
        )
        .bind(guild)
        .bind(members)
        .fetch_one(target)
        .await?)
    }

    pub async fn close(
        self,
        reader: PoolConnection<Postgres>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        drop(reader);
        self.web.close().await?;
        self.bot.close().await?;
        Ok(())
    }
}
