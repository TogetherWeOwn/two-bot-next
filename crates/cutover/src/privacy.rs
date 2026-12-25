//! Member privacy opt-out: atomic purge plus guild-scoped suppression plus
//! exactly one audit receipt, and the per-guild analytics toggles.
//!
//! An opt-out deletes the member's analytics rows for the opting guild
//! only — `events` (with the reviewed `member_erasure` predicate, so rows
//! that merely mention the snowflake in serialized metadata go too),
//! the `members` projection row, `invite_snapshots` rows attributing
//! invites to them, Steam links and games, analytics captures in `event_store`,
//! `community_facts` rows (actor, metadata,
//! source-event and idempotency matches from the same reviewed plan), XP
//! totals, seasons, awards and cooldowns, Voice Seeding totals and streaks,
//! Sparks naming them as either member, badges, catch-up rows, event voice
//! presence, and closed lobby cards they started —
//! then installs the `(guild_id, member_id)` suppression
//! row that makes every gated write seam drop future per-user persistence
//! for that pair. The transaction also writes exactly one
//! `privacy_opt_out_audit` receipt (scope plus operator actor plus database
//! timestamp). Any count mismatch, suppression failure or receipt failure
//! rolls the whole transaction back, so a purge can never commit without
//! its suppression and receipt.
//!
//! Scope is deliberately narrower than `erase_member`: moderation,
//! automation, audit, ticket, voice-room, onboarding, rank-role and settings
//! rows are untouched. Those tables serve safety, delivery and
//! accountability rather than analytics; wiping them on an analytics
//! opt-out would blind moderation and break delivery receipts. A member who
//! needs full removal uses the erasure path (`docs/privacy.md`); the two
//! control-plane tombstones this service writes (suppression + receipt) are
//! allowlisted there because deleting suppression would silently resume the
//! persistence the member refused.
//!
//! Like `erase_member`, execute takes bounded locks before counting so a
//! concurrent write cannot slip between count and delete, with a 5-second
//! lock timeout and a 15-second statement timeout. Opt-out and opt-in share
//! a transaction-scoped advisory lock per pair. An already-suppressed pair
//! skips the purge locks and writes no new receipt, but its suppression row
//! takes the time of the new request: a rollback import must not end an opt-out
//! that the member or an operator has just confirmed. A first opt-out still
//! writes a receipt even when there are no stored rows to purge.

pub mod restored;
pub mod steam_import;

use sqlx::{Acquire, PgConnection, Postgres, Transaction};
use two_bot_core::privacy::lock_member_change;

use crate::db::CutoverDb;
use crate::member_erasure::{plan, TableCount, TablePlan};
use crate::retention::CAPTURE_AUDIT;

/// The tables an opt-out purges, in count/delete order. Predicates are the
/// reviewed erasure-plan entries, narrowed in `purge_predicates` where an opt-out
/// keeps rows that an erasure deletes. `member_ranks` is not here: it mirrors
/// Discord roles, including Member roles that staff granted.
const PURGE_TABLES: [&str; 19] = [
    "events",
    "members",
    "invite_snapshots",
    "community_facts",
    "event_store",
    "steam_member_games",
    "steam_member_links",
    "event_voice_presence",
    "event_voice_sessions",
    "lobby_beacons",
    "member_badges",
    "member_catchup_members",
    "member_levels",
    "member_season_xp",
    "member_voice_seeding_stats",
    "voice_seeding_daily",
    "voice_spark_events",
    "xp_awards",
    "xp_cooldowns",
];

/// Who is opted out, and the receipts.
pub(crate) const CHOICE_TABLES: [&str; 2] = ["privacy_opt_out_audit", "privacy_opt_outs"];

fn valid_identity(guild: &str, member: &str) -> bool {
    crate::is_snowflake(guild)
        && crate::is_snowflake(member)
        && guild.parse::<u64>().is_ok_and(|id| id != 0)
        && member.parse::<u64>().is_ok_and(|id| id != 0)
}

fn valid_actor(actor: &str) -> bool {
    !actor.trim().is_empty() && actor.len() <= 128 && !actor.chars().any(char::is_control)
}

const SUPPRESSED_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2)";
/// Does nothing if the pair is not suppressed. Whatever the clock says, the time is later
/// than before, than every receipt of the pair and than the last position that the bot
/// saved. A rollback import and `repeat-privacy` know a confirmed opt-out by it, and that
/// it was confirmed here and not before the backup.
const CONFIRM_SQL: &str = "UPDATE privacy_opt_outs SET opted_out_at = GREATEST(clock_timestamp(),
         interval '1 microsecond' + GREATEST(opted_out_at,
             (SELECT max(opted_out_at) FROM privacy_opt_out_audit
              WHERE guild_id = $1 AND member_id = $2),
             (SELECT max(updated_at) FROM gateway_sessions)))
     WHERE guild_id = $1 AND member_id = $2";
