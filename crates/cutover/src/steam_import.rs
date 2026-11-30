//! Read the web contract as one snapshot and atomically replace the bot copy.

use std::collections::HashSet;

use sqlx::{Connection, PgConnection, PgPool};
use time::OffsetDateTime;

const CONTRACT_VERSION: &str = "1.0";
const MAX_LINKS: usize = 10_000;
const MAX_GAMES: usize = 250_000;
const BATCH: usize = 1_000;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RefreshError {
    #[error("invalid Steam import guild binding")]
    Guild,
    #[error("Steam source read failed")]
    Source,
    #[error("Steam source must use two_bot_reader and exactly one supported contract row")]
    Contract,
    #[error("Steam snapshot exceeded its row limit or contained invalid rows")]
    Snapshot,
    #[error("Steam snapshot could not be applied to the bot database")]
    Destination,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RefreshOutcome {
    Refreshed { links: u64, games: u64 },
    Busy,
}

#[derive(sqlx::FromRow)]
struct Link {
    discord_user_id: String,
    steam_id64: String,
    linked_at: OffsetDateTime,
    profile_public: Option<bool>,
    last_synced_at: Option<OffsetDateTime>,
}

#[derive(sqlx::FromRow)]
struct Game {
    discord_user_id: String,
    app_id: i64,
    playtime_forever_min: i32,
    playtime_2w_min: Option<i32>,
    last_played_at: Option<OffsetDateTime>,
}

async fn read_snapshot(source: &mut PgConnection) -> Result<(Vec<Link>, Vec<Game>), RefreshError> {
    let mut tx = source
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|_| RefreshError::Source)?;
    let versions: Vec<bool> = sqlx::query_scalar(
        "SELECT (version = $1 AND applied_at IS NOT NULL) IS TRUE
         FROM bot_v1.contract_meta WHERE current_user = 'two_bot_reader' LIMIT 2",
    )
    .bind(CONTRACT_VERSION)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| RefreshError::Source)?;
    if versions != [true] {
        return Err(RefreshError::Contract);
    }
    // Cap wire field widths and row counts. The extra byte/row makes an
    // oversized value fail validation instead of accepting a partial copy.
    let links = sqlx::query_as::<_, Link>(
        "SELECT left(discord_user_id, 21) AS discord_user_id,
                left(steam_id64, 21) AS steam_id64,
                linked_at, profile_public, last_synced_at
         FROM bot_v1.member_steam_link LIMIT $1",
    )
    .bind((MAX_LINKS + 1) as i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| RefreshError::Source)?;
    let games = sqlx::query_as::<_, Game>(
        "SELECT left(discord_user_id, 21) AS discord_user_id,
                app_id, playtime_forever_min, playtime_2w_min, last_played_at
         FROM bot_v1.member_steam_games LIMIT $1",
    )
    .bind((MAX_GAMES + 1) as i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| RefreshError::Source)?;
    tx.commit().await.map_err(|_| RefreshError::Source)?;
    validate_snapshot(&links, &games)?;
    Ok((links, games))
}

fn validate_snapshot(links: &[Link], games: &[Game]) -> Result<(), RefreshError> {
    if links.len() > MAX_LINKS || games.len() > MAX_GAMES {
        return Err(RefreshError::Snapshot);
    }
    let mut members = HashSet::with_capacity(links.len());
    for link in links {
        if !crate::is_snowflake(&link.discord_user_id)
            || !crate::is_snowflake(&link.steam_id64)
            || !members.insert(link.discord_user_id.as_str())
        {
            return Err(RefreshError::Snapshot);
        }
    }
    let mut owned = HashSet::with_capacity(games.len());
    for game in games {
        if !members.contains(game.discord_user_id.as_str())
            || !(1..=i64::from(u32::MAX)).contains(&game.app_id)
            || game.playtime_forever_min < 0
            || game.playtime_2w_min.is_some_and(|minutes| minutes < 0)
            || !owned.insert((game.discord_user_id.as_str(), game.app_id))
        {
            return Err(RefreshError::Snapshot);
        }
    }
    Ok(())
}

