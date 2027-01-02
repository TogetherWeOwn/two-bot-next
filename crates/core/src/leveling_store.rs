//! Postgres leveling runtime: XP awards, profiles, leaderboard, rewards.
//!
//! Ports the `LevelingService` write/read paths of legacy two-bot
//! `src/leveling/service.ts` (`awardMessage`/`awardVoice`/`profile`/
//! `leaderboard`/`roleRewards`/`replaceRoleRewards`) over sqlx. Pure decisions
//! (curves, cooldown arithmetic, reward planning, reply text) live in
//! [`crate::leveling`]; this module only binds values, runs the award
//! transaction, and maps rows. Import (`importMee6`) stays with TOG-9882 in
//! `two-bot-cutover`, which owns these tables — this module reuses them and
//! never re-imports.
//!
//! Enabled only by the crate `db` feature so unit tests for pure domain logic
//! never need a Postgres driver or a live database.
//!
//! Transaction shape (policy awards): one transaction holding eligibility
//! serialization (a `pg_advisory_xact_lock` on guild+member, plus `SELECT …
//! FOR UPDATE` on the member row when present),
//! the policy reads (cooldown clock, daily counters, burst window), the
//! atomic cooldown claim (`INSERT … ON CONFLICT DO UPDATE … WHERE
//! last_awarded_at <= cutoff RETURNING`), then the XP upsert guarded by the
//! ceiling (`… WHERE member_levels.xp <= MAX - amount RETURNING xp`), then the
//! `xp_awards` audit row, then the seasonal projection with the same ceiling
//! guard. A lost cooldown race or a zero amount returns the current award
//! with nothing written; a lifetime or seasonal ceiling rejection rolls the
//! whole transaction back — including the cooldown claim — so a rejected
//! award never consumes cooldown (legacy golden test) and never leaves a
//! partial lifetime-without-seasonal commit. Amounts above the ceiling are
//! rejected the same way instead of underflowing the guard. The raw `award`
//! helper keeps the legacy lifetime-only shape for direct callers.
//!
//! Everything takes `&PgPool` (`Copy`, reusable across the sequential
//! queries inside one call): reads are single-connection statements and the
//! two writers (`award`, `replace_role_rewards`) open their own transaction.
//! Statements stay literals; only values ride bind parameters (sqlx 0.9
//! audits dynamic SQL).
//!
//! Deliberately out of scope: the S4 interaction router (no command handling
//! here), the REST executor (role writes arrive as
//! [`RewardRolePlan`](crate::leveling::RewardRolePlan) data),
//! and the S3 `LevelingHook` bridge — that seam is synchronous while Postgres
//! access is async, so the bot-wiring slice owns the async bridge and calls
//! these primitives.

use sqlx::{PgPool, Postgres, Transaction};

use super::funnel::{format_iso_millis, parse_iso_millis};
use super::leveling::{
    adjudicate_message_award, clamp_leaderboard_limit, level_for_xp, normalize_role_rewards,
    season_id_for_ms, seasonal_decay_new_weeks, seasonal_xp_after_decay_weeks,
    voice_xp_for_duration, LeaderboardEntry, LevelProfile, LevelRoleReward, MessageAwardInput,
    RewardConfigError, VoiceSeedingRank, XpAward, XpSource, AWARD_COOLDOWN_SECONDS, MAX_STORED_XP,
    MESSAGE_DAILY_CAP_XP, MESSAGE_SHORT_MIN_LEN, MESSAGE_XP, VOICE_DAILY_CAP_XP,
};
use super::privacy::{
    analytics_refused_in, deleted_since_in, hold_erasure_and_member_lock_in, record_changed_error,
    GatewayRecordGuard,
};

