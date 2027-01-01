//! Members who were erased or opted out around a rollback.
//!
//! A removal deletes what it covers of a member and stores a receipt, in one
//! transaction. An export is one snapshot and has every receipt. So for each member
//! the import asks whether the target has the receipt of the file's newest removal:
//!
//! - It has: the backup or an earlier import brought it, and what the target holds
//!   was stored after the removal. Nothing is deleted. The times in the rows do not
//!   count, because a message can arrive long after it was sent.
//! - It has not: a restore put back what was there before the removal, maybe for the
//!   second time. That goes, and the rows of the file take its place. If the target
//!   also has something from after the removal, nothing tells the two apart, and the
//!   import is refused as a whole.
//! - It has a removal of its own that is newer than the file's: the rows of the file
//!   are not taken.
//!
//! An opt-in after an opt-out leaves no receipt, so the export adds to each receipt
//! of an opt-out whether the member is still opted out. A new opt-out has a new
//! receipt, and one that was asked for again has a later time than every receipt. So the
//! import ends an opt-out of the target only if the file says that it ended, knows
//! every receipt that the target has, and nobody asked for it again in the target.
//! Somebody may have asked again on the live database before the backup. So the export
//! adds the time that the opt-out has in the backup file.
//!
//! A file can be incomplete, and the next one is compared with what it brought. So a
//! receipt never comes alone: its line also has what else the removal stored, and the
//! newest receipt of the member. The line of an opt-out has that receipt too.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use sqlx::{PgConnection, Postgres, Transaction};
use two_bot_core::backup::dump::WAITING_FOR_ROW;
use two_bot_core::backup::DUMP_TABLES;
use two_bot_core::member_moderation::ERASED_UNBAN_REASON;

use crate::member_erasure::{is_identity_column, plan, redact_giveaway_draws, TablePlan};
use crate::privacy::restored::ACTOR_PREFIX;
use crate::rollback_delta::{recency_predicate, BackupRows, TableMeasure, TableSpec, TABLE_SPECS};
use crate::rollback_import::{ImportApplyError, ImportRow};

/// What shows a removal, and what the removal deletes.
struct Kind {
    table: &'static str,
    /// Its rows as `guild_id`, `member_key` (a hash of server and member) and the
    /// time `at` of the newest one, from the text that takes the place of `{from}`.
    newest: &'static str,
    /// What takes the place of `{from}` for the removals that somebody asked for in the
    /// target. `repeat-privacy` only repeats there what the live database had.
    of_target: &'static str,
    /// A restore keeps these rows, so they alone do not show that the target is from
    /// after the removal. See [`has_erasure_receipt`].
    outlasts_restore: bool,
    plan: fn() -> Result<Vec<TablePlan>, sqlx::Error>,
}

const KINDS: [Kind; 2] = [
    // Only a full erasure writes this, by an operator or on the member's request.
    // The music fence is no evidence: leaving the server writes it too.
    Kind {
        table: "steam_member_erasure_fences",
        newest: "SELECT guild_id, member_key, erased_at AS at FROM {from}",
        of_target: "(SELECT * FROM steam_member_erasure_fences AS fence WHERE NOT COALESCE((
                         SELECT starts_with(actor, 'restore:') FROM member_erasure_audit
                         WHERE erased_at BETWEEN fence.erased_at AND fence.erased_at + interval '1 minute'
                         ORDER BY erased_at LIMIT 1), FALSE)) AS asked_here",
        outlasts_restore: true,
        plan: || Ok(plan().tables),
    },
    // Each row is a receipt.
    Kind {
        table: "privacy_opt_out_audit",
        newest: "SELECT guild_id, sha256(convert_to(guild_id || ':' || member_id, 'UTF8')) AS member_key,
                     max(opted_out_at) AS at FROM {from} GROUP BY guild_id, member_id",
        of_target: "(SELECT * FROM privacy_opt_out_audit
                     WHERE NOT starts_with(actor, 'restore:')) AS asked_here",
        outlasts_restore: false,
        plan: crate::privacy::purge_plan,
    },
];

/// Every export has all rows of these tables, whatever their time: what shows a
/// removal, its receipts and who is still opted out.
const ALWAYS_EXPORTED: [&str; 5] = [
    "steam_member_erasure_fences",
    "member_erasure_audit",
    "retention_deletion_requests",
    "privacy_opt_out_audit",
    "privacy_opt_outs",
];

/// What the export adds to receipts, see [`receipt_row`] and [`note_backup`]. No table
/// has these columns.
pub(crate) const NOTES: [&str; 7] = [
    "still_opted_out",
    "opted_out_since",
    "opted_out_in_backup",
    "bot_ran_until",
    "bot_ran_until_backup",
    "newest",
    "fence",
];

/// What identifies a receipt in `privacy_opt_out_audit`. Its `id` does not: an opt-out
/// on the target can have the `id` of another one in the file.
pub(crate) const OPT_OUT_RECEIPT_KEY: [&str; 3] = ["guild_id", "member_id", "opted_out_at"];

/// Insert a receipt ($1) that the target lacks. If the `id` is taken or missing, it gets a
/// new one. This runs once per receipt, so it must not read the whole table.
pub(crate) const INSERT_OPT_OUT_RECEIPT: &str = "INSERT INTO privacy_opt_out_audit
     SELECT receipt.* FROM jsonb_populate_record(NULL::privacy_opt_out_audit, $1::jsonb || (
         SELECT jsonb_build_object('id', CASE
             WHEN $1::jsonb ->> 'id' IS NULL OR EXISTS (
                 SELECT FROM privacy_opt_out_audit WHERE id = ($1::jsonb ->> 'id')::bigint)
             THEN (SELECT COALESCE(max(id), 0) + 1 FROM privacy_opt_out_audit)
             ELSE ($1::jsonb ->> 'id')::bigint END)
     )) AS receipt
     WHERE NOT EXISTS (SELECT FROM privacy_opt_out_audit AS held
         WHERE held.guild_id = receipt.guild_id AND held.member_id = receipt.member_id
             AND held.opted_out_at = receipt.opted_out_at)";

