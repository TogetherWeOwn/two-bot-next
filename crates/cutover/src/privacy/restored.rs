//! What members asked for after a backup was made, repeated in the database that the
//! backup brought back.
//!
//! The evidence is the previous database, the one in use until the restore. It is
//! only read, in read-only transactions, and no member from it is stored or printed.
//! An opt-out purge needs repeating if the previous database has a later receipt for
//! it, also if the member opted in again since. A suppression row alone does not say
//! so: an import brings one without the purge, and
//! [`opt_out_member`](super::opt_out_member) deletes nothing if there is one.
//!
//! Older opt-outs purged only `ALWAYS_PURGED`, and the rest stays until retention
//! removes it. Whatever the previous database keeps of an opted-out member in the
//! other tables is such a rest, so it stays here too.
//!
//! An opt-out that was asked for again has a later time and no new receipt. If that was
//! in the previous database before the backup, an opt-in there since is the later choice.
//! If it was here after the restore, it is not known there, so the opt-out stays.
//!
//! Once a gateway has started on the restored database, the choices there can be the
//! later ones, and an opt-in leaves no receipt that says so. Both the saved gateway
//! position and `gateway_starts` (which survives session clearing and member erasure)
//! show such a start, and then nothing is repeated. The same goes for an opt-in there
//! after an opt-out that both databases know, whatever the gateway state says.
//!
//! A server is taken for left if the previous database has a queued purge for it, or no
//! longer has what the bot itself records about it. That is no proof, so this only queues
//! the purge. The retention job purges a server only while Discord says that the bot is
//! out of it. A server that the bot left and joined again keeps the rows from before.

use std::collections::{BTreeSet, HashMap, HashSet};

use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::types::time::OffsetDateTime;
use sqlx::{Executor, PgConnection};
use two_bot_core::member_moderation::ERASED_UNBAN_REASON;

use super::{begin_member_change, confirm, purge, purge_predicates, write_receipt};
use crate::db::CutoverDb;
use crate::member_erasure::{erase_member, erase_restored_member, ErasureMode};
use crate::retention_unqueued::{self, ScanError, RESTORE_SCAN};

/// Begins the actor of every receipt that [`repeat_after_restore`] writes.
pub const ACTOR_PREFIX: &str = "restore:";

/// Held in both databases during the work, so it also tells whether they are one.
const LOCK: &str = "SELECT pg_try_advisory_lock(hashtextextended('privacy:restored', 0))";

/// Guild and member.
type Pair = (String, String);

const ALWAYS_PURGED: [&str; 7] = [
    "events",
    "members",
    "invite_snapshots",
    "community_facts",
    "event_store",
    "steam_member_games",
    "steam_member_links",
];

#[derive(Debug, thiserror::Error)]
pub enum RepeatError {
    #[error("both URLs name the same database, or this command already runs")]
    SameDatabase,
    #[error(
        "the restored database knows of later changes than the previous one. Are the URLs swapped?"
    )]
    NotLater,
    #[error(
        "a gateway has run on the restored database since the restore, or the URLs are swapped"
    )]
    GatewayRan,
    #[error("the saved gateway state in the restored database was not reset")]
    PositionNotReset,
    #[error("{0} of these changes could not be made or verified")]
    Unconfirmed(usize),
    #[error("database error (details redacted)")]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Scan(#[from] ScanError),
}

/// How much there was to do. Never says about whom.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Repeated {
    pub opt_outs: usize,
    pub opt_ins: usize,
    pub deletions: usize,
    /// Servers whose purge the restored database did not know of.
    pub servers: usize,
    /// Receipts of `erase-member` that only the previous database has. They do not
    /// name the member, so nothing here can repeat them.
    pub operator_erasures: usize,
    /// Opt-outs that stay, although the previous database does not have them. Somebody
    /// asked for them again here, or nothing shows that they are older.
    pub kept_opt_outs: usize,
}

/// What a gateway last saved about its position.
struct Position {
    saved_at: OffsetDateTime,
    /// `verified_checkpoint` is `NULL`. A restore, an import and an erasure set it so.
    /// The next start of a gateway writes a value again.
    reset: bool,
}

