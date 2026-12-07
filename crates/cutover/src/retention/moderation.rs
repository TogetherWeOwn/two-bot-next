use sqlx::PgPool;
use time::OffsetDateTime;

use super::windows::{utc_month_bound, V12Cutover, SAFETY_MONTHS};
use super::RetentionMode;

const BATCH_PER_TABLE: u32 = 500;

struct SafetyExpiry {
    table: &'static str,
    /// Age of the record: the later of creation and completion or resolution.
    time: &'static str,
    /// True when every timestamp the age and `settled` read can be cast. A row
    /// failing it is counted and skipped instead of aborting the sweep.
    valid: &'static str,
    settled: &'static str,
}

/// Rows removed (or, in dry run, selected) and rows skipped for a timestamp
/// that cannot be parsed. Skipped rows are retained until repaired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModerationSweep {
    pub expired: u64,
    pub unparsable: u64,
}

// These are historical records. An unresolved sanction, incident, or
// scheduled unban still owns an active enforcement/recovery fence.
const EXPIRIES: &[SafetyExpiry] = &[
    SafetyExpiry {
        table: "join_risk_flags", time: "joined_at::timestamptz",
        valid: "pg_input_is_valid(joined_at, 'timestamptz')", settled: "TRUE",
    },
    SafetyExpiry {
        table: "containment_incidents",
        time: "GREATEST(started_at::timestamptz, completed_at::timestamptz)",
        valid: "pg_input_is_valid(started_at, 'timestamptz')
            AND (completed_at IS NULL OR pg_input_is_valid(completed_at, 'timestamptz'))
            AND (cooldown_until IS NULL OR pg_input_is_valid(cooldown_until, 'timestamptz'))",
        settled: "state NOT IN ('containing', 'uncertain')
            AND (cooldown_until IS NULL OR cooldown_until::timestamptz <= now())",
    },
    SafetyExpiry {
        table: "containment_events", time: "occurred_at::timestamptz",
        valid: "pg_input_is_valid(occurred_at, 'timestamptz')",
        settled: "NOT EXISTS (SELECT 1 FROM containment_incidents
            WHERE trigger_audit_entry_id = r.audit_entry_id)",
    },
    SafetyExpiry {
        table: "moderation_audit", time: "created_at", valid: "TRUE",
        settled: "NOT EXISTS (SELECT 1 FROM moderation_idempotency AS claim
            WHERE claim.guild_id = r.guild_id AND claim.idempotency_key = r.idempotency_key
              AND claim.state <> 'done')",
    },
    SafetyExpiry { table: "moderation_warnings", time: "created_at", valid: "TRUE", settled: "TRUE" },
    SafetyExpiry {
        table: "moderation_scheduled_unbans", time: "GREATEST(created_at, completed_at)",
        valid: "TRUE",
        settled: "state IN ('done', 'cancelled', 'superseded') AND NOT dispatch_uncertain",
    },
    SafetyExpiry {
        table: "moderation_member_bans", time: "created_at", valid: "TRUE",
        settled: "state IN ('accepted', 'rejected')
            AND NOT EXISTS (SELECT 1 FROM moderation_scheduled_unbans AS job
                WHERE job.guild_id = r.guild_id AND job.user_id = r.user_id
                  AND (job.state NOT IN ('done', 'cancelled', 'superseded') OR job.dispatch_uncertain))
            AND NOT EXISTS (SELECT 1 FROM moderation_member_bans AS intent
                WHERE intent.guild_id = r.guild_id AND intent.user_id = r.user_id AND intent.state = 'prepared')",
    },
    SafetyExpiry {
        table: "automod_delivery_claims", time: "claimed_at", valid: "TRUE",
        settled: "result_json IS NOT NULL",
    },
    SafetyExpiry {
        table: "automod_processed_messages", time: "processed_at::timestamptz",
        valid: "pg_input_is_valid(processed_at, 'timestamptz')",
        settled: "NOT EXISTS (SELECT 1 FROM automod_delivery_claims AS claim
            WHERE claim.guild_id = r.guild_id AND claim.message_id = r.message_id AND claim.result_json IS NULL)",
    },
    SafetyExpiry {
        table: "automod_violations", time: "updated_at::timestamptz",
        valid: "pg_input_is_valid(updated_at, 'timestamptz')",
        settled: "NOT EXISTS (SELECT 1 FROM automod_delivery_claims AS claim
            WHERE claim.guild_id = r.guild_id AND claim.matched_author_id = r.user_id AND claim.result_json IS NULL)",
    },
    SafetyExpiry {
        table: "voice_vote_kick_audit", time: "occurred_at", valid: "TRUE", settled: "TRUE",
    },
];

/// Once v12 takes effect, a separate transaction keeps a safety backlog from
/// rolling back privacy receipts or raw expiry. Dry run reports the bounded
/// selection without changing it. A row whose timestamp text cannot be parsed
/// is retained and counted in [`ModerationSweep::unparsable`].
pub async fn sweep(
    pool: &PgPool,
    mode: RetentionMode,
    cutover: V12Cutover,
) -> Result<ModerationSweep, sqlx::Error> {
    if cutover.active_at(OffsetDateTime::now_utc()).is_none() {
        return Ok(ModerationSweep::default());
    }
    let mut tx = pool.begin().await?;
    if mode == RetentionMode::DryRun {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("SET LOCAL statement_timeout = '4s'")
        .execute(&mut *tx)
        .await?;
    if mode == RetentionMode::Execute {
        sqlx::query("SET LOCAL lock_timeout = '2s'")
            .execute(&mut *tx)
            .await?;
        // Cross-table fences are inspected after simultaneous writers finish.
        // Match the sorted lock order of member erasure and guild purge.
        let mut locks: Vec<_> = EXPIRIES.iter().map(|expiry| expiry.table).collect();
        locks.push("moderation_idempotency");
        locks.sort_unstable();
        let lock = format!(
            "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
            locks.join(", ")
        );
        sqlx::query(sqlx::AssertSqlSafe(lock))
            .execute(&mut *tx)
            .await?;
    }

    let mut report = ModerationSweep::default();
    let bound = utc_month_bound(SAFETY_MONTHS);
    for expiry in EXPIRIES {
        let SafetyExpiry {
            table,
            time,
            valid,
            settled,
        } = expiry;
        // CASE keeps every cast behind its validity check, so one malformed
        // value cannot raise and roll back the other tables' expiry.
        let candidates = format!(
            "SELECT r.ctid FROM {table} AS r
             WHERE CASE WHEN {valid} THEN {time} < {bound} AND ({settled}) ELSE FALSE END
             ORDER BY {time}, r.ctid LIMIT {BATCH_PER_TABLE}"
        );
        report.expired += match mode {
            RetentionMode::DryRun => {
                let sql = format!("SELECT count(*) FROM ({candidates}) AS candidates");
                sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                    .fetch_one(&mut *tx)
                    .await? as u64
            }
            RetentionMode::Execute => {
                let sql = format!("DELETE FROM {table} WHERE ctid IN ({candidates})");
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
            }
        };
        if *valid != "TRUE" {
            let sql = format!(
                "SELECT count(*) FROM (SELECT 1 FROM {table} AS r
                 WHERE ({valid}) IS NOT TRUE LIMIT {BATCH_PER_TABLE}) AS unparsable"
            );
            report.unparsable += sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                .fetch_one(&mut *tx)
                .await? as u64;
        }
    }
    tx.commit().await?;
    Ok(report)
}