/// SQL for a receipt or an opt-out in the export, and the tables that it reads besides `table`. The
/// receipt of an opt-out says whether the member is opted out in that server now, since
/// when, and when the live bot last saved its position. It also has the newest receipt of
/// the member, if that is another one. The opt-out itself has the same notes. The receipt
/// of an erasure has the fence that was stored right before it. If that is another
/// member's, it is still a true one.
pub(crate) fn receipt_row(table: &str) -> Option<(&'static str, &'static [&'static str])> {
    match table {
        "privacy_opt_out_audit" => Some((
            "(SELECT to_jsonb(privacy_opt_out_audit.*) || jsonb_build_object(
                 'still_opted_out', count(*) > 0, 'opted_out_since', max(held.opted_out_at),
                 'bot_ran_until', (SELECT max(updated_at) FROM gateway_sessions),
                 'newest', (SELECT to_jsonb(newest.*) FROM privacy_opt_out_audit AS newest
                     WHERE newest.guild_id = privacy_opt_out_audit.guild_id
                         AND newest.member_id = privacy_opt_out_audit.member_id
                         AND newest.opted_out_at > privacy_opt_out_audit.opted_out_at
                     ORDER BY newest.opted_out_at DESC LIMIT 1))
             FROM privacy_opt_outs AS held
             WHERE held.guild_id = privacy_opt_out_audit.guild_id
                 AND held.member_id = privacy_opt_out_audit.member_id)",
            &["privacy_opt_outs", "gateway_sessions"],
        )),
        "privacy_opt_outs" => Some((
            "(to_jsonb(privacy_opt_outs.*) || jsonb_build_object(
                 'still_opted_out', TRUE, 'opted_out_since', privacy_opt_outs.opted_out_at,
                 'bot_ran_until', (SELECT max(updated_at) FROM gateway_sessions),
                 'newest', (SELECT to_jsonb(newest.*) FROM privacy_opt_out_audit AS newest
                     WHERE newest.guild_id = privacy_opt_outs.guild_id
                         AND newest.member_id = privacy_opt_outs.member_id
                     ORDER BY newest.opted_out_at DESC LIMIT 1)))",
            &["privacy_opt_out_audit", "gateway_sessions"],
        )),
        "member_erasure_audit" => Some((
            "(to_jsonb(member_erasure_audit.*) || jsonb_build_object('fence', (
                 SELECT to_jsonb(fence.*) FROM steam_member_erasure_fences AS fence
                 WHERE fence.erased_at BETWEEN member_erasure_audit.erased_at - interval '1 minute'
                     AND member_erasure_audit.erased_at
                 ORDER BY fence.erased_at DESC LIMIT 1)))",
            &["steam_member_erasure_fences"],
        )),
        "retention_deletion_requests" => Some((
            "(to_jsonb(retention_deletion_requests.*) || jsonb_build_object('fence', (
                 SELECT to_jsonb(fence.*) FROM steam_member_erasure_fences AS fence
                 WHERE retention_deletion_requests.completed_at IS NOT NULL
                     AND fence.guild_id = retention_deletion_requests.guild_id
                     AND fence.member_key = sha256(convert_to(
                         retention_deletion_requests.guild_id || ':' || retention_deletion_requests.user_id, 'UTF8')))))",
            &["steam_member_erasure_fences"],
        )),
        _ => None,
    }
}

/// Add to opt-outs and their receipts what the backup file has: since when the member is
/// opted out there, and when the bot last saved its position.
pub(crate) async fn note_backup(
    conn: &mut PgConnection,
    table: &str,
    rows: &mut [serde_json::Value],
    backup: &BackupRows,
) -> Result<(), sqlx::Error> {
    if !["privacy_opt_outs", "privacy_opt_out_audit"].contains(&table) {
        return Ok(());
    }
    let bot_ran_until: Option<String> = sqlx::query_scalar(
        "SELECT max(at::timestamptz)::text FROM unnest($1::text[]) AS saved (at)",
    )
    .bind(&backup.bot_ran_until)
    .fetch_one(conn)
    .await?;
    for row in rows {
        let [guild, member] =
            ["guild_id", "member_id"].map(|column| row[column].as_str().unwrap_or_default());
        let since = backup.opted_out.get(&(guild.into(), member.into()));
        row["opted_out_in_backup"] = since.cloned().into();
        row["bot_ran_until_backup"] = bot_ran_until.clone().into();
    }
    Ok(())
}

/// The rows that only the notes in the file have, because the file is incomplete, and a
/// receipt for each opt-out that has none. An import of an earlier version left such
/// opt-outs, and without a receipt nothing would show that the member's rows have to go.
pub(crate) fn rows_of_notes(rows: &[ImportRow]) -> Vec<ImportRow> {
    let key = |table: &str, row: &serde_json::Value| -> Option<Vec<serde_json::Value>> {
        let columns: &[&str] = match table {
            "steam_member_erasure_fences" => &["guild_id", "member_key"],
            "privacy_opt_out_audit" => &OPT_OUT_RECEIPT_KEY,
            _ => return None,
        };
        Some(columns.iter().map(|column| row[column].clone()).collect())
    };
    let known = rows.iter().filter_map(|row| key(&row.table, &row.row));
    let mut known: HashSet<_> = known.collect();
    let member = |row: &serde_json::Value| [row["guild_id"].clone(), row["member_id"].clone()];
    let receipts = rows
        .iter()
        .filter(|row| row.table == "privacy_opt_out_audit");
    let with_receipt: HashSet<_> = receipts.map(|row| member(&row.row)).collect();
    let mut missing = Vec::new();
    for ImportRow { table, row } in rows.iter().filter(|row| receipt_row(&row.table).is_some()) {
        let mut noted = Vec::new();
        let opt_out = table == "privacy_opt_outs";
        if opt_out && row["newest"].is_null() && !with_receipt.contains(&member(row)) {
            let mut receipt = row.clone();
            receipt["actor"] = format!("{ACTOR_PREFIX}rollback-delta").into();
            noted.push(("privacy_opt_out_audit", receipt));
        }
        if row["fence"].is_object() {
            noted.push(("steam_member_erasure_fences", row["fence"].clone()));
        }
        if let Some(newest) = row["newest"].as_object() {
            // It is the same member, so the other notes are the same.
            let mut receipt = row.clone();
            for (column, value) in newest {
                receipt[column] = value.clone();
            }
            noted.push(("privacy_opt_out_audit", receipt));
        }
        for (table, row) in noted {
            if known.insert(key(table, &row).unwrap_or_default()) {
                let table = table.to_owned();
                missing.push(ImportRow { table, row });
            }
        }
    }
    missing
}

