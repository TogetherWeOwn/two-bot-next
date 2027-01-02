//! Guild-scoped erasure plan shared by the CLI and schema coverage tests.
//!
//! The embedded plan is reviewed code, never operator input. Count and delete
//! use the same predicate; a row matching several identity columns counts once.
//!
//! One row is deliberately never selected: a `moderation_idempotency` request
//! an operator reconciled and released (`done` / `operator_released`). Its
//! Discord effect was never proven, so that row is the replay fence that stops a
//! delayed delivery of the same key from claiming afresh and repeating the
//! mutation. It retains guild/key scope, action, terminal state/outcome, generic
//! result, timestamps and fixed non-identity `claim_token` / `request_hash`
//! markers. The caller-supplied key may itself be a member snowflake; that
//! identity-bearing exception remains because changing it would let a delayed
//! delivery claim afresh. The linked `moderation_audit` row, including matching
//! key and free-text reason, remains covered by the erasure manifest.
//!
//! A temporary ban that is still to end keeps its saved unban and its ban row, because
//! only they lift it. The staff's reason goes, and the retention run deletes both rows
//! once the unban is settled. A restore leaves an unban that only staff can carry out
//! (`quarantined`). Such a one stays until the ban was to end.

use serde::Deserialize;
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Transaction};
use two_bot_core::member_moderation::ERASED_UNBAN_REASON;

pub(crate) const SCHEMA_GAP_REFUSAL: &str = "erasure schema coverage incomplete";
pub(crate) const REPLAY_GUARD_REFUSAL: &str = "unresolved erasure replay guard";
const HISTORY_GAP: &str = "uncovered identity: backfill_history_messages.author_id";

const HISTORY_RELATION: &str = "
    SELECT h.oid::bigint,
           l.oid IS NOT NULL OR counts.oid IS NOT NULL,
           COALESCE(
               pg_catalog.current_schema() = 'public'
               AND h.relkind = 'r' AND h.relpersistence = 'p'
               AND h.relam = (SELECT oid FROM pg_catalog.pg_am WHERE amname = 'heap')
               AND h.relowner = n.nspowner AND h.relowner = l.relowner
               AND l.relkind = 'r' AND l.relpersistence = 'p'
               AND NOT h.relrowsecurity AND NOT h.relforcerowsecurity
               AND pg_catalog.has_schema_privilege(n.oid, 'USAGE')
               AND pg_catalog.has_table_privilege(h.oid, 'SELECT')
               AND NOT EXISTS (SELECT FROM pg_catalog.pg_inherits
                               WHERE inhparent = h.oid OR inhrelid = h.oid)
               AND ARRAY(SELECT CASE
                       WHEN a.attnotnull AND NOT a.attisdropped AND NOT a.atthasdef
                       AND a.atttypid = CASE WHEN a.attnum = 4
                           THEN 'pg_catalog.timestamptz'::pg_catalog.regtype
                           ELSE 'pg_catalog.text'::pg_catalog.regtype END
                       THEN a.attname::text END
                   FROM pg_catalog.pg_attribute a
                   WHERE a.attrelid = h.oid AND a.attnum > 0 ORDER BY a.attnum)
                   = ARRAY['message_id', 'channel_id', 'author_id', 'sent_at']
               AND EXISTS (SELECT FROM pg_catalog.pg_constraint
                           WHERE conrelid = h.oid AND contype = 'p'
                             AND conkey = ARRAY[1::smallint]),
               false)
    FROM pg_catalog.pg_namespace n
    LEFT JOIN pg_catalog.pg_class h
      ON h.relnamespace = n.oid AND h.relname = 'backfill_history_messages'
    LEFT JOIN pg_catalog.pg_class l
      ON l.relnamespace = n.oid AND l.relname = '_two_bot_migrations'
    LEFT JOIN pg_catalog.pg_class counts
      ON counts.relnamespace = n.oid AND counts.relname = 'backfill_history_counts'
    WHERE n.nspname = 'public'";