/// Leveling runtime failure: invalid input vs database error.
#[derive(Debug, thiserror::Error)]
pub enum LevelingStoreError {
    #[error("occurred_at must be an ISO-8601 timestamp, got {0:?}")]
    InvalidTimestamp(String),
    #[error("invalid reward configuration: {0}")]
    InvalidRewards(#[from] RewardConfigError),
    /// Nobody can say who is hidden right now, so no one is ranked.
    #[error("leaderboard visibility is unknown")]
    VisibilityUnknown,
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

fn validate_at(at_iso: &str) -> Result<i64, LevelingStoreError> {
    parse_iso_millis(at_iso).ok_or_else(|| LevelingStoreError::InvalidTimestamp(at_iso.to_owned()))
}

/// Lock every table an award writes, in the alphabetical order the retention
/// sweep uses. Otherwise an award and a sweep can each wait for the other.
/// `None` means the member's opt-out covers activity that began at `began_at_ms`.
/// When `guard` is provided, the shared `member_erasure` advisory lock is taken
/// in the same statement as the member privacy lock and `gateway_sessions` is
/// verified in the same post-lock statement as the opt-out/deletion checks.
async fn begin_award(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    began_at_ms: i64,
    guard: Option<&GatewayRecordGuard>,
) -> Result<Option<Transaction<'static, Postgres>>, sqlx::Error> {
    let Some(guard) = guard else {
        let mut tx = pool.begin().await?;
        if analytics_refused_in(&mut tx, guild_id, member_id, began_at_ms).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        sqlx::query(
            "LOCK TABLE member_levels, member_season_xp, xp_awards, xp_cooldowns
             IN ROW EXCLUSIVE MODE",
        )
        .execute(&mut *tx)
        .await?;
        // Checked after the table locks so a deletion request committed before
        // this transaction acquired them is visible under READ COMMITTED (#3880).
        if deleted_since_in(&mut tx, guild_id, member_id, began_at_ms).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        return Ok(Some(tx));
    };
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    hold_erasure_and_member_lock_in(&mut tx, &guard.guild_id, member_id).await?;
    sqlx::query(
        "LOCK TABLE member_levels, member_season_xp, xp_awards, xp_cooldowns
         IN ROW EXCLUSIVE MODE",
    )
    .execute(&mut *tx)
    .await?;
    // Fresh snapshot after both advisory locks and table locks: verify the
    // gateway session record and opt-out/deletion fences in one round trip.
    let (vouches, refused): (bool, bool) = match &guard.expected {
        Some(expected) => {
            sqlx::query_as(
                "SELECT
                     EXISTS (
                         SELECT 1 FROM gateway_sessions
                         WHERE guild_id = $4 AND shard_id % $6 = $5 AND session_id = $7
                           AND (
                               verified_checkpoint IS NOT DISTINCT FROM $8
                               OR (NOT $9 AND (
                                   verified_checkpoint = $7 || ':' || seq::text
                                   OR verified_checkpoint = $7 || ':' || seq::text || ' gap'
                               ))
                           )
                     ),
                     EXISTS (SELECT FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)
                     OR EXISTS (SELECT FROM privacy_opt_out_audit
                                WHERE guild_id = $1 AND member_id = $2
                                  AND opted_out_at >= to_timestamp($3::double precision / 1000))
                     OR EXISTS (SELECT FROM retention_deletion_requests
                                WHERE guild_id = $1 AND user_id = $2
                                  AND status = 'completed'
                                  AND completed_at >= to_timestamp($3::double precision / 1000))",
            )
            .bind(guild_id)
            .bind(member_id)
            .bind(began_at_ms)
            .bind(&guard.guild_id)
            .bind(guard.shard_id)
            .bind(guard.stride)
            .bind(&expected.session_id)
            .bind(expected.mark.as_deref())
            .bind(expected.own)
            .fetch_one(&mut *tx)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT
                     NOT EXISTS (
                         SELECT 1 FROM gateway_sessions
                         WHERE guild_id = $4 AND shard_id = $5 AND verified_checkpoint IS NULL
                     ),
                     EXISTS (SELECT FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)
                     OR EXISTS (SELECT FROM privacy_opt_out_audit
                                WHERE guild_id = $1 AND member_id = $2
                                  AND opted_out_at >= to_timestamp($3::double precision / 1000))
                     OR EXISTS (SELECT FROM retention_deletion_requests
                                WHERE guild_id = $1 AND user_id = $2
                                  AND status = 'completed'
                                  AND completed_at >= to_timestamp($3::double precision / 1000))",
            )
            .bind(guild_id)
            .bind(member_id)
            .bind(began_at_ms)
            .bind(&guard.guild_id)
            .bind(guard.shard_id)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    if !vouches {
        tx.rollback().await?;
        return Err(record_changed_error());
    }
    if refused {
        tx.rollback().await?;
        return Ok(None);
    }
    Ok(Some(tx))
}

/// Core award path (legacy private `award`): cooldown-claim → XP upsert →
/// `xp_awards` row, all in one transaction. `amount == 0` short-circuits to
/// the current award before any write (legacy early return), and
/// amounts above the ceiling are rejected without consuming cooldown.
pub async fn award(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    source: XpSource,
    amount: u64,
    at_iso: &str,
    channel_id: Option<&str>,
) -> Result<XpAward, LevelingStoreError> {
    let at_ms = validate_at(at_iso)?;
    let at_norm = format_iso_millis(at_ms);
    if amount == 0 || amount > MAX_STORED_XP {
        return current_award(pool, guild_id, member_id).await;
    }
    let Some(mut tx) = begin_award(pool, guild_id, member_id, at_ms, None).await? else {
        return current_award(pool, guild_id, member_id).await;
    };

    let cutoff_iso = format_iso_millis(at_ms - AWARD_COOLDOWN_SECONDS as i64 * 1000);
    let claimed: Option<(String,)> = sqlx::query_as(
        "INSERT INTO xp_cooldowns (guild_id, member_id, source, last_awarded_at)
         VALUES ($1, $2, $3, $4::text::timestamptz)
         ON CONFLICT (guild_id, member_id, source) DO UPDATE
           SET last_awarded_at = excluded.last_awarded_at
         WHERE xp_cooldowns.last_awarded_at <= $5::text::timestamptz
         RETURNING last_awarded_at::text",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(source.as_str())
    .bind(&at_norm)
    .bind(cutoff_iso)
    .fetch_optional(&mut *tx)
    .await?;
    if claimed.is_none() {
        tx.rollback().await?;
        return current_award(pool, guild_id, member_id).await;
    }

    let message_xp = if source == XpSource::Message {
        amount
    } else {
        0
    };
    let voice_xp = amount - message_xp;
    let row: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO member_levels
           (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at)
         VALUES ($1, $2, $3, $4, $5, 0, $6::text::timestamptz)
         ON CONFLICT (guild_id, member_id) DO UPDATE SET
           xp = member_levels.xp + excluded.xp,
           message_xp = member_levels.message_xp + excluded.message_xp,
           voice_xp = member_levels.voice_xp + excluded.voice_xp,
           updated_at = excluded.updated_at
         WHERE member_levels.xp <= $7
         RETURNING xp",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(amount as i64)
    .bind(message_xp as i64)
    .bind(voice_xp as i64)
    .bind(&at_norm)
    .bind((MAX_STORED_XP - amount) as i64)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((total,)) = row else {
        tx.rollback().await?;
        return current_award(pool, guild_id, member_id).await;
    };
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at, channel_id)
         VALUES ($1, $2, $3, $4, $5::text::timestamptz, $6)",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(source.as_str())
    .bind(amount as i64)
    .bind(&at_norm)
    .bind(channel_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let total_xp = total as u64;
    let previous_level = level_for_xp(total_xp - amount);
    let level = level_for_xp(total_xp);
    Ok(XpAward {
        awarded: amount,
        total_xp,
        level,
        previous_level,
        leveled_up: level > previous_level,
    })
}

/// UTC day bounds `[start, end)` in epoch millis for `at_ms`: anti-gaming
/// daily caps are per guild+member+source UTC day (AC2).
fn utc_day_bounds(at_ms: i64) -> (i64, i64) {
    let start = at_ms.div_euclid(86_400_000) * 86_400_000;
    (start, start + 86_400_000)
}

/// Serialize award eligibility for one guild/member: hold a transaction-scoped
/// advisory lock keyed on guild and member before reading any policy input,
/// so two concurrent awards cannot both pass eligibility on the same stale
/// counters — including first awards with no `member_levels` row yet, where
/// `SELECT … FOR UPDATE` would lock nothing. The row lock below is kept for
/// existing members; the advisory lock covers the missing-row case.
pub(crate) async fn lock_member_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
) -> Result<(), LevelingStoreError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || ':' || $2, 0))")
        .bind(guild_id)
        .bind(member_id)
        .execute(&mut **tx)
        .await?;
    let _: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM member_levels WHERE guild_id = $1 AND member_id = $2 FOR UPDATE",
    )
    .bind(guild_id)
    .bind(member_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(())
}

/// Lifetime total inside the award transaction (0 when the row is absent).
async fn total_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
) -> Result<u64, LevelingStoreError> {
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT xp FROM member_levels WHERE guild_id = $1 AND member_id = $2")
            .bind(guild_id)
            .bind(member_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(row.map(|(xp,)| xp as u64).unwrap_or(0))
}

/// Seconds since the last award from one source, if any (AC2 policy input).
/// Future-dated rows (clock skew) read as 0, i.e. cooldown-blocked. Reads
/// epoch millis out of Postgres (`EXTRACT EPOCH`, floored) rather than
/// parsing `timestamptz::text`, whose `"YYYY-MM-DD HH:MM:SS+ZZ"` rendering is
/// not the ISO form [`parse_iso_millis`] accepts.
async fn seconds_since_last_award(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
    source: XpSource,
    at_ms: i64,
) -> Result<Option<u64>, LevelingStoreError> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT FLOOR(EXTRACT(EPOCH FROM last_awarded_at) * 1000)::bigint
         FROM xp_cooldowns WHERE guild_id = $1 AND member_id = $2 AND source = $3",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(source.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|(last_ms,)| (at_ms - last_ms).max(0) as u64 / 1000))
}

/// When the member's message cooldown began, in milliseconds. [`award_message`]
/// changes nothing for a message less than a minute later.
pub async fn message_cooldown_start(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
) -> Result<Option<i64>, LevelingStoreError> {
    Ok(sqlx::query_scalar(
        "SELECT FLOOR(EXTRACT(EPOCH FROM last_awarded_at) * 1000)::bigint
         FROM xp_cooldowns WHERE guild_id = $1 AND member_id = $2 AND source = $3",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(XpSource::Message.as_str())
    .fetch_optional(pool)
    .await?)
}

/// Today's (UTC day of the award) granted-award count and XP sum for one
/// source: the daily-counter inputs for the anti-gaming policy (AC2).
/// Derived from the `xp_awards` audit trail on every award, so no second
/// table can drift from it. `short_message` rows are excluded from the count:
/// they earn zero while consuming only the cooldown, and must not use up
/// later ladder rungs. Other zero-XP audit rows (cap/ladder exhaustion)
/// inflate the count but never the total, and the ladder is already 0 past
/// ten awards either way, so counting them is harmless.
async fn day_counters(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
    source: XpSource,
    day_start_iso: &str,
    day_end_iso: &str,
) -> Result<(u64, u64), LevelingStoreError> {
    let (count, total): (i64, Option<i64>) = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE decision IS DISTINCT FROM 'short_message'), SUM(xp)
         FROM xp_awards
         WHERE guild_id = $1 AND member_id = $2 AND source = $3
           AND occurred_at >= $4::text::timestamptz
           AND occurred_at < $5::text::timestamptz",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(source.as_str())
    .bind(day_start_iso)
    .bind(day_end_iso)
    .fetch_one(&mut **tx)
    .await?;
    Ok((count as u64, total.unwrap_or(0) as u64))
}

