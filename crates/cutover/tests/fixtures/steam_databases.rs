use sqlx::{pool::PoolConnection, Postgres};
use two_bot_testsupport::TestDatabase;

pub struct SteamDatabases {
    pub bot: TestDatabase,
    web: TestDatabase,
}

impl SteamDatabases {
    pub async fn create() -> Result<Option<Self>, Box<dyn std::error::Error>> {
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
        Ok(Some(Self { bot, web }))
    }

    pub async fn reader(&self) -> Result<PoolConnection<Postgres>, sqlx::Error> {
        let mut connection = self.web.pool().acquire().await?;
        sqlx::query("SET ROLE two_bot_reader")
            .execute(&mut *connection)
            .await?;
        Ok(connection)
    }

    pub async fn set_contract_version(&self, version: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE fixture_contract SET version = $1")
            .bind(version)
            .execute(self.web.pool())
            .await?;
        Ok(())
    }

    pub async fn empty_v1_snapshot(&self) -> Result<(), sqlx::Error> {
        self.set_contract_version("1.0").await?;
        sqlx::query("UPDATE fixture_links SET opted_in = false")
            .execute(self.web.pool())
            .await?;
        Ok(())
    }

    pub async fn game_count(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*) FROM steam_member_games")
            .fetch_one(self.bot.pool())
            .await
    }

    pub async fn close(self) -> Result<(), Box<dyn std::error::Error>> {
        self.web.close().await?;
        self.bot.close().await?;
        Ok(())
    }
}