pub(crate) fn is_always_exported(table: &str) -> bool {
    ALWAYS_EXPORTED.contains(&table)
}

/// Server and member.
type Member = (String, String);

/// The members that one side has removed and the other has not, for each of
/// [`KINDS`], and who is opted out in the target but opted in again since.
pub(crate) struct Erasures {
    removed: Vec<Removed>,
    /// Whether the target has the tables of the opt-outs and of the bot's position.
    opt_outs: bool,
    /// The file shows that these opted in again.
    back_in: Vec<Member>,
    /// These asked for their opt-out again in the target.
    asked_again: Vec<Member>,
    /// Still opted out in the target, but not in the file, see [`Erasures::take_back`].
    pub(crate) kept_out: Vec<Member>,
}

/// Who asked for their opt-out again in the target. Its time is then later than every
/// receipt that the target has of the member, see `privacy::confirm`, and it is not the
/// one that the backup file has, as the receipts of the file ($1) say.
const ASKED_AGAIN: &str = "SELECT guild_id, member_id FROM privacy_opt_outs AS held
     WHERE (opted_out_at <= (SELECT max(own.opted_out_at) FROM privacy_opt_out_audit AS own
             WHERE own.guild_id = held.guild_id AND own.member_id = held.member_id)) IS NOT TRUE
         AND (guild_id, member_id, opted_out_at) NOT IN (
             SELECT guild_id, member_id, opted_out_in_backup FROM jsonb_to_recordset($1)
                 AS receipt (guild_id text, member_id text, opted_out_in_backup timestamptz)
             WHERE opted_out_in_backup IS NOT NULL)";

/// Who is opted out in the target although the file ($1 its receipts, $2 its opt-outs)
/// shows that this very opt-out has ended. [`ASKED_AGAIN`] is not part of it.
const BACK_IN: &str = "WITH receipt AS MATERIALIZED (
         SELECT * FROM jsonb_to_recordset($1) AS receipt (guild_id text, member_id text,
             opted_out_at timestamptz, still_opted_out boolean)
     ), only_here AS (
         SELECT guild_id, member_id, opted_out_at FROM privacy_opt_out_audit
         WHERE NOT starts_with(actor, 'restore:')
         EXCEPT SELECT guild_id, member_id, opted_out_at FROM receipt
     )
     SELECT guild_id, member_id FROM privacy_opt_outs
     WHERE (guild_id, member_id) IN (
             SELECT guild_id, member_id FROM receipt GROUP BY guild_id, member_id
             HAVING bool_and(still_opted_out IS FALSE))
         AND (guild_id, member_id) NOT IN (SELECT guild_id, member_id FROM only_here)
         AND (guild_id, member_id) NOT IN (
             SELECT guild_id, member_id FROM jsonb_populate_recordset(NULL::privacy_opt_outs, $2))
     ORDER BY 1, 2";

/// Only who asks again has an opt-out that is later than every receipt. So the ones that
/// this import added take the time of the newest receipt ...
const NOT_ASKED_AGAIN: &str = "UPDATE privacy_opt_outs AS added SET opted_out_at = newest.at
     FROM (SELECT guild_id, member_id, max(opted_out_at) AS at FROM privacy_opt_out_audit
           GROUP BY guild_id, member_id) AS newest
     WHERE added.xmin = pg_current_xact_id()::xid AND added.opted_out_at > newest.at
         AND newest.guild_id = added.guild_id AND newest.member_id = added.member_id";

/// ... and one that somebody asked for again stays later than what the file brought: the
/// receipts, and the saved position of the live bot. `repeat-privacy` compares it with both.
const STILL_ASKED_AGAIN: &str = "UPDATE privacy_opt_outs AS held
     SET opted_out_at = newest.at + interval '1 microsecond'
     FROM (SELECT GREATEST(
               (SELECT max(opted_out_at) FROM privacy_opt_out_audit
                WHERE guild_id = $1 AND member_id = $2),
               (SELECT max(updated_at) FROM gateway_sessions)) AS at) AS newest
     WHERE held.guild_id = $1 AND held.member_id = $2 AND held.opted_out_at <= newest.at";

/// The newest receipt of each member in the file ($1), and in the target before this import.
const NEWEST_RECEIPTS: &str = "WITH file AS (
         SELECT guild_id, member_id, max(opted_out_at) AS newest, max(opted_out_since) AS since,
             bool_and(still_opted_out IS FALSE) AS back_in
         FROM jsonb_to_recordset($1) AS receipt (guild_id text, member_id text,
             opted_out_at timestamptz, still_opted_out boolean, opted_out_since timestamptz)
         GROUP BY guild_id, member_id
     ), had AS (
         SELECT guild_id, member_id, max(opted_out_at) AS newest FROM privacy_opt_out_audit
         WHERE xmin <> pg_current_xact_id()::xid GROUP BY guild_id, member_id
     )";

/// Opt-outs of the file whose receipt the target had already, but not the opt-out.
const TAKEN_BACK: &str = "DELETE FROM privacy_opt_outs AS added
     USING had LEFT JOIN file USING (guild_id, member_id)
     WHERE added.xmin = pg_current_xact_id()::xid
         AND had.guild_id = added.guild_id AND had.member_id = added.member_id
         AND had.newest >= COALESCE(file.newest, added.opted_out_at)";