/// Prior message awards from one channel in the trailing 10 minutes (AC2
/// burst input). `None` channels match only `NULL` rows
/// (`IS NOT DISTINCT FROM`). `short_message` rows are excluded: they consume
/// only the cooldown and must not trigger burst halving for later messages.
async fn same_channel_recent(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
    channel_id: Option<&str>,
    window_start_iso: &str,
) -> Result<u64, LevelingStoreError> {
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM xp_awards
         WHERE guild_id = $1 AND member_id = $2 AND source = 'message'
           AND channel_id IS NOT DISTINCT FROM $3
           AND occurred_at > $4::text::timestamptz
           AND decision IS DISTINCT FROM 'short_message'",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(channel_id)
    .bind(window_start_iso)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count as u64)
}

/// Mirror a granted award into the seasonal projection (AC3): append-only
/// upsert paralleling the lifetime write, same ceiling guard shape, in the
/// same transaction as eligibility and the lifetime award. Returns the
/// affected row count: 0 means the seasonal ceiling rejected the update, so
/// the caller rolls the whole award back instead of leaving a partial
/// commit. New activity restarts the decay grace window, so the upsert
/// resets the `decayed_weeks` watermark to 0.
async fn upsert_seasonal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    season_id: &str,
    member_id: &str,
    amount: u64,
    at_norm: &str,
) -> Result<u64, LevelingStoreError> {
    let affected = sqlx::query(
        "INSERT INTO member_season_xp (guild_id, season_id, member_id, seasonal_xp, updated_at)
         VALUES ($1, $2, $3, $4, $5::text::timestamptz)
         ON CONFLICT (guild_id, season_id, member_id) DO UPDATE SET
           seasonal_xp = member_season_xp.seasonal_xp + excluded.seasonal_xp,
           updated_at = GREATEST(member_season_xp.updated_at, excluded.updated_at),
           decayed_weeks = CASE WHEN excluded.updated_at > member_season_xp.updated_at THEN 0 ELSE member_season_xp.decayed_weeks END
         WHERE member_season_xp.seasonal_xp <= $6",
    )
    .bind(guild_id)
    .bind(season_id)
    .bind(member_id)
    .bind(amount as i64)
    .bind(at_norm)
    .bind((MAX_STORED_XP - amount) as i64)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(affected)
}

/// Apply a seeding credit inside a transaction that already holds the member
/// lock. The caller rolls back the entire seeding operation on a ceiling hit.
pub(crate) async fn credit_voice_seeding(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
    channel_id: &str,
    at_ms: i64,
    source: &'static str,
    (amount, decision): crate::voice_seeding::XpAward,
) -> Result<Option<XpAward>, LevelingStoreError> {
    let at = format_iso_millis(at_ms);
    let total: Option<i64> = sqlx::query_scalar(
        "INSERT INTO member_levels (guild_id, member_id, xp, voice_xp, updated_at)
         SELECT $1, $2, $3, $3, $4::text::timestamptz WHERE $3::bigint > 0
         ON CONFLICT (guild_id, member_id) DO UPDATE SET
           xp = member_levels.xp + excluded.xp,
           voice_xp = member_levels.voice_xp + excluded.voice_xp,
           updated_at = GREATEST(member_levels.updated_at, excluded.updated_at)
         WHERE member_levels.xp <= $5
         RETURNING xp",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(amount as i64)
    .bind(&at)
    .bind((MAX_STORED_XP - amount) as i64)
    .fetch_optional(&mut **tx)
    .await?;
    let total = match total {
        Some(total) => total as u64,
        None if amount == 0 => total_in_tx(tx, guild_id, member_id).await?,
        None => return Ok(None),
    };
    let season_id = season_id_for_ms(at_ms);
    if amount > 0 && upsert_seasonal(tx, guild_id, &season_id, member_id, amount, &at).await? == 0 {
        return Ok(None);
    }
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, channel_id, occurred_at, source, xp, decision)
         VALUES ($1, $2, $3, $4::text::timestamptz, $5, $6, $7)",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(channel_id)
    .bind(at)
    .bind(source)
    .bind(amount as i32)
    .bind(decision)
    .execute(&mut **tx)
    .await?;
    let previous_level = level_for_xp(total - amount);
    let level = level_for_xp(total);
    Ok(Some(XpAward {
        awarded: amount,
        total_xp: total,
        level,
        previous_level,
        leveled_up: level > previous_level,
    }))
}

/// Leave the decision-marked 0-XP audit row for a policy-capped attempt
/// (AC2): capped attempts are observable — unlike cooldown rejections, which
/// write nothing — without granting XP or consuming extra state (no
/// cooldown, level or projection write). Runs in the caller's serialized
/// award transaction; the caller commits.
async fn record_capped_attempt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
    source: XpSource,
    at_norm: &str,
    channel_id: Option<&str>,
    decision: &str,
) -> Result<(), LevelingStoreError> {
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at, channel_id, decision)
         VALUES ($1, $2, $3, 0, $4::text::timestamptz, $5, $6)",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(source.as_str())
    .bind(at_norm)
    .bind(channel_id)
    .bind(decision)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Leave the decision-marked 0-XP audit row for a short-message attempt while
