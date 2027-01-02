//! Durable Voice Seeding credits. The gateway owns observation and dispatch.

use sqlx::{PgPool, Postgres, Transaction};
use time::{Date, OffsetDateTime};

use crate::funnel::format_iso_millis;
use crate::leveling::{season_id_for_ms, XpAward};
use crate::leveling_store::{credit_voice_seeding, lock_member_row, LevelingStoreError};
use crate::privacy::{analytics_refused_in, deleted_since_in, lock_member_change, suppressed_in};
use crate::voice_seeding::{
    qualified_starter_day, solo_days, SoloFlush, SparkCandidate, SOLO_VOICE_DAILY_CAP_MINUTES,
    SPARK_MIN_OVERLAP_SECONDS, SPARK_MIN_SOLO_LEAD_SECONDS,
};

const DAY_MS: u64 = 86_400_000;
const REPLAY_HORIZON_MS: u64 = 89 * DAY_MS;
const FUTURE_SKEW_MS: u64 = 30_000;

/// Completed evidence from the observer, ready for the durable award fence.
#[derive(Debug, PartialEq, Eq)]
pub enum Credit {
    Solo(u64, SoloFlush),
    Spark(u64, SparkCandidate),
}

impl Credit {
    pub async fn persist(&self, pool: &PgPool, guild: u64) -> Result<(), LevelingStoreError> {
        match self {
            Self::Solo(channel, flush) => {
                let cap = SOLO_VOICE_DAILY_CAP_MINUTES;
                record_solo(pool, guild, *channel, flush.clone(), cap).await?;
            }
            Self::Spark(channel, candidate) => {
                record_spark(pool, guild, *channel, *candidate).await?;
            }
        }
        Ok(())
    }

    /// Persist inside an existing `READ COMMITTED` transaction (such as one
    /// returned by `GatewaySessionStore::hold_record`) so erasures serialize
    /// with Voice Seeding writes (#3880).
    pub async fn persist_in(
        &self,
        tx: Transaction<'_, Postgres>,
        guild: u64,
    ) -> Result<(), LevelingStoreError> {
        match self {
            Self::Solo(channel, flush) => {
                let cap = SOLO_VOICE_DAILY_CAP_MINUTES;
                record_solo_in(tx, guild, *channel, flush.clone(), cap).await?;
            }
            Self::Spark(channel, candidate) => {
                record_spark_in(tx, guild, *channel, *candidate).await?;
            }
        }
        Ok(())
    }
}

#[derive(Default, sqlx::FromRow)]
struct Daily {
    spark_count: i32,
    solo_xp_awarded: i32,
    last_solo_flush_end_ms: Option<i64>,
    qualified_starter_day: bool,
}