#[derive(Default)]
struct Evidence {
    /// By guild and shard.
    positions: HashMap<(String, i32), Position>,
    /// When a gateway last ran here since restore or import (`gateway_starts`).
    gateway_started_at: Option<OffsetDateTime>,
    receipts: HashSet<(Pair, OffsetDateTime)>,
    /// The latest receipt of each pair.
    purged: HashMap<Pair, OffsetDateTime>,
    opted_out: HashMap<Pair, OffsetDateTime>,
    /// When the bot last saved its position. Here that was before the backup.
    bot_ran_until: Option<OffsetDateTime>,
    /// The tables that still have rows about an opted-out member.
    kept: HashMap<Pair, Vec<&'static str>>,
    /// By request ID, and whether it is completed.
    deletions: HashMap<(String, bool), Pair>,
    erasures: Vec<(String, OffsetDateTime)>,
    last_receipt_id: i64,
}

impl Evidence {
    async fn read(db: &CutoverDb) -> Result<Self, sqlx::Error> {
        let mut tx = db.pool().begin().await?;
        tx.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await?;
        let mut evidence = Self::default();
        // As JSON, because a database from before migration 0509 lacks the column.
        let positions: Vec<(String, i32, OffsetDateTime, bool)> = sqlx::query_as(
            "SELECT guild_id, shard_id, updated_at,
                    (to_jsonb(saved) ->> 'verified_checkpoint') IS NULL
             FROM gateway_sessions AS saved",
        )
        .fetch_all(&mut *tx)
        .await?;
        evidence.positions = positions
            .into_iter()
            .map(|(guild, shard, saved_at, reset)| ((guild, shard), Position { saved_at, reset }))
            .collect();
        // Tolerate databases from before migration 0519.
        let has_starts: bool = sqlx::query_scalar(
            "SELECT to_regclass(format('%I.gateway_starts', current_schema())) IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await?;
        if has_starts {
            evidence.gateway_started_at =
                sqlx::query_scalar("SELECT started_at FROM gateway_starts LIMIT 1")
                    .fetch_optional(&mut *tx)
                    .await?;
        }
        let receipts: Vec<(String, String, String, OffsetDateTime)> = sqlx::query_as(
            "SELECT guild_id, member_id, actor, opted_out_at FROM privacy_opt_out_audit",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (guild, member, actor, at) in receipts {
            let pair = (guild, member);
            let latest = evidence.purged.entry(pair.clone()).or_insert(at);
            *latest = at.max(*latest);
            if !actor.starts_with(ACTOR_PREFIX) {
                evidence.receipts.insert((pair, at));
            }
        }
        let opted_out: Vec<(String, String, OffsetDateTime)> =
            sqlx::query_as("SELECT guild_id, member_id, opted_out_at FROM privacy_opt_outs")
                .fetch_all(&mut *tx)
                .await?;
        evidence.opted_out = opted_out
            .into_iter()
            .map(|(guild, member, at)| ((guild, member), at))
            .collect();
        evidence.bot_ran_until = sqlx::query_scalar("SELECT max(updated_at) FROM gateway_sessions")
            .fetch_one(&mut *tx)
            .await?;
        for pair in evidence.opted_out.keys() {
            let kept = held(&mut tx, pair, |table| !ALWAYS_PURGED.contains(&table)).await?;
            evidence.kept.insert(pair.clone(), kept);
        }
        let deletions: Vec<(String, bool, String, String)> = sqlx::query_as(
            "SELECT request_id, status = 'completed', guild_id, user_id
             FROM retention_deletion_requests",
        )
        .fetch_all(&mut *tx)
        .await?;
        evidence.deletions = deletions
            .into_iter()
            .map(|(id, completed, guild, member)| ((id, completed), (guild, member)))
            .collect();
        evidence.erasures = sqlx::query_as("SELECT actor, erased_at FROM member_erasure_audit")
            .fetch_all(&mut *tx)
            .await?;
        evidence.last_receipt_id =
            sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM privacy_opt_out_audit")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(evidence)
    }

    /// Whether somebody asked for the opt-out again in this restored database. Its time is
    /// then later than every receipt and than the position from the backup, see `confirm`.
    fn asked_again(&self, pair: &Pair) -> bool {
        let known = self.purged.get(pair).max(self.bot_ran_until.as_ref());
        self.opted_out
            .get(pair)
            .is_some_and(|since| Some(since) > known)
    }
}

/// The bot writes these for a server that it is in. What an operator does about a server
/// that it has left, such as an erasure or a setting, writes to other tables.
const WRITTEN_BY_THE_BOT: [&str; 2] = ["members", "events"];

/// The bot writes these only for a server that it is in, but a late capture can come after
/// the purge. So captures show that the bot was there, and not that it still is.
const CAPTURES: &str = "event_store";

/// `erase-member` writes these, also for a server that the bot has left.
const WRITTEN_BY_ERASURES: &str = "music_member_erasure_fences";

struct Servers {
    db: CutoverDb,
    /// Which tables have rows that a purge would delete.
    held: HashMap<String, HashSet<String>>,
    /// Since when a purge is queued.
    queued: HashMap<String, OffsetDateTime>,
}

enum Departure {
    Left,
    Kept,
    Compare,
}

/// Read all ambiguous servers together. Even without a guild index this needs
/// one scan of the table. Row digests have a fixed width and arrive in key
/// order within each server, so memory grows only with the number of servers.
async fn fingerprints(
    db: &CutoverDb,
    table: &'static str,
    sql: &'static str,
    guilds: &[String],
) -> Result<HashMap<String, [u8; 32]>, ScanError> {
    let mut tx = db.pool().begin_with("BEGIN READ ONLY").await?;
    sqlx::raw_sql(RESTORE_SCAN).execute(&mut *tx).await?;
    let mut hashes: HashMap<String, Sha256> = HashMap::new();
    let mut rows = sqlx::query_as::<_, (String, Vec<u8>)>(sql)
        .bind(guilds)
        .fetch(&mut *tx);
    while let Some((guild, digest)) = rows
        .try_next()
        .await
        .map_err(|e| ScanError::reading(table, e))?
    {
        hashes.entry(guild).or_default().update(digest);
    }
    drop(rows);
    tx.commit().await?;
    Ok(hashes
        .into_iter()
        .map(|(guild, hash)| (guild, hash.finalize().into()))
        .collect())
}

impl Servers {
    async fn read(db: &CutoverDb) -> Result<Self, RepeatError> {
        let queued: Vec<(String, OffsetDateTime)> =
            sqlx::query_as("SELECT guild_id, enqueued_at FROM retention_guild_purge_queue")
                .fetch_all(db.pool())
                .await?;
        Ok(Self {
            db: db.clone(),
            held: retention_unqueued::tables_by_server(db.pool()).await?,
            queued: queued.into_iter().collect(),
        })
    }

    fn departure(&self, guild: &str, restored: &HashSet<String>) -> Departure {
        if self.queued.contains_key(guild) {
            return Departure::Left;
        }
        let Some(kept) = self.held.get(guild) else {
            return Departure::Left;
        };
        let has_bot_rows =
            |tables: &HashSet<String>| WRITTEN_BY_THE_BOT.iter().any(|t| tables.contains(*t));
        if has_bot_rows(kept) {
            return Departure::Kept;
        }
        let only_fences = kept.iter().all(|t| t == WRITTEN_BY_ERASURES);
        if !only_fences && !has_bot_rows(restored) && !restored.contains(CAPTURES) {
            return Departure::Kept;
        }
        // A staff setting can appear or disappear without the bot leaving.
        if has_bot_rows(restored)
            || [CAPTURES, WRITTEN_BY_ERASURES]
                .iter()
                .any(|table| kept.contains(*table) != restored.contains(*table))
        {
            return Departure::Left;
        }

        Departure::Compare
    }

    /// The servers whose purge `restored` still has to know of, and since when it has an
    /// earlier one queued. The bot came back after that one, and left again.
    async fn left_in(
        &self,
        restored: &CutoverDb,
    ) -> Result<Vec<(String, Option<OffsetDateTime>)>, RepeatError> {
        let here = Self::read(restored).await?;
        let mut left: Vec<_> = here
            .queued
            .iter()
            .filter(|(guild, since)| self.queued.get(*guild) > Some(since))
            .map(|(guild, since)| (guild.clone(), Some(*since)))
            .collect();
        let mut compare = Vec::new();
        for (guild, tables) in &here.held {
            if here.queued.contains_key(guild) {
                continue;
            }
            match self.departure(guild, tables) {
                Departure::Left => left.push((guild.clone(), None)),
                Departure::Kept => {}
                Departure::Compare => compare.push(guild),
            }
        }
        let mut changed = HashSet::new();
        for (table, sql) in [
            (
                CAPTURES,
                "SELECT guild_id, sha256(record_send(c)) FROM event_store c
                 WHERE guild_id = ANY($1) ORDER BY id",
            ),
            (
                WRITTEN_BY_ERASURES,
                "SELECT guild_id, sha256(record_send(f)) FROM music_member_erasure_fences f
                 WHERE guild_id = ANY($1) ORDER BY guild_id, member_key",
            ),
        ] {
            let guilds: Vec<_> = compare
                .iter()
                .copied()
                .filter(|guild| here.held[*guild].contains(table))
                .cloned()
                .collect();
            if guilds.is_empty() {
                continue;
            }
            let source = fingerprints(&self.db, table, sql, &guilds).await?;
            let copy = fingerprints(restored, table, sql, &guilds).await?;
            changed.extend(
                guilds
                    .into_iter()
                    .filter(|guild| source.get(guild) != copy.get(guild)),
            );
        }
        left.extend(changed.into_iter().map(|guild| (guild, None)));
        Ok(left)
    }

    /// Queue the purges that `restored` still has to know of, with the deadline that they
    /// had. Returns how many.
    async fn queue_in(&self, restored: &CutoverDb) -> Result<usize, RepeatError> {
        let left = self.left_in(restored).await?;
        if left.is_empty() {
            return Ok(0);
        }
        // Verify the stored rows after all triggers have run. Even a successful INSERT
        // can leave no entry, or a deadline different from the one we supplied.
        let mut tx = restored.pool().begin().await?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        let known_ids: Vec<String> = if left.iter().any(|(_, earlier)| earlier.is_some()) {
            sqlx::query_scalar(
                "SELECT to_jsonb(q) ->> 'removal_id' FROM retention_guild_purge_queue q
                 WHERE to_jsonb(q) ->> 'removal_id' IS NOT NULL",
            )
            .fetch_all(&mut *tx)
            .await?
        } else {
            Vec::new()
        };
        let enqueued_at = |guild: &String| self.queued.get(guild).copied().unwrap_or(now);
        for (guild, earlier) in &left {
            if let Some(since) = earlier {
                // Keep the return and the replacement atomic, even if a trigger refuses
                // the new entry. A retry still needs the old server and removal ID.
                let id: Option<String> = sqlx::query_scalar(
                    "SELECT to_jsonb(q) ->> 'removal_id' FROM retention_guild_purge_queue q
                     WHERE guild_id = $1 AND enqueued_at = $2 FOR UPDATE",
                )
                .bind(guild)
                .bind(since)
                .fetch_one(&mut *tx)
                .await?;
                let late = late_and_uncounted(&self.db, id, *since, &known_ids).await?;
                sqlx::query(
                    "UPDATE retention_guild_purge_queue
                     SET guild_id = CASE WHEN $2 THEN 'returned:late:' ELSE 'returned:in-time:' END
                         || gen_random_uuid() WHERE guild_id = $1",
                )
                .bind(guild)
                .bind(late)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
                 VALUES ($1, $2) ON CONFLICT (guild_id) DO NOTHING",
            )
            .bind(guild)
            .bind(enqueued_at(guild))
            .execute(&mut *tx)
            .await?;
        }
        let queued: HashMap<String, OffsetDateTime> =
            sqlx::query_as("SELECT guild_id, enqueued_at FROM retention_guild_purge_queue")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
        let missing = left
            .iter()
            .filter(|(guild, _)| queued.get(guild) != Some(&enqueued_at(guild)))
            .count();
        if missing > 0 {
            return Err(RepeatError::Unconfirmed(missing));
        }
        tx.commit().await?;
        Ok(left.len())
    }
}

/// A native copy keeps the removal ID. An archive keeps only the enqueue time.
/// Ask the source at replacement time so a breach already counted there stays settled.
async fn late_and_uncounted(
    previous: &CutoverDb,
    id: Option<String>,
    since: OffsetDateTime,
    known_ids: &[String],
) -> Result<bool, sqlx::Error> {
    let has_checks: bool = sqlx::query_scalar(
        "SELECT to_regclass(format('%I.retention_purge_checks', current_schema())) IS NOT NULL",
    )
    .fetch_one(previous.pool())
    .await?;
    let checks = if has_checks {
        "SELECT removal_id::text AS id, due_at, overdue_alerted FROM retention_purge_checks"
    } else {
        "SELECT NULL AS id, NULL::timestamptz AS due_at, FALSE AS overdue_alerted WHERE FALSE"
    };
    // A return refused by the queue can survive only in the checks. Prefer an
    // exact ID match even when another server was removed at the same instant,
    // and never borrow a marker whose removal ID belongs to a different row here.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH returns AS (
             SELECT id, overdue_alerted IS NOT TRUE AND
                        CASE WHEN guild_id IS NULL THEN due_at = '-infinity'
                             ELSE starts_with(guild_id, 'returned:late:') END AS late
             FROM ({checks}) AS checks
             FULL JOIN (SELECT to_jsonb(queue) ->> 'removal_id' AS id, guild_id, enqueued_at
                        FROM retention_guild_purge_queue AS queue) AS queue USING (id)
             WHERE id = $1
                OR (enqueued_at = $2 AND (id IS NULL OR NOT (id = ANY($3))))
         )
         SELECT COALESCE(bool_or(late) FILTER (WHERE id = $1), bool_or(late), FALSE)
         FROM returns"
    )))
    .bind(id)
    .bind(since)
    .bind(known_ids)
    .fetch_one(previous.pool())
    .await
}