#[derive(Debug, Deserialize)]
pub struct ErasurePlan {
    pub tables: Vec<TablePlan>,
    pub allowlist: Vec<ColumnException>,
}

#[derive(Debug, Deserialize)]
pub struct TablePlan {
    pub table: String,
    pub columns: Vec<String>,
    /// Constant SQL with $1 = guild, $2 = member. Includes indirect scope for
    /// child tables that have no guild_id of their own.
    pub predicate: String,
}

#[derive(Debug, Deserialize)]
pub struct ColumnException {
    pub table: String,
    pub column: String,
    pub reason: String,
}

#[must_use]
pub fn plan() -> ErasurePlan {
    serde_json::from_str(include_str!("member_erasure_plan.json"))
        .expect("embedded erasure plan must be valid JSON")
}

#[derive(Debug, Clone, Copy)]
pub enum ErasureMode<'a> {
    DryRun,
    Execute { actor: &'a str },
}

#[derive(Debug, PartialEq, Eq)]
pub struct TableCount {
    pub table: String,
    pub rows: i64,
}

/// Naming tripwire for identity columns, including legacy aliases. Semantic
/// review is still needed for arbitrary new names or identities inside JSON.
#[must_use]
pub fn is_identity_column(column: &str) -> bool {
    column == "user_id"
        || column.ends_with("_user_id")
        || column == "member_id"
        || column.ends_with("_member_id")
        || column.ends_with("_by")
        || column.ends_with("_author_id")
        || column.ends_with("_creator_id")
        || matches!(
            column,
            "actor"
                | "actor_id"
                | "author_id"
                | "owner_id"
                | "creator_id"
                | "inviter_id"
                | "moderator_id"
                | "target_id"
                | "subject_id"
                | "claimant_id"
                | "assignee_id"
                | "opener_id"
                | "requester_id"
                | "holder_id"
                | "starter_id"
                | "joiner_id"
                | "pair_low_id"
                | "pair_high_id"
        )
}

/// Check the actual migrated schema, not migration-text grep. Also refuse a
/// stale plan/exception (renamed or missing columns) before any deletion.
pub async fn schema_gaps(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    // information_schema.columns hides ungranted columns from the gateway.
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, a.attname::text
         FROM pg_catalog.pg_attribute a
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
           AND a.attnum > 0 AND NOT a.attisdropped
         ORDER BY c.relname, a.attnum",
    )
    .fetch_all(conn)
    .await?;
    let plan = plan();
    let mut gaps = Vec::new();
    for (table, column) in &columns {
        if is_identity_column(column)
            && !plan
                .tables
                .iter()
                .any(|entry| entry.table == *table && entry.columns.contains(column))
            && !plan.allowlist.iter().any(|entry| {
                entry.table == *table && entry.column == *column && !entry.reason.trim().is_empty()
            })
        {
            gaps.push(format!("uncovered identity: {table}.{column}"));
        }
    }
    for entry in &plan.tables {
        for column in &entry.columns {
            if !columns.contains(&(entry.table.clone(), column.clone())) {
                gaps.push(format!("stale plan: {}.{column}", entry.table));
            }
        }
    }
    for entry in &plan.allowlist {
        if entry.reason.trim().is_empty()
            || !columns.contains(&(entry.table.clone(), entry.column.clone()))
        {
            gaps.push(format!(
                "stale/undocumented exception: {}.{}",
                entry.table, entry.column
            ));
        }
    }
    Ok(gaps)
}