/// Opt-outs that the file has only the receipt of, unless that says that they ended.
/// The receipt alone would make the opt-out look like one that was taken back.
const ONLY_A_RECEIPT: &str = "INSERT INTO privacy_opt_outs (guild_id, member_id, opted_out_at)
     SELECT guild_id, member_id, COALESCE(file.since, file.newest)
     FROM file LEFT JOIN had USING (guild_id, member_id)
     WHERE NOT file.back_in AND (had.newest >= file.newest) IS NOT TRUE
     ON CONFLICT DO NOTHING";

/// Whether a bot ran on the target since the backup ($1 the receipts in the file, $2 its
/// saved positions). If Discord does not resume the session, a bot of an earlier version
/// deletes the old position before it saves a new one, so a missing one shows that too. A
/// position that the file has too is of a live bot, and an import has brought it. If the
/// backup had none, that can also be an earlier position of the same session. An export
/// without the backup file does not know what that had, only the last position there.
const BOT_RAN: &str = "SELECT CASE WHEN EXISTS (SELECT FROM gateway_sessions)
         THEN EXISTS (
             SELECT FROM gateway_sessions AS here
             WHERE (here.updated_at > known.saved OR known.saved IS NULL) AND NOT EXISTS (
                 SELECT FROM jsonb_populate_recordset(NULL::gateway_sessions, $2) AS live
                 WHERE live.guild_id = here.guild_id AND live.shard_id = here.shard_id
                     AND live.session_id = here.session_id
                     AND (live.updated_at = here.updated_at
                         OR known.saved IS NULL AND live.updated_at > here.updated_at)))
         ELSE known.saved IS NOT NULL END
     FROM (SELECT max((CASE WHEN receipt ? 'bot_ran_until_backup'
               THEN receipt ->> 'bot_ran_until_backup'
               ELSE receipt ->> 'bot_ran_until' END)::timestamptz) AS saved
           FROM jsonb_array_elements($1) AS receipt) AS known";

/// Who is opted out in the target, but not in the file ($1 its opt-outs).
const KEPT_OUT: &str = "SELECT guild_id, member_id FROM privacy_opt_outs
     WHERE (guild_id, member_id) NOT IN (
         SELECT guild_id, member_id FROM jsonb_populate_recordset(NULL::privacy_opt_outs, $1))
     ORDER BY 1, 2";

/// Clear what staff wrote in the saved unbans that an erasure at $3 kept, as `erase_member`
/// does. If the file ($4 its saved unbans) has such a row with a text, that is from a ban
/// after the erasure, and a part of the file has brought it.
const CLEAR_KEPT_UNBANS: &str = "UPDATE moderation_scheduled_unbans AS kept
     SET reason = $5, created_at = $3::timestamptz
     WHERE guild_id = $1 AND user_id = $2 AND NOT EXISTS (
         SELECT FROM jsonb_populate_recordset(NULL::moderation_scheduled_unbans, $4) AS live
         WHERE live.request_id = kept.request_id AND live.reason <> $5)";

struct Removed {
    /// The table that shows it, see [`Kind`].
    table: &'static str,
    /// With the time of the removal.
    file_newer: Vec<(Member, String)>,
    /// With the time of the removal.
    target_newer: Vec<(Member, String)>,
    /// What the removal deletes, as far as the target has the table.
    plan: Vec<TablePlan>,
}

/// An erasure keeps some rows of these two tables and clears what they say of the member.
/// An opt-out leaves both tables alone.
const DRAWS: &str = "giveaway_draws";
const UNBANS: &str = "moderation_scheduled_unbans";

impl Removed {
    fn covers(&self, table: &str) -> bool {
        self.plan.iter().any(|entry| entry.table == table)
    }
}

impl Erasures {
    /// Compare the file with the target, before the import changes anything. The import
    /// already holds every table, so nothing that somebody stores meanwhile is missed.
    pub(crate) async fn compare(
        tx: &mut Transaction<'_, Postgres>,
        rows: &[ImportRow],
    ) -> Result<Self, ImportApplyError> {
        let tables = tables(tx).await?;
        let has = |name: &str| tables.iter().any(|table| table == name);
        let mut removed = Vec::new();
        for kind in KINDS {
            if !has(kind.table) || !has("events") {
                continue;
            }
            let mut plan = (kind.plan)()?;
            plan.retain(|entry| has(&entry.table));
            removed.push(Removed {
                table: kind.table,
                file_newer: new_to_target(tx, &kind, &plan, rows).await?,
                target_newer: new_to_file(tx, &kind, rows).await?,
                plan,
            });
        }
        let mut erasures = Self {
            removed,
            opt_outs: has("privacy_opt_outs")
                && has("privacy_opt_out_audit")
                && has("gateway_sessions"),
            back_in: Vec::new(),
            asked_again: Vec::new(),
            kept_out: Vec::new(),
        };
        let mixed = erasures.mixed(tx, rows).await?;
        if !mixed.is_empty() {
            return Err(ImportApplyError::MixedMembers { members: mixed });
        }
        if erasures.opt_outs {
            erasures.compare_opt_outs(tx, rows).await?;
        }
        Ok(erasures)
    }

    /// Find who opted in again on the live database. If the bot ran on the target, they
    /// can have asked it to stay opted out. A bot of an older version said yes to that and
    /// stored nothing. So then nothing shows which choice is the newer one.
    async fn compare_opt_outs(
        &mut self,
        conn: &mut PgConnection,
        rows: &[ImportRow],
    ) -> Result<(), ImportApplyError> {
        let receipts = of_table(rows, "privacy_opt_out_audit");
        self.asked_again = sqlx::query_as(ASKED_AGAIN)
            .bind(&receipts)
            .fetch_all(&mut *conn)
            .await?;
        self.back_in = sqlx::query_as(BACK_IN)
            .bind(&receipts)
            .bind(of_table(rows, "privacy_opt_outs"))
            .fetch_all(&mut *conn)
            .await?;
        self.back_in
            .retain(|member| !self.asked_again.contains(member));
        let bot_ran: bool = sqlx::query_scalar(BOT_RAN)
            .bind(&receipts)
            .bind(of_table(rows, "gateway_sessions"))
            .fetch_one(&mut *conn)
            .await?;
        if bot_ran && !self.back_in.is_empty() {
            let members = std::mem::take(&mut self.back_in);
            return Err(ImportApplyError::OptInAfterBotRan { members });
        }
        Ok(())
    }