/// consuming the message cooldown once (approved participation design:
/// trimmed < 8 scalars, no embed/attachment). Unlike cap/ladder rows this
/// claims `xp_cooldowns` in the same transaction, so a quick follow-up stays
/// blocked and the blocked attempt does not restart the clock. A lost
/// cooldown race stays silent like legacy (no row, no state).
///
/// Runs in the caller's serialized award transaction; the caller rolls back
/// on a lost claim and commits otherwise. Taking `tx` (rather than `pool`)
/// keeps short awards on one pooled connection: the caller already holds the
/// advisory and member-row locks in `tx`, so opening a second transaction
/// here would hold-and-wait on a second connection for every short message.
async fn record_short_attempt(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
    at_ms: i64,
    at_norm: &str,
    channel_id: Option<&str>,
) -> Result<bool, LevelingStoreError> {
    let cutoff_iso = format_iso_millis(at_ms - AWARD_COOLDOWN_SECONDS as i64 * 1000);
    let claimed: Option<(String,)> = sqlx::query_as(
        "INSERT INTO xp_cooldowns (guild_id, member_id, source, last_awarded_at)
         VALUES ($1, $2, 'message', $3::text::timestamptz)
         ON CONFLICT (guild_id, member_id, source) DO UPDATE
           SET last_awarded_at = excluded.last_awarded_at
         WHERE xp_cooldowns.last_awarded_at <= $4::text::timestamptz
         RETURNING last_awarded_at::text",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(at_norm)
    .bind(cutoff_iso)
    .fetch_optional(&mut **tx)
    .await?;
    if claimed.is_none() {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at, channel_id, decision)
         VALUES ($1, $2, 'message', 0, $3::text::timestamptz, $4, 'short_message')",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(at_norm)
    .bind(channel_id)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

/// The saved award of a message that Discord sent again, because the bot
/// stopped before its checkpoint. It adds no XP, so `awarded` is 0.
/// `leveled_up` says whether the message reached a new level the first time: the
/// role is given after the XP is saved, so it may still be missing (#3498).
/// `None` when this message earned nothing. Decay rows are seasonal losses and
/// not part of the lifetime total.
async fn replayed_award(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: &str,
    member_id: &str,
    at_norm: &str,
    channel_id: Option<&str>,
    total_xp: u64,
) -> Result<Option<XpAward>, LevelingStoreError> {
    // Awards are inserted under the member lock. Their ids preserve that
    // order even when a voice award and a message share a timestamp.
    let saved: Option<(i32, i64)> = sqlx::query_as(
        "SELECT m.xp, (SELECT COALESCE(SUM(xp), 0) FROM xp_awards
                       WHERE guild_id = m.guild_id AND member_id = m.member_id
                         AND id > m.id AND source <> 'decay')
         FROM xp_awards m
         WHERE m.guild_id = $1 AND m.member_id = $2 AND m.source = 'message'
           AND m.xp > 0 AND m.occurred_at = $3::text::timestamptz
           AND m.channel_id IS NOT DISTINCT FROM $4",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(at_norm)
    .bind(channel_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(saved.map(|(amount, later)| {
        let reached = total_xp.saturating_sub(later as u64);
        let previous_level = level_for_xp(reached.saturating_sub(amount as u64));
        let level = level_for_xp(reached);
        XpAward {
            awarded: 0,
            total_xp,
            level,
            previous_level,
            leveled_up: level > previous_level,
        }
    }))
}

/// Award message XP (legacy `awardMessage` base [`MESSAGE_XP`]) through the
/// anti-gaming policy (AC2): the short-message floor, the 15/5/0 daily
/// ladder, the 150 XP UTC-day cap and same-channel burst halving adjudicate
/// every attempt via [`adjudicate_message_award`]; granted awards mirror into
/// the seasonal projection (AC3). Lifetime XP, the MEE6 curve and role grants
/// are unchanged; short, capped and ladder-exhausted attempts leave a
/// decision-marked 0-XP audit row while cooldown and ceiling rejections stay
/// silent like legacy. A message that comes back after its award was saved
/// reports that award again with `awarded` 0.
///
/// Only transient shape travels here: the trimmed scalar count (`None` is
/// unknown shape when MESSAGE_CONTENT is absent and preserves the existing
/// award) plus the embed/attachment bit. Bodies are never carried, persisted
/// or logged by this path.
pub async fn award_message(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    at_iso: &str,
    channel_id: Option<&str>,
    content_length: Option<usize>,
    has_embed_or_attachment: bool,
) -> Result<XpAward, LevelingStoreError> {
    award_message_inner(
        pool,
        guild_id,
        member_id,
        at_iso,
        channel_id,
        content_length,
        has_embed_or_attachment,
        None,
    )
    .await
}

/// [`award_message`] with the guild's gateway session guard verified inside
/// the award transaction.
#[allow(clippy::too_many_arguments)]
pub async fn award_message_guarded(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    at_iso: &str,
    channel_id: Option<&str>,
    content_length: Option<usize>,
    has_embed_or_attachment: bool,
    guard: &GatewayRecordGuard,
) -> Result<XpAward, LevelingStoreError> {
    award_message_inner(
        pool,
        guild_id,
        member_id,
        at_iso,
        channel_id,
        content_length,
        has_embed_or_attachment,
        Some(guard),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn award_message_inner(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    at_iso: &str,
    channel_id: Option<&str>,
    content_length: Option<usize>,
    has_embed_or_attachment: bool,
    guard: Option<&GatewayRecordGuard>,
) -> Result<XpAward, LevelingStoreError> {
    let at_ms = validate_at(at_iso)?;
    let at_norm = format_iso_millis(at_ms);
    let Some(mut tx) = begin_award(pool, guild_id, member_id, at_ms, guard).await? else {
        return current_award(pool, guild_id, member_id).await;
    };
    lock_member_row(&mut tx, guild_id, member_id).await?;
    let previous_xp = total_in_tx(&mut tx, guild_id, member_id).await?;
    let since =
        seconds_since_last_award(&mut tx, guild_id, member_id, XpSource::Message, at_ms).await?;
    let (day_start, day_end) = utc_day_bounds(at_ms);
    let (day_count, day_total) = day_counters(
        &mut tx,
        guild_id,
        member_id,
        XpSource::Message,
        &format_iso_millis(day_start),
        &format_iso_millis(day_end),
    )
    .await?;
    let channel_recent = same_channel_recent(
        &mut tx,
        guild_id,
        member_id,
        channel_id,
        &format_iso_millis(at_ms - 600_000),
    )
    .await?;
    let is_short =
        content_length.is_some_and(|n| n < MESSAGE_SHORT_MIN_LEN) && !has_embed_or_attachment;
    let policy = adjudicate_message_award(MessageAwardInput {
        previous_xp,
        daily_award_index: day_count as usize,
        day_total_xp: day_total,
        seconds_since_last_award: since,
        content_len: content_length.unwrap_or(MESSAGE_SHORT_MIN_LEN),
        has_embed_or_attachment,
        same_channel_awards_in_10min: channel_recent as usize,
        headroom: MAX_STORED_XP - previous_xp,
    });
    if policy.awarded > 0 {
        let amount = policy.awarded;
        let cutoff_iso = format_iso_millis(at_ms - AWARD_COOLDOWN_SECONDS as i64 * 1000);
        let claimed: Option<(String,)> = sqlx::query_as(
            "INSERT INTO xp_cooldowns (guild_id, member_id, source, last_awarded_at)
             VALUES ($1, $2, $3, $4::text::timestamptz)
             ON CONFLICT (guild_id, member_id, source) DO UPDATE
               SET last_awarded_at = excluded.last_awarded_at
             WHERE xp_cooldowns.last_awarded_at <= $5::text::timestamptz
             RETURNING last_awarded_at::text",
        )
        .bind(guild_id)
        .bind(member_id)
        .bind(XpSource::Message.as_str())
        .bind(&at_norm)
        .bind(cutoff_iso)
        .fetch_optional(&mut *tx)
        .await?;
        if claimed.is_none() {
            tx.rollback().await?;
            return current_award(pool, guild_id, member_id).await;
        }
        let message_xp = amount;
        let row: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO member_levels
               (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at)
             VALUES ($1, $2, $3, $4, $5, 0, $6::text::timestamptz)
             ON CONFLICT (guild_id, member_id) DO UPDATE SET
               xp = member_levels.xp + excluded.xp,
               message_xp = member_levels.message_xp + excluded.message_xp,
               voice_xp = member_levels.voice_xp + excluded.voice_xp,
               updated_at = excluded.updated_at
             WHERE member_levels.xp <= $7
             RETURNING xp",
        )
        .bind(guild_id)
        .bind(member_id)
        .bind(amount as i64)
        .bind(message_xp as i64)
        .bind(0_i64)
        .bind(&at_norm)
        .bind((MAX_STORED_XP - amount) as i64)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((total,)) = row else {
            tx.rollback().await?;
            return current_award(pool, guild_id, member_id).await;
        };
        sqlx::query(
            "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at, channel_id)
             VALUES ($1, $2, $3, $4, $5::text::timestamptz, $6)",
        )
        .bind(guild_id)
        .bind(member_id)
        .bind(XpSource::Message.as_str())
        .bind(amount as i64)
        .bind(&at_norm)
        .bind(channel_id)
        .execute(&mut *tx)
        .await?;
        let season_id = season_id_for_ms(at_ms);
        match upsert_seasonal(&mut tx, guild_id, &season_id, member_id, amount, &at_norm).await {
            Ok(affected) => {
                if affected == 0 {
                    tx.rollback().await?;
                    return current_award(pool, guild_id, member_id).await;
                }
            }
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        }
        tx.commit().await?;
        let total_xp = total as u64;
        let previous_level = level_for_xp(total_xp - amount);
        let level = level_for_xp(total_xp);
        return Ok(XpAward {
            awarded: amount,
            total_xp,
            level,
            previous_level,
            leveled_up: level > previous_level,
        });
    }
    let cooldown_blocked = since.is_some_and(|s| s < AWARD_COOLDOWN_SECONDS);
    let ladder: u64 = if day_count < 5 {
        MESSAGE_XP
    } else if day_count < 10 {
        5
    } else {
        0
    };
    let burst = if channel_recent >= 2 {
        ladder / 2
    } else {
        ladder
    };
    let ceiling = burst > 0 && burst > MAX_STORED_XP - previous_xp;
    if cooldown_blocked || ceiling {
        // Only a message that is not newer than the last award can be a repeat.
        let replayed = if since == Some(0) {
            replayed_award(
                &mut tx,
                guild_id,
                member_id,
                &at_norm,
                channel_id,
                previous_xp,
            )
            .await?
        } else {
            None
        };
        tx.rollback().await?;
        return match replayed {
            Some(award) => Ok(award),
            None => current_award(pool, guild_id, member_id).await,
        };
    }
    if is_short {
        let claimed =
            record_short_attempt(&mut tx, guild_id, member_id, at_ms, &at_norm, channel_id).await?;
        if !claimed {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        return current_award(pool, guild_id, member_id).await;
    }
    let decision = if day_total >= MESSAGE_DAILY_CAP_XP {
        "daily_cap"
    } else {
        "daily_ladder_exhausted"
    };
    record_capped_attempt(
        &mut tx,
        guild_id,
        member_id,
        XpSource::Message,
        &at_norm,
        channel_id,
        decision,
    )
    .await?;
    tx.commit().await?;
    current_award(pool, guild_id, member_id).await
}

/// Award voice XP for a session duration (legacy `awardVoice`: whole minutes
/// × 5 XP per minute; sub-minute sessions award nothing and touch no
/// cooldown row) through the anti-gaming UTC-day cap (AC2, 120 XP):
/// attempts past the cap leave a decision-marked 0-XP audit row, and granted
/// awards mirror into the seasonal projection (AC3).
pub async fn award_voice(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    duration_seconds: u64,
    at_iso: &str,
    channel_id: Option<&str>,
) -> Result<XpAward, LevelingStoreError> {
    award_voice_inner(
        pool,
        guild_id,
        member_id,
        duration_seconds,
        at_iso,
        channel_id,
        None,
    )
    .await
}

/// [`award_voice`] with the guild's gateway session guard verified inside the
/// award transaction.
pub async fn award_voice_guarded(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    duration_seconds: u64,
    at_iso: &str,
    channel_id: Option<&str>,
    guard: &GatewayRecordGuard,
) -> Result<XpAward, LevelingStoreError> {
    award_voice_inner(
        pool,
        guild_id,
        member_id,
        duration_seconds,
        at_iso,
        channel_id,
        Some(guard),
    )
    .await
}

async fn award_voice_inner(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
    duration_seconds: u64,
    at_iso: &str,
    channel_id: Option<&str>,
    guard: Option<&GatewayRecordGuard>,
) -> Result<XpAward, LevelingStoreError> {
    let base = voice_xp_for_duration(duration_seconds);
    if base == 0 {
        validate_at(at_iso)?;
        return current_award(pool, guild_id, member_id).await;
    }
    let at_ms = validate_at(at_iso)?;
    let at_norm = format_iso_millis(at_ms);
    // The duration is rounded down to a second, so the session may have begun
    // up to 999 ms earlier.
    let duration_ms = i64::try_from(duration_seconds.saturating_mul(1000).saturating_add(999))
        .unwrap_or(i64::MAX);
    let began_at_ms = at_ms.saturating_sub(duration_ms);
    let Some(mut tx) = begin_award(pool, guild_id, member_id, began_at_ms, guard).await? else {
        return current_award(pool, guild_id, member_id).await;
    };
    lock_member_row(&mut tx, guild_id, member_id).await?;
    let since =
        seconds_since_last_award(&mut tx, guild_id, member_id, XpSource::Voice, at_ms).await?;
    if since.is_some_and(|s| s < AWARD_COOLDOWN_SECONDS) {
        tx.rollback().await?;
        return current_award(pool, guild_id, member_id).await;
    }
    let (day_start, day_end) = utc_day_bounds(at_ms);
    let (_, day_total) = day_counters(
        &mut tx,
        guild_id,
        member_id,
        XpSource::Voice,
        &format_iso_millis(day_start),
        &format_iso_millis(day_end),
    )
    .await?;
    let remaining = VOICE_DAILY_CAP_XP.saturating_sub(day_total);
    if remaining == 0 {
        record_capped_attempt(
            &mut tx,
            guild_id,
            member_id,
            XpSource::Voice,
            &at_norm,
            channel_id,
            "daily_cap",
        )
        .await?;
        tx.commit().await?;
        return current_award(pool, guild_id, member_id).await;
    }
    let amount = base.min(remaining);
    let previous_xp = total_in_tx(&mut tx, guild_id, member_id).await?;
    if amount > MAX_STORED_XP - previous_xp {
        tx.rollback().await?;
        return current_award(pool, guild_id, member_id).await;
    }
    let cutoff_iso = format_iso_millis(at_ms - AWARD_COOLDOWN_SECONDS as i64 * 1000);
    let claimed: Option<(String,)> = sqlx::query_as(
        "INSERT INTO xp_cooldowns (guild_id, member_id, source, last_awarded_at)
         VALUES ($1, $2, $3, $4::text::timestamptz)
         ON CONFLICT (guild_id, member_id, source) DO UPDATE
           SET last_awarded_at = excluded.last_awarded_at
         WHERE xp_cooldowns.last_awarded_at <= $5::text::timestamptz
         RETURNING last_awarded_at::text",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(XpSource::Voice.as_str())
    .bind(&at_norm)
    .bind(cutoff_iso)
    .fetch_optional(&mut *tx)
    .await?;
    if claimed.is_none() {
        tx.rollback().await?;
        return current_award(pool, guild_id, member_id).await;
    }
    let row: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO member_levels
           (guild_id, member_id, xp, message_xp, voice_xp, imported_xp, updated_at)
         VALUES ($1, $2, $3, $4, $5, 0, $6::text::timestamptz)
         ON CONFLICT (guild_id, member_id) DO UPDATE SET
           xp = member_levels.xp + excluded.xp,
           message_xp = member_levels.message_xp + excluded.message_xp,
           voice_xp = member_levels.voice_xp + excluded.voice_xp,
           updated_at = excluded.updated_at
         WHERE member_levels.xp <= $7
         RETURNING xp",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(amount as i64)
    .bind(0_i64)
    .bind(amount as i64)
    .bind(&at_norm)
    .bind((MAX_STORED_XP - amount) as i64)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((total,)) = row else {
        tx.rollback().await?;
        return current_award(pool, guild_id, member_id).await;
    };
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at, channel_id)
         VALUES ($1, $2, $3, $4, $5::text::timestamptz, $6)",
    )
    .bind(guild_id)
    .bind(member_id)
    .bind(XpSource::Voice.as_str())
    .bind(amount as i64)
    .bind(&at_norm)
    .bind(channel_id)
    .execute(&mut *tx)
    .await?;
    let season_id = season_id_for_ms(at_ms);
    match upsert_seasonal(&mut tx, guild_id, &season_id, member_id, amount, &at_norm).await {
        Ok(affected) => {
            if affected == 0 {
                tx.rollback().await?;
                return current_award(pool, guild_id, member_id).await;
            }
        }
        Err(err) => {
            let _ = tx.rollback().await;
            return Err(err);
        }
    }
    tx.commit().await?;
    let total_xp = total as u64;
    let previous_level = level_for_xp(total_xp - amount);
    let level = level_for_xp(total_xp);
    Ok(XpAward {
        awarded: amount,
        total_xp,
        level,
        previous_level,
        leveled_up: level > previous_level,
    })
}

/// Monday seasonal-decay tick (AC2): decay every seasonal row in
/// `(guild_id, season_id)` inactive more than 28 days as of `as_of_iso`, 10 %
/// per newly overdue week (multiplicative). The `decayed_weeks` watermark
/// records how many overdue weeks each row has already absorbed: a rerun of
/// the same tick applies zero weeks (no write, no audit row) and consecutive
/// Monday ticks apply exactly one week each, so the cumulative factor stays
/// 0.9^n instead of compounding past decay. Each decayed member gets one
/// `source='decay'` audit row carrying the decayed amount; lifetime XP is
/// never touched. Returns the number of members decayed.
pub async fn apply_seasonal_decay(
    pool: &PgPool,
    guild_id: &str,
    season_id: &str,
    as_of_iso: &str,
) -> Result<u64, LevelingStoreError> {
    let as_of_ms = validate_at(as_of_iso)?;
    let as_of_norm = format_iso_millis(as_of_ms);
    let mut tx = pool.begin().await?;
    // An opt-out then waits for this tick, or commits first and is seen below.
    sqlx::query("LOCK TABLE member_season_xp, xp_awards IN ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let mut decayed = 0u64;
    let mut after = None::<String>;
    while decayed < 25 {
        let rows: Vec<(String, i64, i32, i64)> = sqlx::query_as(
            "SELECT member_id, seasonal_xp, decayed_weeks,
                    FLOOR(EXTRACT(EPOCH FROM updated_at) * 1000)::bigint
             FROM member_season_xp WHERE guild_id = $1 AND season_id = $2
               AND ($3::text IS NULL OR member_id > $3)
               AND seasonal_xp > 0
               AND NOT EXISTS (SELECT FROM privacy_opt_outs o
                               WHERE o.guild_id = $1 AND o.member_id = member_season_xp.member_id)
               AND FLOOR(EXTRACT(EPOCH FROM updated_at) * 1000)::bigint <=
                   $4::bigint - (28::bigint + 7 * (GREATEST(decayed_weeks, 0)::bigint + 1)) * 86400000
             ORDER BY member_id LIMIT 25 FOR UPDATE",
        )
        .bind(guild_id)
        .bind(season_id)
        .bind(after.as_deref())
        .bind(as_of_ms)
        .fetch_all(&mut *tx)
        .await?;
        if rows.is_empty() {
            break;
        }
        for (member_id, seasonal_xp, decayed_weeks, updated_ms) in rows {
            if decayed == 25 {
                break;
            }
            after = Some(member_id.clone());
            let days_inactive = (as_of_ms - updated_ms).max(0) as u64 / 86_400_000;
            let new_weeks = seasonal_decay_new_weeks(days_inactive, decayed_weeks.max(0) as u64);
            if new_weeks == 0 {
                continue;
            }
            let next = seasonal_xp_after_decay_weeks(seasonal_xp as u64, new_weeks);
            let lost = (seasonal_xp as u64).saturating_sub(next);
            if lost == 0 {
                continue;
            }
            let total_weeks =
                i32::try_from(decayed_weeks.max(0) as u64 + new_weeks).unwrap_or(i32::MAX);
            sqlx::query(
                "UPDATE member_season_xp SET seasonal_xp = $3, decayed_weeks = $4
             WHERE guild_id = $1 AND season_id = $2 AND member_id = $5",
            )
            .bind(guild_id)
            .bind(season_id)
            .bind(next as i64)
            .bind(total_weeks)
            .bind(&member_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
            "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at, channel_id, decision)
             VALUES ($1, $2, 'decay', $3, $4::text::timestamptz, NULL, 'seasonal_decay')",
        )
        .bind(guild_id)
        .bind(&member_id)
        .bind(lost as i64)
        .bind(&as_of_norm)
        .execute(&mut *tx)
        .await?;
            decayed += 1;
        }
    }
    tx.commit().await?;
    Ok(decayed)
}

/// Current award view with nothing granted (legacy `currentAward`).
pub async fn current_award(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
) -> Result<XpAward, LevelingStoreError> {
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT xp FROM member_levels WHERE guild_id = $1 AND member_id = $2")
            .bind(guild_id)
            .bind(member_id)
            .fetch_optional(pool)
            .await?;
    let total_xp = row.map(|(xp,)| xp as u64).unwrap_or(0);
    let level = level_for_xp(total_xp);
    Ok(XpAward {
        awarded: 0,
        total_xp,
        level,
        previous_level: level,
        leveled_up: false,
    })
}

/// Full read model for `/rank` (legacy `profile`): XP split, 1-based rank
/// with ties broken by member id ascending, member count, next-level floor.
/// A member with no row reads zero XP and no rank; stored zero-XP rows rank.
///
/// One statement, so XP, rank and member count share a single snapshot: an
/// award committing between separate SELECTs would otherwise compare the new
/// rows against a stale XP bound and rank a sole member 2 of 1 (TOG-10359).
/// Wrapping the three reads in a default READ COMMITTED transaction would
/// not fix that — each statement would still see a fresh snapshot.
pub async fn profile(
    pool: &PgPool,
    guild_id: &str,
    member_id: &str,
) -> Result<LevelProfile, LevelingStoreError> {
    let (xp, message_xp, voice_xp, imported_xp, rank, member_count): (
        i64,
        i64,
        i64,
        i64,
        Option<i64>,
        i64,
    ) = sqlx::query_as(
        "SELECT
           COALESCE(m.xp, 0),
           COALESCE(m.message_xp, 0),
           COALESCE(m.voice_xp, 0),
           COALESCE(m.imported_xp, 0),
           CASE WHEN m.member_id IS NULL THEN NULL
                ELSE (SELECT COUNT(*) + 1 FROM member_levels
                      WHERE guild_id = $1
                        AND (xp > m.xp OR (xp = m.xp AND member_id < $2)))
           END,
           (SELECT COUNT(*) FROM member_levels WHERE guild_id = $1)
         FROM (SELECT 1) AS one
         LEFT JOIN member_levels m
           ON m.guild_id = $1 AND m.member_id = $2",
    )
    .bind(guild_id)
    .bind(member_id)
    .fetch_one(pool)
    .await?;
    let (xp, message_xp, voice_xp, imported_xp) = (
        xp as u64,
        message_xp as u64,
        voice_xp as u64,
        imported_xp as u64,
    );
    let level = level_for_xp(xp);
    Ok(LevelProfile {
        guild_id: guild_id.to_owned(),
        member_id: member_id.to_owned(),
        xp,
        level,
        message_xp,
        voice_xp,
        imported_xp,
        rank: rank.map(|rank| rank as u64),
        member_count: member_count as u64,
        next_level_xp: super::leveling::total_xp_for_level(level + 1),
    })
}

/// The one rule for who a board may show, count or look up: no leaderboard
/// hide from any source and no analytics opt-out. Expects the guild in `$1`.
macro_rules! shown_on_boards {
    ($member:literal) => {
        concat!(
            "(NOT EXISTS (SELECT FROM leaderboard_hides h
                          WHERE h.guild_id = $1 AND h.member_id = ",
            $member,
            ") AND NOT EXISTS (SELECT FROM privacy_opt_outs a
                               WHERE a.guild_id = $1 AND a.member_id = ",
            $member,
            "))"
        )
    };
}

/// Monotonic stamp captured with a board or rank snapshot so a caller can
/// prove no hide source or web-sync contract row committed before the website
/// confirmed its live list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityStamp {
    pub web_list: String,
    pub hides_revision: i64,
}

/// Open the one snapshot a board read runs in, or refuse unless every source of
/// hides is known there, returning its `web_list` timestamp and monotonic
/// `hides_revision`.
async fn open_consistent_visibility(
    pool: &PgPool,
    guild_id: &str,
) -> Result<(Transaction<'static, Postgres>, VisibilityStamp), LevelingStoreError> {
    let mut snapshot = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT to_char(m.web_hides_synced_at AT TIME ZONE 'UTC',
                        'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
                r.revision
         FROM web_contract_meta m
         JOIN leaderboard_hide_revision r ON r.singleton
         WHERE m.singleton AND COALESCE(m.guild_id, $1) = $1
           AND m.hides_guild_id = $1 AND $1 <> ALL (m.purged_guild_ids)
           AND m.web_hides_synced_at IS NOT NULL
           AND m.support_hides_confirmed_at IS NOT NULL",
    )
    .bind(guild_id)
    .fetch_optional(&mut *snapshot)
    .await?;
    let Some((web_list, hides_revision)) = row else {
        return Err(LevelingStoreError::VisibilityUnknown);
    };
    Ok((
        snapshot,
        VisibilityStamp {
            web_list,
            hides_revision,
        },
    ))
}

/// True only when coverage is still confirmed, not purged, `revision` equals
/// `stamp.hides_revision`, and `web_hides_synced_at` equals both
/// `stamp.web_list` and `confirmed_list` (as PostgreSQL `timestamptz`, so
/// `.000Z` and `.000000Z` match). Malformed timestamps return `Ok(false)`.
pub async fn visibility_unchanged(
    pool: &PgPool,
    guild_id: &str,
    stamp: &VisibilityStamp,
    confirmed_list: &str,
) -> Result<bool, LevelingStoreError> {
    if confirmed_list.is_empty() {
        return Ok(false);
    }
    let result: Result<bool, sqlx::Error> = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM web_contract_meta m
             JOIN leaderboard_hide_revision r ON r.singleton
             WHERE m.singleton AND COALESCE(m.guild_id, $1) = $1
               AND m.hides_guild_id = $1 AND $1 <> ALL (m.purged_guild_ids)
               AND m.support_hides_confirmed_at IS NOT NULL
               AND m.web_hides_synced_at = $2::text::timestamptz
               AND m.web_hides_synced_at = $3::text::timestamptz
               AND r.revision = $4
         )",
    )
    .bind(guild_id)
    .bind(&stamp.web_list)
    .bind(confirmed_list)
    .bind(stamp.hides_revision)
    .fetch_one(pool)
    .await;
    match result {
        Ok(unchanged) => Ok(unchanged),
        Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("22007") => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Open the one snapshot a board read runs in, or refuse unless every source of
/// hides is known there. `confirmed_list` is the list the website just said
/// matches its members' choices, and it must be the list stored here. Staff must
/// also have confirmed that earlier support hides are recorded: an empty table
/// does not say so. Both must have been given for this guild, and a guild purge
/// that deleted its hides here refuses it for good (migration 0516). Read the
/// board from the returned transaction. A list that
/// lands after this check may already be out of date, and could drop a hide.
async fn known_visibility(
    pool: &PgPool,
    guild_id: &str,
    confirmed_list: Option<&str>,
) -> Result<Transaction<'static, Postgres>, LevelingStoreError> {
    let mut snapshot = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM web_contract_meta
                        WHERE singleton AND COALESCE(guild_id, $1) = $1
                          AND hides_guild_id = $1 AND $1 <> ALL (purged_guild_ids)
                          AND web_hides_synced_at = $2::text::timestamptz
                          AND support_hides_confirmed_at IS NOT NULL)",
    )
    .bind(guild_id)
    .bind(confirmed_list)
    .fetch_one(&mut *snapshot)
    .await?;
    if known {
        Ok(snapshot)
    } else {
        Err(LevelingStoreError::VisibilityUnknown)
    }
}

async fn visible_rank_in(
    snapshot: &mut Transaction<'static, Postgres>,
    guild_id: &str,
    viewer_id: &str,
    member_id: &str,
    at_ms: i64,
) -> Result<Option<(u64, Option<u64>, u64, VoiceSeedingRank)>, LevelingStoreError> {
    let row: Option<(i64, Option<i64>, i64, i32, i32, bool)> = sqlx::query_as(concat!(
        "WITH visibility AS (
             SELECT NOT EXISTS (SELECT FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)
                AND NOT EXISTS (SELECT FROM member_exclusions WHERE guild_id = $1 AND member_id = $2)
                AS show_seeding
         )
         SELECT COALESCE(m.xp, 0),
                CASE WHEN m.member_id IS NOT NULL THEN tally.ahead + 1 END,
                tally.member_count,
                COALESCE(s.rooms_sparked_lifetime, 0),
                CASE WHEN s.last_qualified_day >= ($3::text::timestamptz AT TIME ZONE 'UTC')::date - 1
                     THEN s.current_streak_days ELSE 0 END,
                show_seeding AND EXISTS (SELECT FROM member_badges
                        WHERE guild_id = $1 AND member_id = $2 AND badge_key = 'founding_regular')
         FROM visibility
         LEFT JOIN member_levels m ON m.guild_id = $1 AND m.member_id = $2
         CROSS JOIN LATERAL (
             SELECT COUNT(*) FILTER (WHERE l.xp > m.xp OR (l.xp = m.xp AND l.member_id < $2)) AS ahead,
                    COUNT(*) AS member_count
             FROM member_levels l WHERE l.guild_id = $1
               AND (($4 AND l.member_id = m.member_id) OR ",
        shown_on_boards!("l.member_id"),
        ")
         ) AS tally
         LEFT JOIN member_voice_seeding_stats s ON s.guild_id = $1 AND s.member_id = $2 AND show_seeding
         WHERE $4 OR ",
        shown_on_boards!("$2"),
    ))
    .bind(guild_id)
    .bind(member_id)
    .bind(format_iso_millis(at_ms))
    .bind(viewer_id == member_id)
    .fetch_optional(&mut **snapshot)
    .await?;
    Ok(row.map(|(xp, rank, count, sparks, streak, badge)| {
        (
            xp as u64,
            rank.map(|rank| rank as u64),
            count as u64,
            VoiceSeedingRank {
                rooms_sparked: sparks as u64,
                streak_days: streak as u64,
                founding_regular: badge,
            },
        )
    }))
}

/// Read the command's lifetime rank and seeding line. Anyone else gets `None`
/// for a member hidden by any source. Members looking themselves up get their
/// XP and the rank they would have under any of the four hides, and count
/// themselves; hidden members disappear from everyone else's rank and count.
/// An analytics opt-out still drops the member's seeding line, as its data is deleted.
/// A point lookup supplies the target XP while one pass counts visible members
/// and the subset that ranks ahead of the target.
pub async fn visible_rank(
    pool: &PgPool,
    guild_id: &str,
    viewer_id: &str,
    member_id: &str,
    at_ms: i64,
    confirmed_list: Option<&str>,
) -> Result<Option<(u64, Option<u64>, u64, VoiceSeedingRank)>, LevelingStoreError> {
    let mut snapshot = known_visibility(pool, guild_id, confirmed_list).await?;
    visible_rank_in(&mut snapshot, guild_id, viewer_id, member_id, at_ms).await
}

/// Read lifetime rank and seeding line together with the snapshot's
/// [`VisibilityStamp`] for cross-database confirmation checks.
pub async fn visible_rank_stamped(
    pool: &PgPool,
    guild_id: &str,
    viewer_id: &str,
    member_id: &str,
    at_ms: i64,
) -> Result<
    (
        Option<(u64, Option<u64>, u64, VoiceSeedingRank)>,
        VisibilityStamp,
    ),
    LevelingStoreError,
> {
    let (mut snapshot, stamp) = open_consistent_visibility(pool, guild_id).await?;
    let rank = visible_rank_in(&mut snapshot, guild_id, viewer_id, member_id, at_ms).await?;
    Ok((rank, stamp))
}

/// Leaderboard page (legacy `leaderboard`): XP descending, member id
/// ascending, 1-based page ranks. The limit clamps to 1–25
/// ([`clamp_leaderboard_limit`]).
pub async fn leaderboard(
    pool: &PgPool,
    guild_id: &str,
    limit: u64,
) -> Result<Vec<LeaderboardEntry>, LevelingStoreError> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT member_id, xp FROM member_levels
         WHERE guild_id = $1 ORDER BY xp DESC, member_id ASC LIMIT $2",
    )
    .bind(guild_id)
    .bind(clamp_leaderboard_limit(limit) as i64)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(index, (member_id, xp))| {
            let xp = xp as u64;
            LeaderboardEntry {
                member_id,
                xp,
                level: level_for_xp(xp),
                rank: index as u64 + 1,
            }
        })
        .collect())
}