/// Runtime coverage may discharge only the exact 0409 gap. The inspection
/// API above still reports it because the retired table has no guild
/// attribution. Only a proven empty table can satisfy runtime coverage.
/// Recent history belongs in the guild-scoped event_store plan. History
/// beyond its 30-day window may persist only as anonymous daily/channel counts.
pub(crate) async fn privacy_coverage_gaps(
    tx: &mut Transaction<'_, Postgres>,
    dry_run: bool,
) -> Result<Vec<String>, sqlx::Error> {
    let mut gaps = schema_gaps(tx).await?;
    if !gaps.is_empty() && gaps != [HISTORY_GAP] {
        return Ok(gaps);
    }
    // Releasing this savepoint on execute keeps its locks until outer commit.
    // A refused lock or read must not abort independent retention expiry.
    let mut probe = tx.begin().await?;
    let covered = prove_empty_history(&mut probe, dry_run, !gaps.is_empty()).await;
    match covered {
        Ok(true) if !dry_run => probe.commit().await?,
        _ => probe.rollback().await?,
    }
    match covered {
        Ok(true) => gaps.clear(),
        Ok(false) | Err(sqlx::Error::Database(_)) => {
            if gaps.is_empty() {
                gaps.push(HISTORY_GAP.to_owned());
            }
        }
        Err(error) => return Err(error),
    }
    Ok(gaps)
}

async fn prove_empty_history(
    conn: &mut PgConnection,
    dry_run: bool,
    gap_found: bool,
) -> Result<bool, sqlx::Error> {
    let relation = sqlx::query_as::<_, (Option<i64>, bool, bool)>(HISTORY_RELATION)
        .fetch_optional(&mut *conn)
        .await?;
    let Some((Some(oid), _, true)) = relation else {
        return Ok(!gap_found && relation == Some((None, false, false)));
    };
    let (lock, mode) = if dry_run {
        sqlx::query("SET LOCAL row_security = off")
            .execute(&mut *conn)
            .await?;
        (
            "LOCK TABLE ONLY public.backfill_history_messages IN ACCESS SHARE MODE NOWAIT",
            "AccessShareLock",
        )
    } else {
        // The coverage scan can already have taken a snapshot. READ COMMITTED
        // gives the post-lock reads a fresh one, including writes committed
        // before SHARE was acquired. Refuse fixed-snapshot isolation.
        let fresh: bool = sqlx::query_scalar(
            "SELECT pg_catalog.current_setting('transaction_isolation') = 'read committed'",
        )
        .fetch_one(&mut *conn)
        .await?;
        if !fresh {
            return Ok(false);
        }
        (
            "LOCK TABLE ONLY public.backfill_history_messages IN SHARE MODE",
            "ShareLock",
        )
    };
    sqlx::query(lock).execute(&mut *conn).await?;
    let locked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_catalog.pg_locks
         WHERE locktype = 'relation' AND pid = pg_catalog.pg_backend_pid()
           AND relation::bigint = $1 AND mode = $2 AND granted)",
    )
    .bind(oid)
    .bind(mode)
    .fetch_one(&mut *conn)
    .await?;
    let current = sqlx::query_as::<_, (Option<i64>, bool, bool)>(HISTORY_RELATION)
        .fetch_optional(&mut *conn)
        .await?;
    if !locked || current != relation {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT NOT EXISTS (SELECT FROM ONLY public.backfill_history_messages)")
        .fetch_one(conn)
        .await
}

/// A draw reads the entries first and saves the winners up to five minutes later.
/// Replace its claim so it cannot save those winners. Keep an expired claim
/// even past the deadline to block queued clicks and staff changes until the
/// next tick draws from the remaining entries.
/// Call this before the member's entries are deleted.
pub(crate) async fn restart_giveaway_draws(
    conn: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE giveaways
            SET claim_token = 'restart', claimed_at = LEAST(claimed_at, now() - interval '10 minutes')
          WHERE guild_id = $1 AND status IN ('open', 'paused') AND claim_token IS NOT NULL
            AND id IN (SELECT giveaway_id FROM giveaway_entries
                        WHERE guild_id = $1 AND user_id = $2)",
    )
    .bind(guild)
    .bind(member)
    .execute(conn)
    .await?;
    Ok(())
}