    /// End the opt-outs that ended on the live database, and count them. This comes
    /// before the rows of the file: a trigger drops captures of who is opted out.
    pub(crate) async fn let_back_in(&self, conn: &mut PgConnection) -> Result<u64, sqlx::Error> {
        let mut ended = 0;
        for (guild, member) in &self.back_in {
            let done =
                sqlx::query("DELETE FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2")
                    .bind(guild)
                    .bind(member)
                    .execute(&mut *conn)
                    .await?;
            ended += done.rows_affected();
        }
        Ok(ended)
    }

    /// Members whose removal is new to the target, although it has something from
    /// after that: either such a row, or any row in that server, and the bot ran there
    /// after the last time that it ran on the live database. A message that it got then
    /// can be an old one.
    async fn mixed(
        &self,
        conn: &mut PgConnection,
        rows: &[ImportRow],
    ) -> Result<Vec<Member>, sqlx::Error> {
        let removals = &self.removed;
        if removals.iter().all(|removed| removed.file_newer.is_empty()) {
            return Ok(Vec::new());
        }
        // The file has the last saved position of the live bot, unless that was idle
        // since the backup.
        let sessions = of_table(rows, "gateway_sessions");
        let mut mixed = BTreeSet::new();
        for removed in removals {
            let plan = with_newer_rows(conn, removed, rows).await?;
            for (member, removed_at) in &removed.file_newer {
                let bot_ran: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT FROM gateway_sessions WHERE updated_at > GREATEST($2::timestamptz,
                         (SELECT max(updated_at) FROM jsonb_populate_recordset(NULL::gateway_sessions, $1))))",
                )
                .bind(&sessions)
                .bind(removed_at)
                .fetch_one(&mut *conn)
                .await?;
                if bot_ran && has_rows(conn, removed, member).await?
                    || has_newer_rows(conn, &plan, member, removed_at).await?
                {
                    mixed.insert(member.clone());
                }
            }
        }
        Ok(mixed.into_iter().collect())
    }

    /// Clear what staff wrote in the saved unbans of the file, if the member was erased in the
    /// target since. An erasure keeps such a row, so [`Self::take_back`] does not delete it.
    /// The draws of giveaways are never in a file.
    pub(crate) fn redact(&self, rows: &mut [ImportRow]) {
        let erasures = self.removed.iter().filter(|removed| removed.covers(UNBANS));
        for ((guild, member), removed_at) in erasures.flat_map(|removed| &removed.target_newer) {
            for ImportRow { table, row } in rows.iter_mut() {
                if table == UNBANS && row["guild_id"] == **guild && row["user_id"] == **member {
                    row["reason"] = ERASED_UNBAN_REASON.into();
                    row["created_at"] = removed_at.as_str().into();
                }
            }
        }
    }

    /// Repeat the removals that are new to the target, and count the deleted rows. The live
    /// database checked before its own that nothing of the member was in progress.
    pub(crate) async fn repeat(
        &self,
        conn: &mut PgConnection,
        file: &[ImportRow],
    ) -> Result<u64, sqlx::Error> {
        let unbans = of_table(file, UNBANS);
        let mut rows = 0;
        for removed in &self.removed {
            for (member, removed_at) in &removed.file_newer {
                for entry in &removed.plan {
                    rows += delete(conn, entry, "TRUE", member).await?;
                }
                if removed.covers(DRAWS) {
                    redact_giveaway_draws(conn, &member.0, &member.1).await?;
                }
                if removed.covers(UNBANS) {
                    sqlx::query(CLEAR_KEPT_UNBANS)
                        .bind(&member.0)
                        .bind(&member.1)
                        .bind(removed_at)
                        .bind(&unbans)
                        .bind(ERASED_UNBAN_REASON)
                        .execute(&mut *conn)
                        .await?;
                }
                rows += delete_waiting(conn, "TRUE").await?;
            }
        }
        Ok(rows)
    }

    /// Delete what this transaction has added although the target has removed it since
    /// the file, and count it by table. That is what a removal new to the file covers, or
    /// an opt-out that the target keeps, and an opt-out that the member took back here.
    /// Going by the finished rows covers those that belong to a member only through
    /// another row. Children go before parents.
    pub(crate) async fn take_back(
        &mut self,
        conn: &mut PgConnection,
        file: &[ImportRow],
    ) -> Result<BTreeMap<String, u64>, sqlx::Error> {
        let added = "xmin = pg_current_xact_id()::xid";
        let mut rows = BTreeMap::new();
        if self.opt_outs {
            let receipts = of_table(file, "privacy_opt_out_audit");
            let [taken_back, only_a_receipt] = [TAKEN_BACK, ONLY_A_RECEIPT]
                .map(|sql| sqlx::AssertSqlSafe(format!("{NEWEST_RECEIPTS} {sql}")));
            let taken_back = sqlx::query(taken_back).bind(&receipts);
            let taken_back = taken_back.execute(&mut *conn).await?.rows_affected();
            rows.insert("privacy_opt_outs".to_owned(), taken_back);
            let only_a_receipt = sqlx::query(only_a_receipt).bind(&receipts);
            only_a_receipt.execute(&mut *conn).await?;
            sqlx::query(NOT_ASKED_AGAIN).execute(&mut *conn).await?;
            // The empty file that ends the trust after a native restore says nothing of anybody:
            // not who is opted out, and not whether an opt-out that looks asked for again was
            // so in the backup already. An export is never empty after the live bot ran,
            // because it has its position.
            if !file.is_empty() {
                for (guild, member) in &self.asked_again {
                    let still = sqlx::query(STILL_ASKED_AGAIN).bind(guild).bind(member);
                    still.execute(&mut *conn).await?;
                }
                self.kept_out = sqlx::query_as(KEPT_OUT)
                    .bind(of_table(file, "privacy_opt_outs"))
                    .fetch_all(&mut *conn)
                    .await?;
            }
        }
        // Everybody with an opt-out has a receipt in the file, but few have other rows.
        let others = file
            .iter()
            .filter(|row| !row.table.starts_with("privacy_opt_out"));
        let named = snowflakes(others);
        for removed in &self.removed {
            for member in self.not_taken(removed, &named) {
                for entry in &removed.plan {
                    let deleted = delete(conn, entry, added, &member).await?;
                    *rows.entry(entry.table.clone()).or_default() += deleted;
                }
                let waiting = delete_waiting(conn, added).await?;
                *rows.entry("backfill_cursors".to_owned()).or_default() += waiting;
            }
        }
        rows.retain(|_, deleted| *deleted > 0);
        Ok(rows)
    }

    /// Which of the `named` members have lost here what this removal covers since the file.
    fn not_taken(&self, removed: &Removed, named: &BTreeSet<String>) -> BTreeSet<Member> {
        let opt_outs = removed.table == "privacy_opt_out_audit";
        let kept_out = self.kept_out.iter().filter(|_| opt_outs);
        let target_newer = removed.target_newer.iter().map(|(member, _)| member);
        let members = target_newer.chain(kept_out);
        members
            .filter(|(_, member)| named.contains(member))
            .cloned()
            .collect()
    }

    /// Whether [`Self::take_back`] would delete this row of the file, had it been added. It
    /// was not, if the target has another row in its place, or a trigger dropped it.
    pub(crate) async fn is_left_out(
        &self,
        conn: &mut PgConnection,
        row: &ImportRow,
    ) -> Result<bool, sqlx::Error> {
        let named = snowflakes(std::iter::once(row));
        for removed in &self.removed {
            let Some(entry) = removed.plan.iter().find(|entry| entry.table == row.table) else {
                continue;
            };
            let (table, predicate) = (&entry.table, &entry.predicate);
            let sql = format!(
                "SELECT EXISTS (SELECT FROM jsonb_populate_record(NULL::{table}, $3) AS {table}
                 WHERE {predicate})"
            );
            for (guild, member) in self.not_taken(removed, &named) {
                let covered: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.clone()))
                    .bind(guild)
                    .bind(member)
                    .bind(&row.row)
                    .fetch_one(&mut *conn)
                    .await?;
                if covered {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// SQL conditions, by table, for the rows that the live database still has of the
/// members who were removed since the backup. The import deletes what the target has
/// of them, so the export needs all of these, whatever their time. A removal that was
/// open at `since` can have a slightly earlier time.
///
/// Each statement looks for a few members only. PostgreSQL keeps 32 compiled patterns, so
/// with more of them in one statement each row compiles them again, and a large table hits
/// the statement timeout. The caller's snapshot keeps the places of the rows valid.
pub(crate) async fn rows_of_removed_members(
    conn: &mut PgConnection,
    since: &str,
) -> Result<BTreeMap<String, String>, sqlx::Error> {
    let tables = tables(conn).await?;
    let has = |name: &str| tables.iter().any(|table| table == name);
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for kind in KINDS {
        if !has(kind.table) {
            continue;
        }
        let mut plan = (kind.plan)()?;
        plan.retain(|entry| has(&entry.table));
        let members: Vec<Member> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "WITH live AS MATERIALIZED (
                 SELECT * FROM ({}) AS removed WHERE at > $1::timestamptz - interval '1 hour')
             SELECT live.guild_id, member FROM {}",
            kind.newest.replace("{from}", kind.table),
            members_of("live", &known_members(&plan))
        )))
        .bind(since)
        .fetch_all(&mut *conn)
        .await?;
        for members in members.chunks(4) {
            for entry in &plan {
                let mut of_members = "FALSE".to_owned();
                for (guild, member) in members {
                    // Digits only, so they can go into the text.
                    if !crate::is_snowflake(guild) || !crate::is_snowflake(member) {
                        continue;
                    }
                    let of_member = entry
                        .predicate
                        .replace("$1", &format!("'{guild}'::text"))
                        .replace("$2", &format!("'{member}'::text"));
                    of_members.push_str(&format!(" OR ({of_member})"));
                }
                let places: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT ctid::text FROM {} WHERE {of_members}",
                    entry.table
                )))
                .fetch_all(&mut *conn)
                .await?;
                found.entry(entry.table.clone()).or_default().extend(places);
            }
        }
    }
    found.retain(|_, places| !places.is_empty());
    let condition = |places: BTreeSet<String>| {
        let places = Vec::from_iter(places).join("\",\"");
        format!(" OR ctid = ANY('{{\"{places}\"}}'::tid[])")
    };
    Ok(found
        .into_iter()
        .map(|(table, places)| (table, condition(places)))
        .collect())
}