const RECENT_OPT_OUT_SQL: &str = "SELECT EXISTS(SELECT 1 FROM privacy_opt_out_audit
      WHERE guild_id = $1 AND member_id = $2
      AND opted_out_at > clock_timestamp() - make_interval(mins => $3))";

/// A decision made under the pair lock, not inferred from purged row counts.
#[derive(Debug)]
pub enum OptOutOutcome {
    OptedOut(Vec<TableCount>),
    AlreadyOptedOut,
    Cooldown,
}

/// Purge the member's analytics rows for the guild, install guild-scoped
/// suppression, and write exactly one audit receipt — all in one
/// transaction. Already-suppressed pairs return zero per-table counts, write no
/// receipt and only renew the time of the suppression. Operator calls have no
/// cooldown. Never puts the subject ID, counts or content into the audit actor
/// label: `actor` is
/// operator-supplied attribution (nonempty, at most 128 characters, no
/// control characters, never a secret).
pub async fn opt_out_member(
    db: &CutoverDb,
    guild: &str,
    member: &str,
    actor: &str,
) -> Result<Vec<TableCount>, sqlx::Error> {
    match opt_out(db, guild, member, actor, None).await? {
        OptOutOutcome::OptedOut(counts) => Ok(counts),
        OptOutOutcome::AlreadyOptedOut | OptOutOutcome::Cooldown => Ok(PURGE_TABLES
            .iter()
            .map(|table| TableCount {
                table: (*table).to_owned(),
                rows: 0,
            })
            .collect()),
    }
}

/// Member self-serve: the same atomic opt-out, with the existing receipt
/// cooldown checked after suppression, under the same lock as opt-in.
/// Callers must use the explicit outcome to choose their reply: an empty
/// first purge is not an already-opted-out result.
pub async fn opt_out_member_with_cooldown(
    db: &CutoverDb,
    guild: &str,
    member: &str,
    actor: &str,
    cooldown_minutes: i32,
) -> Result<OptOutOutcome, sqlx::Error> {
    if cooldown_minutes <= 0 {
        return Err(sqlx::Error::InvalidArgument(
            "invalid opt-out cooldown".into(),
        ));
    }
    opt_out(db, guild, member, actor, Some(cooldown_minutes)).await
}

async fn begin_member_change<'a>(
    db: &'a CutoverDb,
    guild: &str,
    member: &str,
) -> Result<Transaction<'a, Postgres>, sqlx::Error> {
    let mut tx = db.pool().begin().await?;
    // Counts taken after the purge lock must see writes that committed while
    // this transaction was waiting for it.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '15s'")
        .execute(&mut *tx)
        .await?;
    lock_member_change(&mut tx, guild, member).await?;
    Ok(tx)
}

/// Order capture with settings changes, including the first settings write.
pub async fn lock_analytics_settings(
    connection: &mut PgConnection,
    guild: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("analytics_settings:{guild}"))
        .execute(connection)
        .await?;
    Ok(())
}

/// What an opt-out deletes, in this order, with the columns of the erasure plan.
pub(crate) fn purge_plan() -> Result<Vec<TablePlan>, sqlx::Error> {
    let mut reviewed = plan().tables;
    let predicates = purge_predicates()?;
    let entries = predicates.into_iter().filter_map(|(table, predicate)| {
        let at = reviewed.iter().position(|entry| entry.table == table)?;
        Some(TablePlan {
            predicate,
            ..reviewed.swap_remove(at)
        })
    });
    Ok(entries.collect())
}

async fn opt_out(
    db: &CutoverDb,
    guild: &str,
    member: &str,
    actor: &str,
    cooldown_minutes: Option<i32>,
) -> Result<OptOutOutcome, sqlx::Error> {
    if !valid_identity(guild, member) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid opt-out identity".into(),
        ));
    }
    if !valid_actor(actor) {
        return Err(sqlx::Error::InvalidArgument("invalid opt-out actor".into()));
    }
    let mut tx = begin_member_change(db, guild, member).await?;
    let mut asked_again = tx.begin().await?;
    if confirm(&mut asked_again, guild, member).await? {
        asked_again.commit().await?;
        tx.commit().await?;
        return Ok(OptOutOutcome::AlreadyOptedOut);
    }
    // Also lets go of `privacy_opt_outs`, which `purge` must not have before its other tables.
    asked_again.rollback().await?;
    if let Some(minutes) = cooldown_minutes {
        let recent: bool = sqlx::query_scalar(RECENT_OPT_OUT_SQL)
            .bind(guild)
            .bind(member)
            .bind(minutes)
            .fetch_one(&mut *tx)
            .await?;
        if recent {
            tx.commit().await?;
            return Ok(OptOutOutcome::Cooldown);
        }
    }
    let counts = purge(&mut tx, guild, member, &purge_predicates()?).await?;
    sqlx::query(
        "INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(guild)
    .bind(member)
    .execute(&mut *tx)
    .await?;
    write_receipt(&mut tx, guild, member, actor).await?;
    tx.commit().await?;
    Ok(OptOutOutcome::OptedOut(counts))
}