/// Guard fences shared by the per-member probe below and the guild-wide
/// probe used by the guild-purge path. Every table here is guild-keyed, so
/// the guild-wide probe scopes on `guild_id` alone.
const REPLAY_GUARDS: &[(&str, &str)] = &[
    ("internal_idempotency", "state <> 'completed'"),
    ("moderation_idempotency", "state <> 'done'"),
    (
        "self_role_audit",
        "outcome NOT IN ('assigned', 'removed', 'switched', 'already_held', 'already_absent', 'rejected') OR unresolved_added_role_ids::jsonb <> '[]'::jsonb OR unresolved_removed_role_ids::jsonb <> '[]'::jsonb",
    ),
    (
        "self_role_panel_claims",
        "processing_expires_at > clock_timestamp()",
    ),
    ("automod_delivery_claims", "result_json IS NULL"),
    ("containment_incidents", "state IN ('containing', 'uncertain')"),
    // The reservation holds admission capacity and may be the only durable
    // witness for compensating a Discord channel create after a restart.
    ("voice_create_reservations", "settled_at IS NULL"),
];

/// The plan's predicate of one table.
fn predicate(table: &str) -> String {
    let entry = plan().tables.into_iter().find(|entry| entry.table == table);
    entry.expect("table must be in the erasure plan").predicate
}

/// Clear what staff wrote in the saved unbans that the plan just kept. This also marks
/// them for [`release_kept_unbans`], with the time of the deletion.
pub(crate) async fn mark_kept_unbans(
    conn: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE moderation_scheduled_unbans SET reason = $3, created_at = now()
          WHERE guild_id = $1 AND user_id = $2",
    )
    .bind(guild)
    .bind(member)
    .bind(ERASED_UNBAN_REASON)
    .execute(conn)
    .await?;
    Ok(())
}

/// Delete what deletions kept for unbans that nobody waits for any more, and what the
/// bot recorded about these unbans since. Every retention run looks again, so a stop
/// between the unban and this step only delays it.
pub(crate) async fn release_kept_unbans(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    let members: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT guild_id, user_id FROM moderation_scheduled_unbans WHERE reason = $1",
    )
    .bind(ERASED_UNBAN_REASON)
    .fetch_all(&mut *conn)
    .await?;
    let settled = format!(
        "FROM moderation_scheduled_unbans AS kept WHERE ({}) AND reason = $3",
        predicate("moderation_scheduled_unbans")
    );
    for (guild, member) in &members {
        for sql in [
            // Also a ban that was being sent when the deletion ran.
            format!(
                "DELETE FROM moderation_member_bans WHERE ({}) AND EXISTS (SELECT 1 {settled}
                     AND (kept.request_id = moderation_member_bans.request_id
                          OR kept.created_at >= moderation_member_bans.created_at))",
                predicate("moderation_member_bans")
            ),
            format!(
                "DELETE FROM moderation_audit WHERE guild_id = $1 AND target_id = $2 AND request_id IN (
                     SELECT request_id || ':unban' {settled}
                     UNION ALL SELECT request_id || ':unban-failed' {settled})"
            ),
            format!("DELETE {settled}"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(guild)
                .bind(member)
                .bind(ERASED_UNBAN_REASON)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// Whether another ban of a member whose temporary ban the plan keeps is just being
/// sent. Its answer can still bring staff's words into the audit. In a server that
/// waits for its purge nobody can answer, and the purge waits for the deletion.
async fn ban_is_being_sent(
    conn: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM moderation_member_bans
                         WHERE guild_id = $1 AND user_id = $2 AND state = 'prepared' AND NOT ({}))
            AND NOT EXISTS (SELECT 1 FROM retention_guild_purge_queue WHERE guild_id = $1)",
        predicate("moderation_member_bans")
    )))
    .bind(guild)
    .bind(member)
    .fetch_one(conn)
    .await
}

/// How many rows of this member an erasure keeps until their temporary ban ended.
pub async fn kept_for_unban(pool: &PgPool, guild: &str, member: &str) -> Result<i64, sqlx::Error> {
    let kept = |table| {
        let erased = predicate(table);
        format!("(SELECT count(*) FROM {table} WHERE guild_id = $1 AND user_id = $2 AND NOT ({erased}))")
    };
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {} + {}",
        kept("moderation_scheduled_unbans"),
        kept("moderation_member_bans")
    )))
    .bind(guild)
    .bind(member)
    .fetch_one(pool)
    .await
}