pub(crate) async fn tables(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT relname::text FROM pg_catalog.pg_class
         WHERE relkind IN ('r', 'p') AND pg_catalog.pg_table_is_visible(oid)",
    )
    .fetch_all(conn)
    .await
}

/// The rows of one table in the file, as one JSON array.
fn of_table(rows: &[ImportRow], table: &str) -> serde_json::Value {
    let rows = rows.iter().filter(|row| row.table == table);
    rows.map(|row| row.row.clone()).collect()
}

/// The newest removals on both sides, as the queries `live` (from $1) and `held`.
fn both_sides(kind: &Kind, held: &str) -> String {
    let file = format!(
        "jsonb_populate_recordset(NULL::{}, $1) AS of_file",
        kind.table
    );
    format!(
        "live AS MATERIALIZED ({}), held AS MATERIALIZED ({})",
        kind.newest.replace("{from}", &file),
        kind.newest.replace("{from}", held)
    )
}

/// These child rows inherit their server through a parent. An import can contain
/// the child without the parent, so never trust a guild_id added to its JSON.
fn indirect(table: &str) -> bool {
    matches!(
        table,
        "music_playlist_items"
            | "lfg_signups"
            | "lfg_roles"
            | "feed_deliveries"
            | "self_role_exchanges"
            | "event_voice_presence"
    )
}