/// `members` pairs each member with the start of their part of the evidence.
/// The transaction must already be `READ COMMITTED`.
async fn begin_credit_in(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    members: &[(u64, u64)],
) -> Result<bool, sqlx::Error> {
    // Match the analytics privacy writer's pair lock. Spark callers supply
    // snowflake order, so awards involving the same members cannot cycle.
    for &(member, began_at_ms) in members {
        let began_at_ms = i64::try_from(began_at_ms).unwrap_or(i64::MAX);
        if analytics_refused_in(tx, guild, &member.to_string(), began_at_ms).await? {
            return Ok(false);
        }
    }
    sqlx::query(
        "LOCK TABLE member_levels, member_season_xp, member_voice_seeding_stats,
                    voice_seeding_daily, voice_spark_events, xp_awards IN ROW EXCLUSIVE MODE",
    )
    .execute(&mut **tx)
    .await?;
    // Checked after the table locks so a deletion request committed before
    // this transaction acquired them is visible under READ COMMITTED (#3880).
    for &(member, began_at_ms) in members {
        let began_at_ms = i64::try_from(began_at_ms).unwrap_or(i64::MAX);
        if deleted_since_in(tx, guild, &member.to_string(), began_at_ms).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn recent(
    tx: &mut Transaction<'_, Postgres>,
    start: u64,
    end: u64,
) -> Result<bool, sqlx::Error> {
    let now: i64 =
        sqlx::query_scalar("SELECT floor(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(&mut **tx)
            .await?;
    let now = now as u64;
    Ok(start >= now.saturating_sub(REPLAY_HORIZON_MS) && end <= now.saturating_add(FUTURE_SKEW_MS))
}

async fn daily(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    member: &str,
    day: Date,
) -> Result<Daily, sqlx::Error> {
    Ok(sqlx::query_as(
        "SELECT sparks_started + sparks_joined AS spark_count, qualified_starter_day,
                solo_xp_awarded, last_solo_flush_end_ms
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
    let tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    record_spark_in(tx, guild, channel, candidate).await
}

/// Like [`record_spark`], using an existing `READ COMMITTED` transaction.
pub async fn record_spark_in(
    mut tx: Transaction<'_, Postgres>,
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
    let evidence = [low, high].map(|member| {
        let began_at_ms = if member == candidate.starter_id {
            candidate.solo_eligible_since_ms
        } else {
            candidate.overlap_since_ms
        };
        (member, began_at_ms)
    });
    if !begin_credit_in(&mut tx, &guild, &evidence).await? {
        return Ok(None);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(483, hashtext($1))")
        .bind(format!("{guild}:{low}:{high}"))
        .execute(&mut *tx)
        .await?;
    for member in [low, high] {
        lock_member_row(&mut tx, &guild, &member.to_string()).await?;
    }
    if !recent(&mut tx, at_ms, at_ms).await? {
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
    let at_ms = at_ms as i64;
    let season = season_id_for_ms(at_ms);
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
    let roles = [(&starter, starter_credit), (&joiner, joiner_credit)];
    let first = usize::from(joiner < starter);
    let (member, credit) = roles[first];
    let Some(first_award) = credit_voice_seeding(
        &mut tx,
        &guild,
        member,
        &channel,
        at_ms,
        "voice_spark",
        credit,
    )
    .await?
    else {
        return Ok(None);
    };
    let (member, credit) = roles[1 - first];
    let Some(second_award) = credit_voice_seeding(
        &mut tx,
        &guild,
        member,
        &channel,
        at_ms,
        "voice_spark",
        credit,
    )
    .await?
    else {
        return Ok(None);
    };
    count_spark(&mut tx, &guild, &starter, &joiner, at.date(), &season).await?;
    if !starter_day.qualified_starter_day {
        refresh_streak(&mut tx, &guild, &starter).await?;
    }
    tx.commit().await?;
    let mut awards = [first_award, second_award];
    awards.swap(0, first);
    Ok(Some(awards))
}

async fn count_spark(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    starter: &str,
    joiner: &str,
    day: Date,
    season: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH credit(member_id, started, joined, qualified) AS (VALUES ($2, 1, 0, true), ($3, 0, 1, false)),
         daily_credit AS (
           INSERT INTO voice_seeding_daily
             (guild_id, member_id, utc_day, season_id, sparks_started, sparks_joined, qualified_starter_day)
           SELECT $1, member_id, $4, $5, started, joined, qualified FROM credit
           ON CONFLICT (guild_id, member_id, utc_day) DO UPDATE SET
             sparks_started = voice_seeding_daily.sparks_started + EXCLUDED.sparks_started,
             sparks_joined = voice_seeding_daily.sparks_joined + EXCLUDED.sparks_joined,
             qualified_starter_day = voice_seeding_daily.qualified_starter_day OR EXCLUDED.qualified_starter_day,
             updated_at = now()
         )
         INSERT INTO member_voice_seeding_stats (guild_id, member_id, rooms_sparked_lifetime, sparks_joined_lifetime)
         SELECT $1, member_id, started, joined FROM credit
         ON CONFLICT (guild_id, member_id) DO UPDATE SET
           rooms_sparked_lifetime = member_voice_seeding_stats.rooms_sparked_lifetime + EXCLUDED.rooms_sparked_lifetime,
           sparks_joined_lifetime = member_voice_seeding_stats.sparks_joined_lifetime + EXCLUDED.sparks_joined_lifetime,
           updated_at = now()",
    )
    .bind(guild)
    .bind(starter)
    .bind(joiner)
    .bind(day)
    .bind(season)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn refresh_streak(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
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
           best_streak_days = GREATEST(member_voice_seeding_stats.best_streak_days, EXCLUDED.best_streak_days),
           last_qualified_day = EXCLUDED.last_qualified_day,
           updated_at = now()",
    )
    .bind(guild)
    .bind(member)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Persist a flush of newly completed solo blocks and credit its XP. The
/// observer sends each member's flushes in order. A replay or an overlapping
/// flush leaves the entire range unchanged, including across midnight.
pub async fn record_solo(
    pool: &PgPool,
    guild: u64,
    channel: u64,
    flush: SoloFlush,
    cap_minutes: u64,
) -> Result<Vec<XpAward>, LevelingStoreError> {
    let tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    record_solo_in(tx, guild, channel, flush, cap_minutes).await
}

/// Like [`record_solo`], using an existing `READ COMMITTED` transaction.
pub async fn record_solo_in(
    mut tx: Transaction<'_, Postgres>,
    guild: u64,
    channel: u64,
    (member, range): SoloFlush,
    cap_minutes: u64,
) -> Result<Vec<XpAward>, LevelingStoreError> {
    let block_ms = crate::voice_seeding::SOLO_VOICE_MIN_BLOCK_SECONDS * 1000;
    if guild == 0
        || member == 0
        || channel == 0
        || range.is_empty()
        || !(range.end - range.start).is_multiple_of(block_ms)
    {
        return Ok(Vec::new());
    }
    let guild = guild.to_string();
    if !begin_credit_in(&mut tx, &guild, &[(member, range.start)]).await? {
        return Ok(Vec::new());
    }
    let (member, channel) = (member.to_string(), channel.to_string());
    lock_member_row(&mut tx, &guild, &member).await?;
    if !recent(&mut tx, range.start, range.end).await? {
        return Ok(Vec::new());
    }
    let mut awards = Vec::new();
    let mut qualified = false;
    for slice in solo_days(range.clone()) {
        let day_start = slice.utc_day * DAY_MS;
        let start = range.start.max(day_start);
        let end = range.end.min(day_start + DAY_MS);
        let at = stamp(end - 1)?;
        let day = daily(&mut tx, &guild, &member, at.date()).await?;
        if day
            .last_solo_flush_end_ms
            .is_some_and(|previous| start < previous as u64)
        {
            return Ok(Vec::new());
        }
        let credit = slice.award(cap_minutes, day.solo_xp_awarded as u64);
        if let Some(credit) = credit {
            let Some(award) = credit_voice_seeding(
                &mut tx,
                &guild,
                &member,
                &channel,
                (end - 1) as i64,
                "voice_solo",
                credit,
            )
            .await?
            else {
                return Ok(Vec::new());
            };
            awards.push(award);
        }
        let newly_qualified: bool = sqlx::query_scalar(
            "INSERT INTO voice_seeding_daily
               (guild_id, member_id, utc_day, season_id, eligible_solo_seconds,
                solo_xp_awarded, qualified_starter_day, last_solo_flush_end_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (guild_id, member_id, utc_day) DO UPDATE SET
               eligible_solo_seconds = voice_seeding_daily.eligible_solo_seconds + EXCLUDED.eligible_solo_seconds,
               solo_xp_awarded = voice_seeding_daily.solo_xp_awarded + EXCLUDED.solo_xp_awarded,
               qualified_starter_day = voice_seeding_daily.sparks_started > 0 OR
                 voice_seeding_daily.eligible_solo_seconds + EXCLUDED.eligible_solo_seconds >= $9,
               last_solo_flush_end_ms = EXCLUDED.last_solo_flush_end_ms,
               updated_at = now()
             RETURNING qualified_starter_day",
        )
        .bind(&guild)
        .bind(&member)
        .bind(at.date())
        .bind(season_id_for_ms((end - 1) as i64))
        .bind(slice.eligible_solo_seconds as i32)
        .bind(credit.map_or(0, |(xp, _)| xp as i32))
        .bind(qualified_starter_day(slice.eligible_solo_seconds, 0))
        .bind(end as i64)
        .bind((crate::voice_seeding::SOLO_STREAK_MIN_MINUTES * 60) as i32)
        .fetch_one(&mut *tx)
        .await?;
        qualified |= newly_qualified && !day.qualified_starter_day;
    }
    if qualified {
        refresh_streak(&mut tx, &guild, &member).await?;
    }
    tx.commit().await?;
    Ok(awards)
}

/// Persist a Founding Regular badge after the runtime verifies the founding
/// window and qualification. A repeated grant preserves the original window.
/// An opted-out member gets no badge.
pub async fn grant_founding_regular(
    pool: &PgPool,
    guild: u64,
    member: u64,
    source_window: &str,
) -> Result<bool, sqlx::Error> {
    if guild == 0
        || member == 0
        || source_window.is_empty()
        || source_window.len() > 128
        || source_window.chars().any(char::is_control)
    {
        return Err(sqlx::Error::InvalidArgument(
            "invalid founding badge scope".into(),
        ));
    }
    let (guild, member) = (guild.to_string(), member.to_string());
    let mut tx = pool.begin().await?;
    lock_member_change(&mut tx, &guild, &member).await?;
    if suppressed_in(&mut tx, &guild, &member).await? {
        return Ok(false);
    }
    let result = sqlx::query(
        "INSERT INTO member_badges (guild_id, member_id, badge_key, source_window)
         VALUES ($1, $2, 'founding_regular', $3)
         ON CONFLICT (guild_id, member_id, badge_key) DO NOTHING",
    )
    .bind(guild)
    .bind(member)
    .bind(source_window)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

/// Who asked for a leaderboard hide. A member stays hidden while any source
/// holds, so clearing one never clears another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HideSource {
    Discord,
    Web,
    Support,
}

impl HideSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Web => "web",
            Self::Support => "support",
        }
    }
}

/// Read one source of the member's leaderboard hide. Boards apply every
/// source, analytics suppression and member exclusions.
pub async fn leaderboard_opted_out(
    pool: &PgPool,
    guild: u64,
    member: u64,
    source: HideSource,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM leaderboard_hides
                        WHERE guild_id = $1 AND member_id = $2 AND source = $3)",
    )
    .bind(guild.to_string())
    .bind(member.to_string())
    .bind(source.as_str())
    .fetch_one(pool)
    .await
}

/// Set or clear one source of the hide and report whether it changed.
pub async fn set_leaderboard_opt_out<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    guild: u64,
    member: u64,
    source: HideSource,
    opted_out: bool,
) -> Result<bool, sqlx::Error> {
    if guild == 0 || member == 0 {
        return Err(sqlx::Error::InvalidArgument(
            "invalid leaderboard opt-out scope".into(),
        ));
    }
    let statement = if opted_out {
        "INSERT INTO leaderboard_hides (guild_id, member_id, source)
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM leaderboard_hides
         WHERE guild_id = $1 AND member_id = $2 AND source = $3"
    };
    let result = sqlx::query(statement)
        .bind(guild.to_string())
        .bind(member.to_string())
        .bind(source.as_str())
        .execute(executor)
        .await?;
    Ok(result.rows_affected() == 1)
}

/// What became of a website list. Only [`WebHides::Applied`] stored it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebHides {
    /// The list is now the stored one.
    Applied,
    /// This guild already holds a list at least as new. Nothing changed.
    Superseded,
    /// A guild purge emptied this guild here. Nothing changed, so no member ID
    /// of a purged guild comes back.
    GuildPurged,
    /// Another guild's database, or a time over a minute ahead, which would
    /// refuse every correct list until then. Nothing changed.
    Refused,
}

/// Replace every website hide with the website's full list as of `as_of_ms`.
/// It decides under the same row lock a guild purge takes first, so a purge that
/// commits first refuses the list, and one that commits after deletes it. A list
/// or staff confirmation given for another guild no longer counts.
pub async fn replace_web_hides(
    pool: &PgPool,
    guild: u64,
    as_of_ms: i64,
    members: &[String],
) -> Result<WebHides, sqlx::Error> {
    let guild = guild.to_string();
    let as_of = format_iso_millis(as_of_ms);
    let mut tx = pool.begin().await?;
    let state: Option<(bool, bool, bool)> = sqlx::query_as(
        "SELECT $1 = ANY (purged_guild_ids),
                COALESCE(guild_id, $1) = $1
                    AND $2::text::timestamptz <= now() + interval '1 minute',
                COALESCE(hides_guild_id = $1 AND web_hides_synced_at >= $2::text::timestamptz, false)
         FROM web_contract_meta WHERE singleton FOR UPDATE",
    )
    .bind(&guild)
    .bind(&as_of)
    .fetch_optional(&mut *tx)
    .await?;
    match state {
        Some((true, _, _)) => return Ok(WebHides::GuildPurged),
        None | Some((false, false, _)) => return Ok(WebHides::Refused),
        Some((false, true, true)) => return Ok(WebHides::Superseded),
        Some((false, true, false)) => {}
    }
    sqlx::query(
        "UPDATE web_contract_meta
         SET web_hides_synced_at = $2::text::timestamptz, hides_guild_id = $1,
             support_hides_confirmed_at = CASE WHEN hides_guild_id = $1
                                               THEN support_hides_confirmed_at END
         WHERE singleton",
    )
    .bind(&guild)
    .bind(&as_of)
    .execute(&mut *tx)
    .await?;
    // A hide saved after the list was read is not missing from it.
    sqlx::query(
        "DELETE FROM leaderboard_hides
         WHERE guild_id = $1 AND source = 'web' AND member_id <> ALL($3)
           AND opted_out_at <= $2::text::timestamptz",
    )
    .bind(&guild)
    .bind(&as_of)
    .bind(members)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO leaderboard_hides (guild_id, member_id, source, opted_out_at)
         SELECT $1, member_id, 'web', $2::text::timestamptz
         FROM unnest($3::text[]) AS hidden(member_id)
         ON CONFLICT DO NOTHING",
    )
    .bind(&guild)
    .bind(&as_of)
    .bind(members)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(WebHides::Applied)
}