async fn seasonal_leaderboard_in(
    snapshot: &mut Transaction<'static, Postgres>,
    guild_id: &str,
    season_id: &str,
    limit: u64,
) -> Result<Vec<LeaderboardEntry>, LevelingStoreError> {
    let rows: Vec<(String, i64)> = sqlx::query_as(concat!(
        "SELECT xp.member_id, xp.seasonal_xp FROM member_season_xp xp
         WHERE xp.guild_id = $1 AND xp.season_id = $2 AND ",
        shown_on_boards!("xp.member_id"),
        " ORDER BY xp.seasonal_xp DESC, xp.member_id ASC LIMIT $3",
    ))
    .bind(guild_id)
    .bind(season_id)
    .bind(clamp_leaderboard_limit(limit) as i64)
    .fetch_all(&mut **snapshot)
    .await?;
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(index, (member_id, xp))| {
            let xp = xp as u64;
            LeaderboardEntry {
                member_id,
                xp,
                level: level_for_xp(xp),
                rank: index as u64 + 1,
            }
        })
        .collect())
}

/// Seasonal leaderboard page (AC3): `seasonal_xp` descending, member id
/// ascending, 1-based page ranks, scoped to one `(guild_id, season_id)`.
/// The limit clamps to 1–25 ([`clamp_leaderboard_limit`]), matching the
/// legacy page shape. An empty season returns an empty page; callers must
/// render the honest empty seasonal reply and never fall back to lifetime
/// totals. Each entry's `xp` and `level` derive from `seasonal_xp`, exactly
/// as [`leaderboard`] derives both from the XP column it reads.
pub async fn seasonal_leaderboard(
    pool: &PgPool,
    guild_id: &str,
    season_id: &str,
    limit: u64,
    confirmed_list: Option<&str>,
) -> Result<Vec<LeaderboardEntry>, LevelingStoreError> {
    let mut snapshot = known_visibility(pool, guild_id, confirmed_list).await?;
    seasonal_leaderboard_in(&mut snapshot, guild_id, season_id, limit).await
}