/// Keep the server with each ID, including IDs embedded in text. A member can
/// appear on several servers, but most have rows on only a few of them.
fn known_members(plan: &[TablePlan]) -> String {
    let mut ids = Vec::new();
    for entry in plan {
        let guild = if indirect(&entry.table) {
            "NULL::text"
        } else {
            "guild_id::text"
        };
        let mut others = Vec::new();
        for column in &entry.columns {
            if is_identity_column(column) {
                ids.push(format!(
                    "SELECT {guild}, {column}::text FROM {}",
                    entry.table
                ));
            } else if column != "guild_id" {
                others.push(column.as_str());
            }
        }
        if !others.is_empty() {
            ids.push(format!(
                "SELECT {guild}, (regexp_matches(concat_ws(' ', {}), '[0-9]{{17,}}', 'g'))[1]
                 FROM {}",
                others.join(", "),
                entry.table
            ));
        }
    }
    ids.join(" UNION ALL ")
}

/// Deduplicate before storing candidates or expanding IDs without a server.
/// The UNION also combines an inherited pair with a direct match before hashing.
fn members_of(removals: &str, ids: &str) -> String {
    format!(
        "(WITH ids AS MATERIALIZED (
                   SELECT DISTINCT guild_id, member FROM ({ids}) AS candidates(guild_id, member)
                   WHERE member IS NOT NULL),
               guilds AS (SELECT DISTINCT guild_id FROM {removals}),
               pairs AS (
                   SELECT guild_id, member FROM ids JOIN guilds USING (guild_id)
                   UNION
                   SELECT guilds.guild_id, member FROM ids CROSS JOIN guilds
                   WHERE ids.guild_id IS NULL),
               hashed AS MATERIALIZED (
                   SELECT guild_id, member,
                       sha256(convert_to(guild_id || ':' || member, 'UTF8')) AS member_key
                   FROM pairs)
          SELECT * FROM hashed) AS known
         JOIN {removals} ON {removals}.guild_id = known.guild_id
             AND {removals}.member_key = known.member_key"
    )
}

/// Members in the target who were removed on the live database, and the target has
/// not seen it. With the time of the removal.
async fn new_to_target(
    conn: &mut PgConnection,
    kind: &Kind,
    plan: &[TablePlan],
    rows: &[ImportRow],
) -> Result<Vec<(Member, String)>, sqlx::Error> {
    let evidence = of_table(rows, kind.table);
    if evidence.as_array().is_none_or(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let found: Vec<(String, String, String, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH {}
             SELECT live.guild_id, member, live.at::text, held.at IS NOT NULL AND held.at = live.at
             FROM {}
             LEFT JOIN held ON held.guild_id = live.guild_id AND held.member_key = live.member_key
             WHERE held.at IS NULL OR held.at <= live.at",
        both_sides(kind, kind.table),
        members_of("live", &known_members(plan))
    )))
    .bind(evidence)
    .fetch_all(&mut *conn)
    .await?;
    let mut members = Vec::new();
    for (guild, member, removed_at, same_time) in found {
        let member = (guild, member);
        let receipt = if kind.outlasts_restore {
            has_erasure_receipt(conn, rows, &member, &removed_at).await?
        } else {
            None
        };
        if !receipt.unwrap_or(same_time) {
            members.push((member, removed_at));
        }
    }
    Ok(members)
}

/// Whether the target has the receipt of this erasure, or `None` if the file has
/// none. An operator's erasure leaves it in `member_erasure_audit`, without the
/// member, and one that the member asked for in the request. Both store it right after
/// the time in the fence, in the same transaction. Erasures wait for each other, so
/// the next receipt is the right one.
async fn has_erasure_receipt(
    conn: &mut PgConnection,
    rows: &[ImportRow],
    (guild, member): &Member,
    erased_at: &str,
) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM member_erasure_audit WHERE erased_at = receipt.at)
             OR EXISTS (SELECT FROM retention_deletion_requests
                 WHERE guild_id = $3 AND user_id = $4 AND completed_at = receipt.at)
         FROM (
             SELECT erased_at AS at FROM jsonb_populate_recordset(NULL::member_erasure_audit, $1)
             UNION ALL
             SELECT completed_at FROM jsonb_populate_recordset(NULL::retention_deletion_requests, $2)
             WHERE guild_id = $3 AND user_id = $4
         ) AS receipt
         WHERE receipt.at BETWEEN $5::timestamptz AND $5::timestamptz + interval '1 minute'
         ORDER BY receipt.at LIMIT 1",
    )
    .bind(of_table(rows, "member_erasure_audit"))
    .bind(of_table(rows, "retention_deletion_requests"))
    .bind(guild)
    .bind(member)
    .bind(erased_at)
    .fetch_optional(conn)
    .await
}

/// An import can set the other times in `members` from `events`. Whoever stores one of
/// those also stores the event, which shows it.
const MEMBER_TIMES: TableSpec = TableSpec {
    table: "members",
    measure: TableMeasure::Columns(&[
        "joined_at",
        "last_active_at",
        "left_at",
        "inactive_flagged_at",
        "gate_cleared_at",
    ]),
};

/// SQL for the rows of a table with a time after `than`, or `None` if the table shows
/// nothing: a restore does not fill it, or its time is the end of a lease. A row that
/// the file ($2) has too does not count. An incomplete file brought it, and it comes back.
fn newer_rows(table: &str, than: &str) -> Result<Option<String>, sqlx::Error> {
    let spec = TABLE_SPECS.iter().find(|spec| spec.table == table);
    let spec = spec.map(|spec| {
        if table == "members" {
            &MEMBER_TIMES
        } else {
            spec
        }
    });
    let Some(spec) = spec.filter(|spec| {
        matches!(spec.measure, TableMeasure::Columns(_))
            && DUMP_TABLES.contains(&spec.table)
            && spec.table != "self_role_panel_claims"
    }) else {
        return Ok(None);
    };
    let newer =
        recency_predicate(spec).map_err(|error| sqlx::Error::InvalidArgument(error.to_string()))?;
    Ok(Some(format!(
        "{} AND to_jsonb({table}.*) NOT IN (
             SELECT to_jsonb(of_file.*) FROM jsonb_populate_recordset(NULL::{table}, $2) AS of_file)",
        newer.replace("$1", than)
    )))
}