/// Matches a `self_role_audit` row that was only enqueued in the reaction
/// queue and never claimed or initialized. Used only by offline restore replay
/// (`repeat-privacy`), where no gateway holds an in-memory `ReactionQueue`
/// that could re-insert the row after deletion.
const WAITING_REACTION_PREDICATE: &str = "
    event_id LIKE 'reaction:gateway:%'
    AND source = 'reaction'
    AND outcome = 'processing'
    AND NOT intent_initialized
    AND NOT exchange_pending
    AND NOT compensating
    AND claim_generation = 0
    AND claim_token IS NULL
    AND added_role_ids = '[]'
    AND removed_role_ids = '[]'
    AND attempted_added_role_ids = '[]'
    AND attempted_removed_role_ids = '[]'
    AND compensated_added_role_ids = '[]'
    AND compensated_removed_role_ids = '[]'
    AND unresolved_added_role_ids = '[]'
    AND unresolved_removed_role_ids = '[]'
    AND desired_role_ids = '[]'
    AND pre_mutation_role_ids = '[]'
    AND (code IS NULL OR code = 'queued_exclusive')
    AND (reason IS NULL OR reason = 'dry_run')
    AND NOT repair_complete
    AND repair_expires_at IS NULL
    AND NOT EXISTS (
        SELECT 1 FROM self_role_exchanges e
        WHERE e.event_id = self_role_audit.event_id
    )
    AND NOT EXISTS (
        SELECT 1 FROM self_role_exchange_baselines b
        WHERE b.event_id = self_role_audit.event_id
          AND (b.legacy_pending
               OR b.unresolved_added_role_ids <> '[]'
               OR b.unresolved_removed_role_ids <> '[]')
    )
    AND NOT EXISTS (
        SELECT 1 FROM self_role_panel_claims p
        WHERE p.guild_id = self_role_audit.guild_id
          AND p.member_id = self_role_audit.member_id
          AND p.panel_id = self_role_audit.panel_id
          AND p.latest_event_id = self_role_audit.event_id
    )";

/// Shared unresolved replay-guard probe used by both `erase_member` and the
/// retention user-deletion path. Returns true when any guard fence is
/// unresolved for (guild, member): in-flight idempotency intents, unsettled
/// self-role effects/leases, unsettled automod or voice-create claims, active
/// containment, or a ban being sent to a member whose temporary ban is kept.
/// Callers must refuse deletion while this returns true, leaving rows untouched.
pub async fn has_unresolved_guards(
    conn: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<bool, sqlx::Error> {
    has_unresolved_guards_inner(conn, guild, member, false).await
}

async fn has_unresolved_guards_inner(
    conn: &mut PgConnection,
    guild: &str,
    member: &str,
    allow_waiting_reactions: bool,
) -> Result<bool, sqlx::Error> {
    let plan = plan();
    for &(table, unresolved_predicate) in REPLAY_GUARDS {
        let entry = plan
            .tables
            .iter()
            .find(|entry| entry.table == table)
            .expect("replay guards must be in the erasure plan");
        let sql = if allow_waiting_reactions && table == "self_role_audit" {
            format!(
                "SELECT EXISTS (SELECT 1 FROM {table} WHERE ({}) AND ({unresolved_predicate}) AND NOT COALESCE(({WAITING_REACTION_PREDICATE}), FALSE))",
                entry.predicate
            )
        } else {
            format!(
                "SELECT EXISTS (SELECT 1 FROM {table} WHERE ({}) AND ({unresolved_predicate}))",
                entry.predicate
            )
        };
        let unresolved = sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(sql))
            .bind(guild)
            .bind(member)
            .fetch_one(&mut *conn)
            .await?;
        if unresolved {
            return Ok(true);
        }
    }
    ban_is_being_sent(conn, guild, member).await
}

