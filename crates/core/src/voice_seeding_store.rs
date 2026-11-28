//! Durable Voice Seeding credits. The gateway owns observation and dispatch.

use sqlx::{PgPool, Postgres, Transaction};
use time::{Date, OffsetDateTime};

use crate::leveling::{season_id_for_ms, XpAward};
use crate::leveling_store::{credit_voice_seeding, lock_member_row, LevelingStoreError};
use crate::voice_seeding::{
    SparkCandidate, SPARK_MIN_OVERLAP_SECONDS, SPARK_MIN_SOLO_LEAD_SECONDS,
};

const DAY_MS: u64 = 86_400_000;
// Leave one day of headroom inside the 90-day detail horizon so even an
// accepted late Spark has its whole UTC day and its cooldown history available.
const REPLAY_HORIZON_MS: u64 = 89 * DAY_MS;

#[derive(Default, sqlx::FromRow)]
struct Daily {
    spark_count: i32,
    qualified_starter_day: bool,
}

async fn begin_credit(pool: &PgPool) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Take write locks in the same table order as member erasure and
    // retention before acquiring advisory or row locks.
    sqlx::query(
        "LOCK TABLE member_levels, member_season_xp, member_voice_seeding_stats,
                    voice_seeding_daily, voice_spark_events, xp_awards IN ROW EXCLUSIVE MODE",
    )
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

async fn recent(tx: &mut Transaction<'_, Postgres>, at: u64) -> Result<bool, sqlx::Error> {
    let now: i64 =
        sqlx::query_scalar("SELECT floor(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(&mut **tx)
            .await?;
    let now = now as u64;
    Ok((now.saturating_sub(REPLAY_HORIZON_MS)..=now).contains(&at))
}

async fn daily(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    member: &str,
    day: Date,
) -> Result<Daily, sqlx::Error> {
    Ok(sqlx::query_as(
        "SELECT sparks_started + sparks_joined AS spark_count, qualified_starter_day
         FROM voice_seeding_daily WHERE guild_id = $1 AND member_id = $2 AND utc_day = $3",
    )
    .bind(guild)
    .bind(member)
    .bind(day)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or_default())
}

fn stamp(ms: u64) -> Result<OffsetDateTime, sqlx::Error> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map_err(|_| sqlx::Error::InvalidArgument("invalid voice seeding timestamp".into()))
}

/// Credit a matured Spark once. Returns the starter's and joiner's leveling
/// awards in that order. The observer supplies the continuous overlap proof.
pub async fn record_spark(
    pool: &PgPool,
    guild: u64,
    channel: u64,
    candidate: SparkCandidate,
) -> Result<Option<[XpAward; 2]>, LevelingStoreError> {
    let lead_seconds = candidate
        .overlap_since_ms
        .saturating_sub(candidate.solo_eligible_since_ms)
        / 1000;
    let Ok(lead_seconds) = i32::try_from(lead_seconds) else {
        return Ok(None);
    };
    if guild == 0 || channel == 0 || lead_seconds < SPARK_MIN_SOLO_LEAD_SECONDS as i32 {
        return Ok(None);
    }
    let at_ms = candidate.matured_at_ms();
    let at = stamp(at_ms)?;
    let guild = guild.to_string();
    let channel = channel.to_string();
    let starter = candidate.starter_id.to_string();
    let joiner = candidate.joiner_id.to_string();
    let (low, high) = candidate.pair();
    let event_key = format!(
        "{guild}:{channel}:{low}:{high}:{}",
        candidate.overlap_since_ms
    );
    let mut tx = begin_credit(pool).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(483, hashtext($1))")
        .bind(format!("{guild}:{low}:{high}"))
        .execute(&mut *tx)
        .await?;
    for member in [low, high] {
        lock_member_row(&mut tx, &guild, &member.to_string()).await?;
    }
    // A replay cannot recreate a Spark after its idempotency row expires.
    if !recent(&mut tx, at_ms).await? {
        return Ok(None);
    }
    let last_pair: Option<i64> = sqlx::query_scalar(
        "SELECT floor(EXTRACT(EPOCH FROM occurred_at) * 1000)::bigint FROM voice_spark_events
         WHERE guild_id = $1 AND pair_low_id = $2 AND pair_high_id = $3
         ORDER BY occurred_at DESC LIMIT 1",
    )
    .bind(&guild)
    .bind(low.to_string())
    .bind(high.to_string())
    .fetch_optional(&mut *tx)
    .await?;
    let starter_day = daily(&mut tx, &guild, &starter, at.date()).await?;
    let joiner_day = daily(&mut tx, &guild, &joiner, at.date()).await?;
    let Some([starter_credit, joiner_credit]) = candidate.awards(
        last_pair.map(|ms| ms as u64),
        [
            starter_day.spark_count as u64,
            joiner_day.spark_count as u64,
        ],
    ) else {
        return Ok(None);
    };
    let season = season_id_for_ms(at_ms as i64);
    let inserted = sqlx::query(
        "INSERT INTO voice_spark_events
           (idempotency_key, guild_id, season_id, channel_id, starter_id, joiner_id,
            pair_low_id, pair_high_id, solo_wait_seconds, overlap_seconds,
            starter_xp, joiner_xp, occurred_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (guild_id, idempotency_key) DO NOTHING",
    )
    .bind(event_key)
    .bind(&guild)
    .bind(&season)
    .bind(&channel)
    .bind(&starter)
    .bind(&joiner)
    .bind(low.to_string())
    .bind(high.to_string())
    .bind(lead_seconds)
    .bind(SPARK_MIN_OVERLAP_SECONDS as i32)
    .bind(starter_credit.0 as i32)
    .bind(joiner_credit.0 as i32)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(None);
    }
    let Some(starter_award) = credit_voice_seeding(
        &mut tx,
        &guild,
        &starter,
        &channel,
        at_ms as i64,
        starter_credit,
    )
    .await?
    else {
        return Ok(None);
    };
    let Some(joiner_award) = credit_voice_seeding(
        &mut tx,
        &guild,
        &joiner,
        &channel,
        at_ms as i64,
        joiner_credit,
    )
    .await?
    else {
        return Ok(None);
    };
    for (member, started) in [(&starter, true), (&joiner, false)] {
        count_spark(&mut tx, &guild, member, at, &season, started).await?;
    }
    if !starter_day.qualified_starter_day {
        refresh_streak(&mut tx, &guild, &starter).await?;
    }
    tx.commit().await?;
    Ok(Some([starter_award, joiner_award]))
}