/// Support hides recorded for the guild, and whether staff confirmed that they
/// cover every request staff know of. The count alone never means coverage.
pub async fn support_coverage(pool: &PgPool, guild: u64) -> Result<(i64, bool), sqlx::Error> {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM leaderboard_hides WHERE guild_id = $1 AND source = 'support'),
                EXISTS (SELECT FROM web_contract_meta
                        WHERE singleton AND COALESCE(guild_id, $1) = $1
                          AND hides_guild_id = $1
                          AND support_hides_confirmed_at IS NOT NULL)",
    )
    .bind(guild.to_string())
    .fetch_one(pool)
    .await
}

/// Confirm or withdraw that coverage. Both services withhold their boards until
/// it is confirmed. No hide changes either way. Returns false for another
/// guild's database, and refuses to confirm once a guild purge deleted this
/// guild's hides here. A website list given for another guild no longer counts.
pub async fn set_support_coverage(
    pool: &PgPool,
    guild: u64,
    confirmed: bool,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE web_contract_meta
         SET support_hides_confirmed_at = CASE WHEN $2 THEN now() END,
             hides_guild_id = CASE WHEN $2 THEN $1 ELSE hides_guild_id END,
             web_hides_synced_at = CASE WHEN NOT $2 OR hides_guild_id = $1
                                        THEN web_hides_synced_at END
         WHERE singleton AND COALESCE(guild_id, $1) = $1
           AND NOT ($2 AND $1 = ANY (purged_guild_ids))",
    )
    .bind(guild.to_string())
    .bind(confirmed)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}
