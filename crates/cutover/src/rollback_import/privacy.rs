//! Apply privacy controls before replaying activity. The same reviewed SQL
//! matches incoming rows and removes existing rows for an imported opt-out.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::PgConnection;
use two_bot_core::privacy::lock_member_change;

use super::{ImportApplyError, ImportRow};
use crate::privacy::{
    analytics_predicates, lock_purge_tables, valid_identity, AnalyticsAction, IMPORT_ACTOR,
    PURGE_TABLES,
};

pub(super) struct ImportPrivacy<'a> {
    checks: BTreeMap<&'static str, String>,
    opt_outs: BTreeSet<(&'a str, &'a str)>,
}

impl<'a> ImportPrivacy<'a> {
    pub(super) async fn lock(
        connection: &mut PgConnection,
        rows: &'a [ImportRow],
    ) -> Result<Self, sqlx::Error> {
        let mut opt_outs = BTreeSet::new();
        for row in rows.iter().filter(|row| row.table == "privacy_opt_outs") {
            let guild = row.row["guild_id"].as_str().unwrap_or_default();
            let member = row.row["member_id"].as_str().unwrap_or_default();
            if !valid_identity(guild, member) {
                return Err(sqlx::Error::InvalidArgument(
                    "invalid opt-out identity".into(),
                ));
            }
            opt_outs.insert((guild, member));
        }
        // Every import ends the stay proofs in `members` last. An opt-out locks that
        // table first, so without this lock the two could wait for each other.
        let tables: Vec<_> = PURGE_TABLES
            .into_iter()
            .filter(|table| {
                *table == "members"
                    || !opt_outs.is_empty()
                    || rows.iter().any(|row| row.table == *table)
            })
            .collect();
        let mut checks = BTreeMap::new();
        // Targets predating migration 0433 have neither privacy table. A
        // partially installed privacy schema must fail closed at the lock.
        let has_privacy: bool = sqlx::query_scalar(
            "SELECT to_regclass('privacy_opt_outs') IS NOT NULL
                 OR to_regclass('privacy_opt_out_audit') IS NOT NULL",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !has_privacy {
            if tables.contains(&"events") {
                sqlx::query("LOCK TABLE events IN SHARE ROW EXCLUSIVE MODE")
                    .execute(connection)
                    .await?;
            }
            return Ok(Self { checks, opt_outs });
        }

        // A new suppression is itself a member change. Take its pair lock
        // before any table locks, just as opt-out and opt-in do.
        for (guild, member) in &opt_outs {
            lock_member_change(connection, guild, member).await?;
        }
        // Table locks also cover identities embedded in metadata and keys.
        // Read suppression in later statements, after any waiting writer commits.
        lock_purge_tables(connection, tables).await?;
        for (table, predicate) in analytics_predicates(AnalyticsAction::Import)? {
            checks.insert(table, check_sql(table, &predicate));
        }
        Ok(Self { checks, opt_outs })
    }

    pub(super) async fn suppressed(
        &self,
        connection: &mut PgConnection,
        row: &ImportRow,
    ) -> Result<bool, sqlx::Error> {
        let Some(sql) = self.checks.get(row.table.as_str()) else {
            return Ok(false);
        };
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.clone()))
            .bind(&row.row)
            .fetch_one(connection)
            .await
    }

    /// Run after event parents have landed, so indirect voice matches see
    /// the complete guild scope, and after advancing the receipt sequence.
    pub(super) async fn purge(self, connection: &mut PgConnection) -> Result<(), sqlx::Error> {
        if self.opt_outs.is_empty() {
            return Ok(());
        }
        let (guilds, members): (Vec<_>, Vec<_>) = self.opt_outs.into_iter().unzip();
        for (table, predicate) in analytics_predicates(AnalyticsAction::Purge)? {
            let predicate = scoped(&predicate);
            let sql = format!(
                "DELETE FROM {table} USING unnest($1::text[], $2::text[]) AS p(g, m)
                 WHERE {predicate}"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&guilds)
                .bind(&members)
                .execute(&mut *connection)
                .await?;
        }
        // A delta can carry a suppression without its receipt. Keep the
        // historical fence even after a later opt-in, once per suppression.
        sqlx::query(
            "INSERT INTO privacy_opt_out_audit (guild_id, member_id, actor, opted_out_at)
             SELECT g, m, $3, GREATEST(s.opted_out_at, clock_timestamp())
             FROM unnest($1::text[], $2::text[]) AS p(g, m)
             JOIN privacy_opt_outs s ON (s.guild_id, s.member_id) = (g, m)
             WHERE NOT EXISTS (SELECT FROM privacy_opt_out_audit a
               WHERE (a.guild_id, a.member_id) = (g, m) AND a.opted_out_at >= s.opted_out_at)",
        )
        .bind(&guilds)
        .bind(&members)
        .bind(IMPORT_ACTOR)
        .execute(connection)
        .await?;
        Ok(())
    }
}

/// A serial ID from another database may already belong to a different
/// receipt. Committing without the incoming cutoff could restore deleted rows.
pub(super) async fn require_receipt(
    connection: &mut PgConnection,
    row: &ImportRow,
) -> Result<(), ImportApplyError> {
    let covered: bool = sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT FROM privacy_opt_out_audit a, jsonb_populate_record(NULL::privacy_opt_out_audit, $1) r
           WHERE (a.guild_id, a.member_id) = (r.guild_id, r.member_id)
             AND a.opted_out_at >= r.opted_out_at)",
    )
    .bind(&row.row)
    .fetch_one(connection)
    .await?;
    if !covered {
        return Err(ImportApplyError::ConflictingReceipt);
    }
    Ok(())
}

fn scoped(predicate: &str) -> String {
    predicate.replace("$1", "p.g").replace("$2", "p.m")
}

fn check_sql(table: &str, predicate: &str) -> String {
    // An update timestamp cannot date all the activity inside a projection,
    // total or snapshot. Any receipt excludes those rows, as in MEE6 import.
    let start = match table {
        "events" | "xp_awards" => "occurred_at",
        "community_facts" => "occurred_at::timestamptz",
        "event_store" => "event_time",
        "event_voice_presence" | "event_voice_sessions" => "joined_at",
        "lobby_beacons" => "created_at",
        "member_badges" => "granted_at",
        "xp_cooldowns" => "last_awarded_at",
        // The starter's wait is truncated to whole seconds. Use the
        // earliest possible millisecond, as the live writer uses start time.
        "voice_spark_events" => {
            "occurred_at - make_interval(secs => overlap_seconds::float8
            + CASE WHEN joiner_id = p.m THEN 0 ELSE solo_wait_seconds + 0.999 END)"
        }
        _ => "NULL::timestamptz",
    };
    let predicate = scoped(predicate);
    format!(
        "SELECT EXISTS (
           SELECT FROM jsonb_populate_record(NULL::{table}, $1) AS incoming
           CROSS JOIN (SELECT guild_id, member_id, NULL::timestamptz FROM privacy_opt_outs
                       UNION ALL
                       SELECT guild_id, member_id, opted_out_at FROM privacy_opt_out_audit)
               AS p(g, m, receipt)
           WHERE ({predicate}) AND COALESCE(({start}) <= p.receipt, true)
         )"
    )
}