/// Take the member out of every draw that the plan keeps. The plan deletes only
/// the draws of giveaways they created. Any other draw also decides what the
/// remaining winners get, and whether the bot can still announce it. Zeros of the
/// same length take the place of a winner's ID, because a long list is split by
/// length, and a part of it can be posted already. `0` stands for the replaced
/// winner of a reroll. No Discord ID starts with a zero.
pub(crate) async fn redact_giveaway_draws(
    conn: &mut PgConnection,
    guild: &str,
    member: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE giveaway_draws
            SET winner_ids = replace(winner_ids::text, to_json($2::text)::text,
                                     to_json(repeat('0', length($2::text)))::text)::jsonb,
                reroll_kind = CASE WHEN reroll_kind = 'single:' || $2 THEN 'single:0'
                                   ELSE reroll_kind END
          WHERE guild_id = $1 AND (winner_ids ? $2 OR reroll_kind = 'single:' || $2)",
    )
    .bind(guild)
    .bind(member)
    .execute(conn)
    .await?;
    Ok(())
}

/// Guild-wide unresolved replay-guard probe for the guild-purge path.
/// Returns true when any guard fence is unresolved anywhere in the guild
/// (any member): in-flight idempotency intents, unsettled self-role
/// effects/leases, unsettled automod or voice-create claims, or active containment. The purge
/// path must leave a guarded guild queued with rows untouched until the
/// guards settle: wiping an in-flight intent row could let a still-pending
/// request complete and double-apply on gateway retry, or release an active
/// containment block.
pub async fn has_unresolved_guild_guards(
    conn: &mut PgConnection,
    guild: &str,
) -> Result<bool, sqlx::Error> {
    let plan = plan();
    for &(table, unresolved_predicate) in REPLAY_GUARDS {
        plan.tables
            .iter()
            .find(|entry| entry.table == table)
            .expect("replay guards must be in the erasure plan");
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM {table} WHERE guild_id = $1 AND ({unresolved_predicate}))"
        );
        let unresolved = sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(sql))
            .bind(guild)
            .fetch_one(&mut *conn)
            .await?;
        if unresolved {
            return Ok(true);
        }
    }
    Ok(false)
}

fn record_lock(guild: &str) -> String {
    format!("member_erasure:{guild}")
}

/// Let no [`erase_member`] run in this server until the transaction ends. Waits for one that
/// does.
pub(crate) async fn hold_off(tx: &mut PgConnection, guild: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(record_lock(guild))
        .execute(tx)
        .await?;
    Ok(())
}

/// Execute takes bounded locks before counting so concurrent inserts/updates
/// cannot slip between count and delete. Child tables precede parents in the
/// plan; execute rejects any count mismatch and rolls back, including audit.
/// Dry run is one read-only snapshot and emits no audit row.
pub async fn erase_member(
    pool: &PgPool,
    guild: &str,
    member: &str,
    mode: ErasureMode<'_>,
) -> Result<Vec<TableCount>, sqlx::Error> {
    erase_member_inner(pool, guild, member, mode, false).await
}

/// Offline restore replay (`repeat-privacy`) only: like [`erase_member`],
/// except an unclaimed, uninitialized waiting role reaction with no effects,
/// exchanges, pending baseline, or panel claim reference does not block erasure.
pub(crate) async fn erase_restored_member(
    pool: &PgPool,
    guild: &str,
    member: &str,
    mode: ErasureMode<'_>,
) -> Result<Vec<TableCount>, sqlx::Error> {
    erase_member_inner(pool, guild, member, mode, true).await
}