struct OptOut {
    pair: Pair,
    /// Since when the member is opted out, unless they opted in again.
    since: Option<OffsetDateTime>,
    asked_again: bool,
    kept: Vec<&'static str>,
}

#[derive(Default)]
struct Work {
    opt_outs: Vec<OptOut>,
    opt_ins: Vec<Pair>,
    deletions: Vec<Pair>,
    /// Only counted, see [`Repeated::kept_opt_outs`].
    kept_opt_outs: usize,
}

impl Work {
    fn len(&self) -> usize {
        self.opt_outs.len() + self.opt_ins.len() + self.deletions.len()
    }

    async fn left_in(restored: &CutoverDb, previous: &Evidence) -> Result<Self, RepeatError> {
        let here = Evidence::read(restored).await?;
        let newer_here = here.deletions.keys().any(|(id, completed)| {
            *completed && previous.deletions.contains_key(&(id.clone(), false))
        });
        if newer_here || !here.receipts.is_subset(&previous.receipts) {
            return Err(RepeatError::NotLater);
        }
        gateway_has_run(&here, previous)?;
        let mut work = Self::default();
        let known: BTreeSet<&Pair> = previous
            .purged
            .keys()
            .chain(previous.opted_out.keys())
            .chain(here.opted_out.keys())
            .collect();
        for pair in known {
            let opted_out = previous.opted_out.get(pair).copied();
            let here_since = here.opted_out.get(pair);
            let asked_again = here.asked_again(pair);
            let purged = previous.purged.get(pair);
            let kept = previous.kept.get(pair).cloned().unwrap_or_default();
            let not_kept = |table: &str| !kept.contains(&table);
            let purge = purged > here.purged.get(pair)
                || opted_out.is_some()
                    && (here_since.is_none()
                        || !held(&mut *restored.pool().acquire().await?, pair, not_kept)
                            .await?
                            .is_empty());
            if purge {
                work.opt_outs.push(OptOut {
                    pair: pair.clone(),
                    since: opted_out,
                    asked_again,
                    kept,
                });
            }
            if opted_out.is_none() && here_since.is_some() {
                if asked_again || purged.is_none() {
                    work.kept_opt_outs += 1;
                } else if !purge {
                    // The previous database knows this opt-out and no longer has it.
                    work.opt_ins.push(pair.clone());
                }
            }
        }
        let missing: BTreeSet<&Pair> = previous
            .deletions
            .iter()
            .filter(|(request, _)| !here.deletions.contains_key(*request))
            .map(|(_, pair)| pair)
            .collect();
        for pair in missing {
            let rows = erase_member(restored.pool(), &pair.0, &pair.1, ErasureMode::DryRun).await?;
            // The rows of a temporary ban stay, but not the staff's words in them.
            let staff_words: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM moderation_scheduled_unbans
                  WHERE guild_id = $1 AND user_id = $2 AND reason <> $3)",
            )
            .bind(&pair.0)
            .bind(&pair.1)
            .bind(ERASED_UNBAN_REASON)
            .fetch_one(restored.pool())
            .await?;
            if staff_words
                || rows.iter().any(|table| table.rows > 0)
                || sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM giveaway_draws
                     WHERE guild_id = $1 AND (winner_ids ? $2 OR reroll_kind = 'single:' || $2))",
                )
                .bind(&pair.0)
                .bind(&pair.1)
                .fetch_one(restored.pool())
                .await?
            {
                work.deletions.push(pair.clone());
            }
        }
        Ok(work)
    }
}