/// The tables with any row from after the first removal that is new to the target, and
/// what the file has of them. Right after a restore that is none, so many removed
/// members cost little time.
async fn with_newer_rows<'a>(
    conn: &mut PgConnection,
    removed: &'a Removed,
    rows: &[ImportRow],
) -> Result<Vec<(&'a TablePlan, serde_json::Value)>, sqlx::Error> {
    let first = "(SELECT min(at::timestamptz) FROM unnest($1::text[]) AS removals (at))";
    let times: Vec<&str> = removed.file_newer.iter().map(|(_, at)| &**at).collect();
    let mut found = Vec::new();
    for entry in &removed.plan {
        let Some(newer) = newer_rows(&entry.table, first)? else {
            continue;
        };
        let sql = format!("SELECT EXISTS (SELECT FROM {} WHERE {newer})", entry.table);
        let of_file = of_table(rows, &entry.table);
        let any: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(&times)
            .bind(&of_file)
            .fetch_one(&mut *conn)
            .await?;
        if any {
            found.push((entry, of_file));
        }
    }
    Ok(found)
}

/// Whether the target has a row in this server that the removal deletes or clears.
/// Candidates from child tables may belong to another server.
async fn has_rows(
    conn: &mut PgConnection,
    removed: &Removed,
    (guild, member): &Member,
) -> Result<bool, sqlx::Error> {
    let deleted = removed.plan.iter();
    let deleted = deleted.map(|entry| (&*entry.table, &*entry.predicate));
    let cleared = [
        (
            DRAWS,
            "guild_id = $1 AND (winner_ids ? $2 OR reroll_kind = 'single:' || $2)",
        ),
        (UNBANS, "guild_id = $1 AND user_id = $2"),
    ];
    let cleared = cleared
        .into_iter()
        .filter(|(table, _)| removed.covers(table));
    for (table, predicate) in deleted.chain(cleared) {
        let sql = format!("SELECT EXISTS (SELECT FROM {table} WHERE {predicate})");
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(guild)
            .bind(member)
            .fetch_one(&mut *conn)
            .await?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the target has a row of the member with a time after the removal. A backup
/// from before the removal cannot have one.
async fn has_newer_rows(
    conn: &mut PgConnection,
    plan: &[(&TablePlan, serde_json::Value)],
    (guild, member): &Member,
    removed_at: &str,
) -> Result<bool, sqlx::Error> {
    for (entry, of_file) in plan {
        let table = &entry.table;
        let Some(newer) = newer_rows(table, "$1")? else {
            continue;
        };
        let of_member = entry.predicate.replace("$1", "$3").replace("$2", "$4");
        let sql = format!("SELECT EXISTS (SELECT FROM {table} WHERE ({of_member}) AND {newer})");
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(removed_at)
            .bind(of_file)
            .bind(guild)
            .bind(member)
            .fetch_one(&mut *conn)
            .await?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every number in the rows that looks like a Discord ID. Any of them can be a member.
fn snowflakes<'a>(rows: impl Iterator<Item = &'a ImportRow>) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for row in rows {
        let text = row.row.to_string();
        let numbers = text.split(|c: char| !c.is_ascii_digit());
        found.extend(
            numbers
                .filter(|id| crate::is_snowflake(id))
                .map(str::to_owned),
        );
    }
    found
}

/// Members in the file whose removal is new to it, with the time of the removal.
async fn new_to_file(
    conn: &mut PgConnection,
    kind: &Kind,
    rows: &[ImportRow],
) -> Result<Vec<(Member, String)>, sqlx::Error> {
    let mut guilds = Vec::new();
    let mut members = Vec::new();
    for row in rows {
        // An audit receipt contains the operator and a nested fence, never the
        // erased member. Its fence's server ID is not a global member candidate.
        if row.table == "member_erasure_audit" {
            continue;
        }
        let guild = match row.row.get("guild_id") {
            Some(serde_json::Value::String(id)) if !indirect(&row.table) => Some(id.clone()),
            Some(serde_json::Value::Number(id)) if !indirect(&row.table) => Some(id.to_string()),
            _ => None,
        };
        for member in snowflakes(std::iter::once(row)) {
            guilds.push(guild.clone());
            members.push(member);
        }
    }
    let found: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH {}
         SELECT held.guild_id, member, held.at::text
         FROM {}
         LEFT JOIN live ON live.guild_id = held.guild_id AND live.member_key = held.member_key
         WHERE live.at IS NULL OR live.at < held.at",
        both_sides(kind, kind.of_target),
        members_of("held", "SELECT * FROM unnest($2::text[], $3::text[])")
    )))
    .bind(of_table(rows, kind.table))
    .bind(guilds)
    .bind(members)
    .fetch_all(conn)
    .await?;
    let found = found.into_iter();
    Ok(found
        .map(|(guild, member, at)| ((guild, member), at))
        .collect())
}

async fn delete(
    conn: &mut PgConnection,
    entry: &TablePlan,
    only: &str,
    (guild, member): &Member,
) -> Result<u64, sqlx::Error> {
    let (table, predicate) = (&entry.table, &entry.predicate);
    let sql = format!("DELETE FROM {table} WHERE {only} AND ({predicate})");
    let done = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(guild)
        .bind(member)
        .execute(conn)
        .await?;
    Ok(done.rows_affected())
}

/// Delete the late messages that wait for a row that is gone. They do not name the
/// member. The caller has just deleted rows of one, so `events` is there.
async fn delete_waiting(conn: &mut PgConnection, only: &str) -> Result<u64, sqlx::Error> {
    let there: bool = sqlx::query_scalar("SELECT to_regclass('backfill_cursors') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    if !there {
        return Ok(0);
    }
    let sql = format!(
        "DELETE FROM backfill_cursors
         WHERE {only} AND starts_with(family, 'late-message:') AND {WAITING_FOR_ROW} IS NULL"
    );
    let done = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(conn).await?;
    Ok(done.rows_affected())
}