/// Serialize imports before reading the source. Lock the tables in privacy
/// order and recheck local suppression before replacing the snapshot.
pub async fn refresh(
    source: &mut PgConnection,
    destination: &PgPool,
    guild: &str,
) -> Result<RefreshOutcome, RefreshError> {
    if !crate::is_snowflake(guild) {
        return Err(RefreshError::Guild);
    }
    let mut tx = destination
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await
        .map_err(|_| RefreshError::Destination)?;
    let acquired: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('steam_import:' || $1, 0))",
    )
    .bind(guild)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| RefreshError::Destination)?;
    if !acquired {
        return Ok(RefreshOutcome::Busy);
    }
    let (links, games) = read_snapshot(source).await?;
    let outcome = replace_snapshot(&mut tx, guild, &links, &games)
        .await
        .map_err(|_| RefreshError::Destination)?;
    tx.commit().await.map_err(|_| RefreshError::Destination)?;
    Ok(outcome)
}

fn column<'a, T, V>(rows: &'a [T], select: impl FnMut(&'a T) -> V) -> Vec<V> {
    rows.iter().map(select).collect()
}

async fn replace_snapshot(
    tx: &mut PgConnection,
    guild: &str,
    links: &[Link],
    games: &[Game],
) -> Result<RefreshOutcome, sqlx::Error> {
    sqlx::raw_sql(
        "SET LOCAL lock_timeout = '5s';
         LOCK TABLE public.steam_member_games, public.steam_member_links IN SHARE ROW EXCLUSIVE MODE;",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM public.steam_member_links WHERE guild_id = $1")
        .bind(guild)
        .execute(&mut *tx)
        .await?;
    let mut link_count = 0;
    for chunk in links.chunks(BATCH) {
        link_count += sqlx::query(
            "INSERT INTO public.steam_member_links
                (guild_id, discord_user_id, steam_id64, linked_at, profile_public, last_synced_at)
             SELECT $1, incoming.*
             FROM unnest($2::text[], $3::text[], $4::timestamptz[], $5::bool[], $6::timestamptz[])
                AS incoming(discord_user_id, steam_id64, linked_at, profile_public, last_synced_at)
             WHERE NOT EXISTS (
                SELECT 1 FROM public.privacy_opt_outs
                WHERE guild_id = $1 AND member_id = incoming.discord_user_id
             ) AND NOT EXISTS (
                SELECT 1 FROM public.steam_member_erasure_fences
                WHERE guild_id = $1
                  AND member_key = sha256(convert_to($1 || ':' || incoming.discord_user_id, 'UTF8'))
                  AND erased_at >= incoming.linked_at
             ) AND NOT EXISTS (
                SELECT 1 FROM public.retention_deletion_requests
                WHERE guild_id = $1 AND user_id = incoming.discord_user_id
                  AND (status = 'pending' OR completed_at >= incoming.linked_at)
             )",
        )
        .bind(guild)
        .bind(column(chunk, |link| link.discord_user_id.as_str()))
        .bind(column(chunk, |link| link.steam_id64.as_str()))
        .bind(column(chunk, |link| link.linked_at))
        .bind(column(chunk, |link| link.profile_public))
        .bind(column(chunk, |link| link.last_synced_at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    let mut game_count = 0;
    for chunk in games.chunks(BATCH) {
        game_count += sqlx::query(
            "INSERT INTO public.steam_member_games
                (guild_id, discord_user_id, app_id, playtime_forever_min, playtime_2w_min, last_played_at)
             SELECT $1, incoming.*
             FROM unnest($2::text[], $3::bigint[], $4::int[], $5::int[], $6::timestamptz[])
                AS incoming(discord_user_id, app_id, playtime_forever_min, playtime_2w_min, last_played_at)
             JOIN public.steam_member_links USING (discord_user_id)
             WHERE steam_member_links.guild_id = $1",
        )
        .bind(guild)
        .bind(column(chunk, |game| game.discord_user_id.as_str()))
        .bind(column(chunk, |game| game.app_id))
        .bind(column(chunk, |game| game.playtime_forever_min))
        .bind(column(chunk, |game| game.playtime_2w_min))
        .bind(column(chunk, |game| game.last_played_at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    Ok(RefreshOutcome::Refreshed {
        links: link_count,
        games: game_count,
    })
}

/// The caller holds both Steam snapshot locks and commits this cutoff with
/// the purge, so imports cannot repopulate the erased link from an old read.
pub(crate) async fn fence_erased_link(
    tx: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO public.steam_member_erasure_fences (guild_id, member_key, erased_at)
         VALUES ($1, sha256(convert_to($1 || ':' || $2::text, 'UTF8')), clock_timestamp())
         ON CONFLICT (guild_id, member_key) DO UPDATE
         SET erased_at = GREATEST(steam_member_erasure_fences.erased_at, EXCLUDED.erased_at)",
    )
    .bind(guild)
    .bind(member)
    .execute(tx)
    .await?;
    Ok(())
}