/// Each purge table with the reviewed erasure predicate for `(guild, member)`.
fn purge_predicates() -> Result<Vec<(&'static str, String)>, sqlx::Error> {
    let reviewed = plan();
    let mut predicates = Vec::with_capacity(PURGE_TABLES.len());
    for table in PURGE_TABLES {
        let entry = reviewed.tables.iter().find(|entry| entry.table == table);
        let Some(entry) = entry else {
            return Err(sqlx::Error::InvalidArgument(
                "opt-out purge table missing from erasure plan".into(),
            ));
        };
        let predicate = match table {
            "event_store" => format!("({}) AND event_type <> '{CAPTURE_AUDIT}'", entry.predicate),
            // The bot needs an open row to close its Discord card, then deletes it.
            "lobby_beacons" => format!("({}) AND status = 'closed'", entry.predicate),
            _ => entry.predicate.clone(),
        };
        predicates.push((table, predicate));
    }
    Ok(predicates)
}

/// Keep new rows out of these tables until the transaction ends, `last` after the others.
///
/// Whatever deletes a member's rows takes its tables in the order of their names, and a bot
/// saves its position in `gateway_sessions` after the rows that go with it. While everybody
/// keeps to that order, no two can wait for each other. So hold no other table before this.
pub(crate) async fn lock_tables<'a>(
    conn: &mut PgConnection,
    tables: impl IntoIterator<Item = &'a str>,
    last: &[&'a str],
) -> Result<(), sqlx::Error> {
    let mut tables: Vec<&str> = tables
        .into_iter()
        .filter(|table| !last.contains(table))
        .collect();
    tables.sort_unstable();
    tables.dedup();
    tables.extend(last);
    let lock = format!(
        "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
        tables.join(", ")
    );
    sqlx::query(sqlx::AssertSqlSafe(lock)).execute(conn).await?;
    Ok(())
}

/// Delete what an opt-out deletes, under the locks that keep new rows out.
async fn purge(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    member: &str,
    predicates: &[(&str, String)],
) -> Result<Vec<TableCount>, sqlx::Error> {
    lock_tables(tx, PURGE_TABLES.into_iter().chain(CHOICE_TABLES), &[]).await?;
    let mut counts = Vec::with_capacity(predicates.len());
    for (table, predicate) in predicates {
        let sql = format!("SELECT count(*) FROM {table} WHERE {predicate}");
        let rows = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
            .bind(guild)
            .bind(member)
            .fetch_one(&mut **tx)
            .await?;
        counts.push(TableCount {
            table: (*table).to_owned(),
            rows,
        });
    }
    for ((table, predicate), count) in predicates.iter().zip(&counts) {
        let sql = format!("DELETE FROM {table} WHERE {predicate}");
        let deleted = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(guild)
            .bind(member)
            .execute(&mut **tx)
            .await?
            .rows_affected();
        if deleted != count.rows as u64 {
            return Err(sqlx::Error::InvalidArgument(
                "opt-out count mismatch".into(),
            ));
        }
    }
    Ok(counts)
}

async fn write_receipt(
    tx: &mut Transaction<'_, Postgres>,
    guild: &str,
    member: &str,
    actor: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO privacy_opt_out_audit (guild_id, member_id, actor, opted_out_at)
         VALUES ($1, $2, $3, clock_timestamp())",
    )
    .bind(guild)
    .bind(member)
    .bind(actor)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Remove the guild-scoped suppression row (opt-back-in). Returns true when
/// a row was removed; afterwards the pair persists exactly as before the
/// opt-out. Re-enabling writes no purge receipt: the receipt table records
/// purges, one row per purge, and a re-enable purges nothing.
pub async fn opt_back_in(db: &CutoverDb, guild: &str, member: &str) -> Result<bool, sqlx::Error> {
    if !valid_identity(guild, member) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid opt-out identity".into(),
        ));
    }
    let mut tx = begin_member_change(db, guild, member).await?;
    let removed =
        sqlx::query("DELETE FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2")
            .bind(guild)
            .bind(member)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    tx.commit().await?;
    Ok(removed == 1)
}