/// Read a seasonal leaderboard page together with its [`VisibilityStamp`].
pub async fn seasonal_leaderboard_stamped(
    pool: &PgPool,
    guild_id: &str,
    season_id: &str,
    limit: u64,
) -> Result<(Vec<LeaderboardEntry>, VisibilityStamp), LevelingStoreError> {
    let (mut snapshot, stamp) = open_consistent_visibility(pool, guild_id).await?;
    let entries = seasonal_leaderboard_in(&mut snapshot, guild_id, season_id, limit).await?;
    Ok((entries, stamp))
}

async fn seasonal_sparks_in(
    snapshot: &mut Transaction<'static, Postgres>,
    guild_id: &str,
    season: &str,
    limit: u64,
) -> Result<Vec<(String, i64)>, LevelingStoreError> {
    Ok(sqlx::query_as(concat!(
        "SELECT d.member_id, SUM(d.sparks_started) AS sparks FROM voice_seeding_daily d
         WHERE d.guild_id = $1 AND d.season_id = $2 AND d.sparks_started > 0 AND ",
        shown_on_boards!("d.member_id"),
        "
           AND NOT EXISTS (SELECT FROM member_exclusions e
                           WHERE e.guild_id = $1 AND e.member_id = d.member_id)
         GROUP BY d.member_id ORDER BY sparks DESC, d.member_id ASC LIMIT $3",
    ))
    .bind(guild_id)
    .bind(season)
    .bind(clamp_leaderboard_limit(limit) as i64)
    .fetch_all(&mut **snapshot)
    .await?)
}