async fn erase_member_inner(
    pool: &PgPool,
    guild: &str,
    member: &str,
    mode: ErasureMode<'_>,
    allow_waiting_reactions: bool,
) -> Result<Vec<TableCount>, sqlx::Error> {
    if !crate::is_snowflake(guild)
        || !crate::is_snowflake(member)
        || guild.parse::<u64>().map_or(true, |id| id == 0)
        || member.parse::<u64>().map_or(true, |id| id == 0)
    {
        return Err(sqlx::Error::InvalidArgument(
            "invalid erasure identity".into(),
        ));
    }
    if let ErasureMode::Execute { actor } = mode {
        if actor.trim().is_empty() || actor.len() > 128 || actor.chars().any(char::is_control) {
            return Err(sqlx::Error::InvalidArgument("invalid erasure actor".into()));
        }
    }
    let mut tx = pool.begin().await?;
    if matches!(mode, ErasureMode::DryRun) {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '15s'")
        .execute(&mut *tx)
        .await?;
    let plan = plan();
    if matches!(mode, ErasureMode::Execute { .. }) {
        // Before the tables, so that a bot can still finish what it holds this for.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(record_lock(guild))
            .execute(&mut *tx)
            .await?;
        let mut tables: Vec<&str> = plan
            .tables
            .iter()
            .map(|entry| entry.table.as_str())
            .collect();
        tables.push("member_erasure_audit");
        tables.extend(crate::music_member::LOCK_TABLES);
        if allow_waiting_reactions {
            tables.push("self_role_exchange_baselines");
        }
        tables.sort_unstable();
        tables.dedup();
        let lock = format!(
            "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
            tables.join(", ")
        );
        sqlx::query(sqlx::AssertSqlSafe(lock))
            .execute(&mut *tx)
            .await?;
    }
    if !privacy_coverage_gaps(&mut tx, matches!(mode, ErasureMode::DryRun))
        .await?
        .is_empty()
    {
        return Err(sqlx::Error::InvalidArgument(SCHEMA_GAP_REFUSAL.into()));
    }
    let mut counts = Vec::new();
    for entry in &plan.tables {
        let sql = format!(
            "SELECT count(*) FROM {} WHERE {}",
            entry.table, entry.predicate
        );
        let rows = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
            .bind(guild)
            .bind(member)
            .fetch_one(&mut *tx)
            .await?;
        counts.push(TableCount {
            table: entry.table.clone(),
            rows,
        });
    }
    if let ErasureMode::Execute { actor } = mode {
        if has_unresolved_guards_inner(&mut tx, guild, member, allow_waiting_reactions).await? {
            return Err(sqlx::Error::InvalidArgument(REPLAY_GUARD_REFUSAL.into()));
        }
        restart_giveaway_draws(&mut tx, guild, member).await?;
        for (entry, count) in plan.tables.iter().zip(&counts) {
            let sql = format!("DELETE FROM {} WHERE {}", entry.table, entry.predicate);
            let deleted = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(guild)
                .bind(member)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if deleted != count.rows as u64 {
                return Err(sqlx::Error::InvalidArgument(
                    "erasure count mismatch".into(),
                ));
            }
        }
        redact_giveaway_draws(&mut tx, guild, member).await?;
        // Discord sends a resumed session what the bot missed, also events about
        // this member from before now. So the checkpoint is no longer trusted.
        sqlx::query("UPDATE gateway_sessions SET verified_checkpoint = NULL WHERE guild_id = $1")
            .bind(guild)
            .execute(&mut *tx)
            .await?;
        crate::privacy::steam_import::fence_erased_link(&mut tx, guild, member).await?;
        crate::music_member::fence_erased_member(&mut tx, guild, member).await?;
        mark_kept_unbans(&mut tx, guild, member).await?;
        sqlx::query(
            "INSERT INTO member_erasure_audit (actor, erased_at) VALUES ($1, clock_timestamp())",
        )
        .bind(actor)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if matches!(mode, ErasureMode::Execute { .. }) {
        // PostgreSQL keeps the number of the writing transaction in each row, so the
        // checkpoint would show which server the receipt belongs to. Another write
        // replaces it. The erasure stands without this, and the next start writes too.
        let _ = sqlx::query(
            "UPDATE gateway_sessions SET verified_checkpoint = NULL
             WHERE guild_id = $1 AND verified_checkpoint IS NULL",
        )
        .bind(guild)
        .execute(pool)
        .await;
    }
    Ok(counts)
}