async fn count_spark(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    member: &str,
    at: OffsetDateTime,
    season: &str,
    started: bool,
) -> Result<(), sqlx::Error> {
    let starts = i32::from(started);
    let joins = i32::from(!started);
    sqlx::query(
        "WITH daily_credit AS (
           INSERT INTO voice_seeding_daily
             (guild_id, member_id, utc_day, season_id, sparks_started, sparks_joined, qualified_starter_day)
           VALUES ($1, $2, $3, $4, $5, $6, $7)
           ON CONFLICT (guild_id, member_id, utc_day) DO UPDATE SET
             sparks_started = voice_seeding_daily.sparks_started + EXCLUDED.sparks_started,
             sparks_joined = voice_seeding_daily.sparks_joined + EXCLUDED.sparks_joined,
             qualified_starter_day = voice_seeding_daily.qualified_starter_day OR EXCLUDED.qualified_starter_day,
             updated_at = now()
         )
         INSERT INTO member_voice_seeding_stats (guild_id, member_id, rooms_sparked_lifetime, sparks_joined_lifetime)
         VALUES ($1, $2, $5, $6)
         ON CONFLICT (guild_id, member_id) DO UPDATE SET
           rooms_sparked_lifetime = member_voice_seeding_stats.rooms_sparked_lifetime + EXCLUDED.rooms_sparked_lifetime,
           sparks_joined_lifetime = member_voice_seeding_stats.sparks_joined_lifetime + EXCLUDED.sparks_joined_lifetime,
           updated_at = now()",
    )
    .bind(guild)
    .bind(member)
    .bind(at.date())
    .bind(season)
    .bind(starts)
    .bind(joins)
    .bind(started)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn refresh_streak(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    // Recompute only when a day first qualifies. A late day can join two
    // streaks. Readers use last_qualified_day to age the latest streak.
    sqlx::query(
        "WITH days AS (
           SELECT utc_day, utc_day - row_number() OVER (ORDER BY utc_day)::integer AS streak
           FROM voice_seeding_daily WHERE guild_id = $1 AND member_id = $2 AND qualified_starter_day
         ), runs AS (
           SELECT max(utc_day) AS last_day, count(*)::integer AS length FROM days GROUP BY streak
         )
         INSERT INTO member_voice_seeding_stats
           (guild_id, member_id, current_streak_days, best_streak_days, last_qualified_day)
         SELECT $1, $2, length, max(length) OVER (), last_day FROM runs
         ORDER BY last_day DESC LIMIT 1
         ON CONFLICT (guild_id, member_id) DO UPDATE SET
           current_streak_days = EXCLUDED.current_streak_days,
           best_streak_days = EXCLUDED.best_streak_days,
           last_qualified_day = EXCLUDED.last_qualified_day,
           updated_at = now()",
    )
    .bind(guild)
    .bind(member)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
