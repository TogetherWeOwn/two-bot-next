use sqlx::{pool::PoolConnection, PgConnection, Postgres};
use two_bot_cutover::{
    db::CutoverDb,
    member_erasure::{erase_member, ErasureMode},
    privacy::{
        opt_out_member,
        steam_import::{refresh, RefreshError},
    },
    retention::{
        cancel_guild_purge, fulfill_user_deletion, handle_guild_delete, request_user_deletion,
    },
};
use two_bot_testsupport::TestDatabase;

pub const ERASED: &str = "123456789012345678";
pub const SURVIVOR: &str = "123456789012345681";
const GUILD: &str = "1545644954272137297";
const PENDING: &str = "123456789012345679";
const GUILD_WITNESS: &str = "123456789012345699";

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
        databases.seed_guild().await?;
        let reader = databases.reader().await?;
        Ok(Some((databases, reader)))
    }

    async fn seed_guild(&self) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
            .bind(GUILD)
            .bind(GUILD_WITNESS)
            .execute(self.bot.pool())
            .await?;
        Ok(())
    }

    pub async fn probe_guild_departure(
        &self,
        reader: &mut PgConnection,
        guild: &str,
    ) -> Result<[Result<(), RefreshError>; 2], sqlx::Error> {
        let target = self.bot.pool();
        handle_guild_delete(target, guild, None).await?;
        let queued = refresh(reader, target, guild).await;
        cancel_guild_purge(target, guild).await?;
        sqlx::query("DELETE FROM members WHERE guild_id = $1")
            .bind(guild)
            .execute(target)
            .await?;
        let departed = refresh(reader, target, guild).await;
        self.seed_guild().await?;
        Ok([queued, departed])
    }

    pub async fn refresh_guards_hold(
        &self,
        reader: &mut PgConnection,
        guild: &str,
    ) -> Result<bool, sqlx::Error> {
        let target = self.bot.pool();
        let mut owner = self.web.pool().acquire().await?;
        let wrong_role = refresh(&mut owner, target, guild).await;

        let mut competing = target.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('steam_import:' || $1, 0))")
            .bind(guild)
            .execute(&mut *competing)
            .await?;
        let busy = refresh(reader, target, guild).await;
        competing.rollback().await?;

        let original: time::OffsetDateTime =
            sqlx::query_scalar("SELECT linked_at FROM fixture_links WHERE discord_user_id = $1")
                .bind(ERASED)
                .fetch_one(&mut *owner)
                .await?;
        sqlx::query(
            "UPDATE fixture_links SET linked_at = clock_timestamp() + interval '1 day' WHERE discord_user_id = $1",
        ).bind(ERASED).execute(&mut *owner).await?;
        let future = refresh(reader, target, guild).await;
        sqlx::query("UPDATE fixture_links SET linked_at = $2 WHERE discord_user_id = $1")
            .bind(ERASED)
            .bind(original)
            .execute(&mut *owner)
            .await?;

        sqlx::raw_sql(
            "INSERT INTO fixture_links (discord_user_id, steam_id64)
             SELECT n::text, n::text FROM generate_series(100000000000000001::bigint, 100000000000010001::bigint) AS n",
        ).execute(&mut *owner).await?;
        let too_many_links = refresh(reader, target, guild).await;
        sqlx::query("DELETE FROM fixture_links WHERE discord_user_id < '110000000000000000'")
            .execute(&mut *owner)
            .await?;

        sqlx::query(
            "INSERT INTO fixture_games (discord_user_id, app_id, playtime_forever_min)
             SELECT $1, n, 0 FROM generate_series(100, 250100) AS n",
        )
        .bind(ERASED)
        .execute(&mut *owner)
        .await?;
        let too_many_games = refresh(reader, target, guild).await;
        sqlx::query("DELETE FROM fixture_games WHERE app_id >= 100")
            .execute(&mut *owner)
            .await?;

        let departure = self.probe_guild_departure(reader, guild).await?;
        let request: String = sqlx::query_scalar(
            "SELECT request_id FROM retention_deletion_requests WHERE guild_id = $1 AND user_id = $2",
        ).bind(guild).bind(PENDING).fetch_one(target).await?;
        fulfill_user_deletion(target, &request).await?;
        let refreshed = refresh(reader, target, guild).await;
        let suppressed: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT FROM steam_member_links WHERE guild_id = $1 AND discord_user_id = $2)",
        ).bind(guild).bind(PENDING).fetch_one(target).await?;

        Ok(wrong_role == Err(RefreshError::Contract)
            && busy == Err(RefreshError::Busy)
            && future == Err(RefreshError::Source)
            && too_many_links == Err(RefreshError::Snapshot)
            && too_many_games == Err(RefreshError::Snapshot)
            && departure
                .into_iter()
                .all(|result| result == Err(RefreshError::Destination))
            && refreshed.is_ok()
            && suppressed)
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
        request_user_deletion(target, guild, PENDING).await?;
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