/// Fails if a gateway has started on the restored database since the restore. It records
/// `gateway_starts` on boot, checkpoint, and session clear, and saves its position before
/// answering commands. `gateway_starts` survives session clearing and member erasure, and
/// only restore or import removes it. Checks definite `GatewayRan` evidence before the
/// `PositionNotReset` fallback.
fn gateway_has_run(here: &Evidence, previous: &Evidence) -> Result<(), RepeatError> {
    let later = |(key, position): (&(String, i32), &Position)| {
        let before = previous.positions.get(key);
        before.is_some_and(|before| position.saved_at > before.saved_at)
    };
    if here.positions.iter().any(later) {
        return Err(RepeatError::GatewayRan);
    }
    let previous_at = previous
        .positions
        .values()
        .map(|position| position.saved_at)
        .chain(previous.gateway_started_at)
        .max();
    if here
        .gateway_started_at
        .is_some_and(|at| previous_at.is_some_and(|before| at > before))
    {
        return Err(RepeatError::GatewayRan);
    }
    let later_opt_in = previous.opted_out.iter().any(|(pair, since)| {
        let purged = previous.purged.get(pair);
        purged >= Some(since)
            && !here.opted_out.contains_key(pair)
            && here.purged.get(pair) >= purged
    });
    if later_opt_in {
        return Err(RepeatError::GatewayRan);
    }
    if here.gateway_started_at.is_some() || here.positions.values().any(|position| !position.reset)
    {
        return Err(RepeatError::PositionNotReset);
    }
    Ok(())
}