/// Sum starter credits across the season before ranking visible members.
pub async fn seasonal_sparks(
    pool: &PgPool,
    guild_id: &str,
    season: &str,
    limit: u64,
    confirmed_list: Option<&str>,
) -> Result<Vec<(String, i64)>, LevelingStoreError> {
    let mut snapshot = known_visibility(pool, guild_id, confirmed_list).await?;
    seasonal_sparks_in(&mut snapshot, guild_id, season, limit).await
}

/// Read seasonal Rooms Sparked leaders together with their [`VisibilityStamp`].
pub async fn seasonal_sparks_stamped(
    pool: &PgPool,
    guild_id: &str,
    season: &str,
    limit: u64,
) -> Result<(Vec<(String, i64)>, VisibilityStamp), LevelingStoreError> {
    let (mut snapshot, stamp) = open_consistent_visibility(pool, guild_id).await?;
    let entries = seasonal_sparks_in(&mut snapshot, guild_id, season, limit).await?;
    Ok((entries, stamp))
}

/// Stored reward ladder, ascending by level (legacy `roleRewards`).
pub async fn role_rewards(
    pool: &PgPool,
    guild_id: &str,
) -> Result<Vec<LevelRoleReward>, LevelingStoreError> {
    let rows: Vec<(i32, String)> = sqlx::query_as(
        "SELECT level, role_id FROM level_role_rewards WHERE guild_id = $1 ORDER BY level ASC",
    )
    .bind(guild_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(level, role_id)| LevelRoleReward {
            level: level as u64,
            role_id,
        })
        .collect())
}