/// Whether the member currently suppresses analytics persistence for the
/// guild (a `privacy_opt_outs` row exists for the pair). Read-only: the
/// `/privacy status` self-serve reply uses this, never the raw table.
pub async fn is_opted_out(db: &CutoverDb, guild: &str, member: &str) -> Result<bool, sqlx::Error> {
    if !valid_identity(guild, member) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid opt-out identity".into(),
        ));
    }
    let exists: bool = sqlx::query_scalar(SUPPRESSED_SQL)
        .bind(guild)
        .bind(member)
        .fetch_one(db.pool())
        .await?;
    Ok(exists)
}

/// Renew the opt-out of a suppressed pair. Returns false, with nothing written, when
/// the pair is not suppressed. For a request that cannot start an opt-out by itself.
pub async fn confirm_opt_out(
    db: &CutoverDb,
    guild: &str,
    member: &str,
) -> Result<bool, sqlx::Error> {
    if !valid_identity(guild, member) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid opt-out identity".into(),
        ));
    }
    let mut tx = begin_member_change(db, guild, member).await?;
    let suppressed = confirm(&mut tx, guild, member).await?;
    tx.commit().await?;
    Ok(suppressed)
}

/// The caller holds the pair lock.
async fn confirm(conn: &mut PgConnection, guild: &str, member: &str) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(CONFIRM_SQL)
        .bind(guild)
        .bind(member)
        .execute(conn)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// The guild's analytics switches as `(presence, activity, voice)`. A guild
/// with no settings row has every category enabled: defaults match the
/// behavior from before the toggles existed.
pub async fn analytics_settings(
    db: &CutoverDb,
    guild: &str,
) -> Result<(bool, bool, bool), sqlx::Error> {
    if !crate::is_snowflake(guild) || guild.parse::<u64>().is_ok_and(|id| id == 0) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid analytics settings identity".into(),
        ));
    }
    let row: Option<(bool, bool, bool)> = sqlx::query_as(
        "SELECT presence_enabled, activity_enabled, voice_enabled
         FROM guild_analytics_settings WHERE guild_id = $1",
    )
    .bind(guild)
    .fetch_optional(db.pool())
    .await?;
    Ok(row.unwrap_or((true, true, true)))
}

/// Replace the guild's analytics switches atomically. Each category is
/// independent: disabling presence never touches activity or voice.
pub async fn set_analytics_settings(
    db: &CutoverDb,
    guild: &str,
    presence: bool,
    activity: bool,
    voice: bool,
) -> Result<(), sqlx::Error> {
    if !crate::is_snowflake(guild) || guild.parse::<u64>().is_ok_and(|id| id == 0) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid analytics settings identity".into(),
        ));
    }
    let mut tx = db.pool().begin().await?;
    lock_analytics_settings(&mut tx, guild).await?;
    sqlx::query(
        "INSERT INTO guild_analytics_settings (guild_id, presence_enabled, activity_enabled, voice_enabled, updated_at)
         VALUES ($1, $2, $3, $4, clock_timestamp())
         ON CONFLICT (guild_id) DO UPDATE SET
           presence_enabled = EXCLUDED.presence_enabled,
           activity_enabled = EXCLUDED.activity_enabled,
           voice_enabled = EXCLUDED.voice_enabled,
           updated_at = clock_timestamp()",
    )
    .bind(guild)
    .bind(presence)
    .bind(activity)
    .bind(voice)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_cooldown_refuses_before_connecting() {
        let db = CutoverDb::from_pool(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy_with(sqlx::postgres::PgConnectOptions::new()),
        );
        for minutes in [0, -1] {
            let result = opt_out_member_with_cooldown(
                &db,
                "1545644954272137297",
                "123456789012345678",
                "member:self-serve",
                minutes,
            )
            .await;
            assert!(matches!(result, Err(sqlx::Error::InvalidArgument(_))));
        }
        db.close().await;
    }

    #[test]
    fn identities_and_actors_validate_like_erasure() {
        assert!(valid_identity("1545644954272137297", "123456789012345678"));
        for (guild, member) in [
            ("", "123456789012345678"),
            ("1545644954272137297", ""),
            ("not-a-snowflake", "123456789012345678"),
            ("0", "123456789012345678"),
            ("1545644954272137297", "0"),
        ] {
            assert!(!valid_identity(guild, member), "{guild}/{member}");
        }
        assert!(valid_actor("operator:moderation-review"));
        for actor in ["", "   ", "has\ncontrol", &"x".repeat(129)] {
            assert!(!valid_actor(actor), "{actor:?}");
        }
    }
}