/// Which of the `asked` purge tables have rows that an opt-out would delete.
async fn held(
    connection: &mut PgConnection,
    (guild, member): &Pair,
    asked: impl Fn(&str) -> bool,
) -> Result<Vec<&'static str>, sqlx::Error> {
    let mut held = Vec::new();
    for (table, predicate) in purge_predicates()? {
        let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {predicate})");
        if asked(table)
            && sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(guild)
                .bind(member)
                .fetch_one(&mut *connection)
                .await?
        {
            held.push(table);
        }
    }
    Ok(held)
}

/// Purge whatever the restored choice is, and leave the latest choice.
async fn repeat_opt_out(
    db: &CutoverDb,
    OptOut {
        pair,
        since,
        asked_again,
        kept,
    }: &OptOut,
    actor: &str,
) -> Result<(), sqlx::Error> {
    let (guild, member) = pair;
    let mut predicates = purge_predicates()?;
    predicates.retain(|(table, _)| !kept.contains(table));
    let mut tx = begin_member_change(db, guild, member).await?;
    purge(&mut tx, guild, member, &predicates).await?;
    write_receipt(&mut tx, guild, member, actor).await?;
    if *asked_again {
        // Later than the new receipt too.
        confirm(&mut tx, guild, member).await?;
        return tx.commit().await;
    }
    sqlx::query("DELETE FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2")
        .bind(guild)
        .bind(member)
        .execute(&mut *tx)
        .await?;
    if let Some(since) = since {
        // Nobody has asked for it again here, so it is not later than the receipt.
        sqlx::query(
            "INSERT INTO privacy_opt_outs (guild_id, member_id, opted_out_at)
             SELECT $1, $2, LEAST($3, max(opted_out_at)) FROM privacy_opt_out_audit
             WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(guild)
        .bind(member)
        .bind(since)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

async fn lock(connection: &mut PgConnection) -> Result<(), RepeatError> {
    if sqlx::query_scalar(LOCK).fetch_one(connection).await? {
        Ok(())
    } else {
        Err(RepeatError::SameDatabase)
    }
}

/// Repeat in `restored` what `previous` shows, then check that nothing is left. It takes
/// the choices in `previous` for the latest, so it refuses once a gateway has started on
/// `restored`. Until then, a second run finds nothing more to do.
pub async fn repeat_after_restore(
    restored: &CutoverDb,
    previous: &CutoverDb,
    mode: ErasureMode<'_>,
) -> Result<Repeated, RepeatError> {
    let mut locks = [
        restored.pool().acquire().await?.detach(),
        previous.pool().acquire().await?.detach(),
    ];
    let result = async {
        for connection in &mut locks {
            lock(connection).await?;
        }
        repeat(restored, previous, mode).await
    }
    .await;
    // Otherwise the server keeps the lock until it notices that the connection is gone.
    for connection in &mut locks {
        let _ = connection.execute("SELECT pg_advisory_unlock_all()").await;
    }
    result
}

async fn repeat(
    restored: &CutoverDb,
    previous: &CutoverDb,
    mode: ErasureMode<'_>,
) -> Result<Repeated, RepeatError> {
    let evidence = Evidence::read(previous).await?;
    let servers = Servers::read(previous).await?;
    let work = Work::left_in(restored, &evidence).await?;
    let mut repeated = Repeated {
        opt_outs: work.opt_outs.len(),
        opt_ins: work.opt_ins.len(),
        deletions: work.deletions.len(),
        servers: 0,
        operator_erasures: 0,
        kept_opt_outs: work.kept_opt_outs,
    };
    if let ErasureMode::Execute { actor } = mode {
        let actor = format!("{ACTOR_PREFIX}{actor}");
        // A rollback import later brings the receipts of `previous` with their IDs.
        sqlx::query(
            "SELECT setval(id::regclass, GREATEST($1, nextval(id::regclass)))
             FROM pg_get_serial_sequence('privacy_opt_out_audit', 'id') AS id",
        )
        .bind(evidence.last_receipt_id)
        .execute(restored.pool())
        .await?;
        // The members' rows show which servers were left, so the servers come first. If one
        // cannot be queued, no member may go.
        repeated.servers = servers.queue_in(restored).await?;
        // One that fails is still there in the check below.
        for (guild, member) in &work.deletions {
            let mode = ErasureMode::Execute { actor: &actor };
            let _ = erase_restored_member(restored.pool(), guild, member, mode).await;
        }
        for opt_out in &work.opt_outs {
            let _ = repeat_opt_out(restored, opt_out, &actor).await;
        }
        for (guild, member) in &work.opt_ins {
            let _ = super::opt_back_in(restored, guild, member).await;
        }
        // A repeated choice can be the first row about a server here. That row stays, so if
        // this fails, the next run finds the server again.
        if work.len() > 0 {
            repeated.servers += servers.queue_in(restored).await?;
        }
        let left = Work::left_in(restored, &evidence).await?.len();
        if left > 0 {
            return Err(RepeatError::Unconfirmed(left));
        }
    } else {
        repeated.servers = servers.left_in(restored).await?.len();
    }
    let here = Evidence::read(restored).await?.erasures;
    repeated.operator_erasures = evidence
        .erasures
        .iter()
        .filter(|receipt| !here.contains(receipt))
        .count();
    Ok(repeated)
}