/// Replace the full reward configuration atomically (legacy
/// `replaceRoleRewards`): normalize (last row per level wins, ascending),
/// then delete-all + insert in one transaction. Invalid rows fail before any
/// write.
///
/// A transaction alone does not serialize two replacements: with an empty
/// ladder both writers finish `DELETE` before either `INSERT`s, and the
/// commits union two independent configurations (TOG-10359). Row locks
/// cannot cover absent rows, so take a stable per-guild advisory lock first.
/// The cutover import writer (`two-bot-cutover::replace_role_rewards`) takes
/// the same lock with the same key — both crates must keep the strings in
/// sync.
pub async fn replace_role_rewards(
    pool: &PgPool,
    guild_id: &str,
    rewards: &[LevelRoleReward],
) -> Result<(), LevelingStoreError> {
    let normalized = normalize_role_rewards(rewards)?;
    let mut tx = pool.begin().await?;
    let lock_key = format!("{guild_id}:level_role_rewards");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM level_role_rewards WHERE guild_id = $1")
        .bind(guild_id)
        .execute(&mut *tx)
        .await?;
    for reward in &normalized {
        sqlx::query(
            "INSERT INTO level_role_rewards (guild_id, level, role_id) VALUES ($1, $2, $3)",
        )
        .bind(guild_id)
        .bind(reward.level as i64)
        .bind(&reward.role_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}
