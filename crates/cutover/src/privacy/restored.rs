//! What members asked for after a backup was made, repeated in the database that the
//! backup brought back.
//!
//! The evidence is the previous database, the one in use until the restore. It is
//! only read, in one read-only transaction, and nothing from it is stored or printed.
//! An opt-out purge needs repeating if the previous database has a later receipt for
//! it, also if the member opted in again since. A suppression row alone does not say
//! so: an import brings one without the purge, and
//! [`opt_out_member`](super::opt_out_member) deletes nothing if there is one.

use std::collections::{BTreeSet, HashMap, HashSet};

use sqlx::types::time::OffsetDateTime;
use sqlx::{Executor, PgConnection};

use super::{begin_member_change, purge, purge_predicates, write_receipt};
use crate::db::CutoverDb;
use crate::member_erasure::{erase_member, ErasureMode};

/// Begins the actor of every receipt that [`repeat_after_restore`] writes.
pub const ACTOR_PREFIX: &str = "restore:";

/// Held in both databases during the work, so it also tells whether they are one.
const LOCK: &str = "SELECT pg_try_advisory_lock(hashtextextended('privacy:restored', 0))";

/// Guild and member.
type Pair = (String, String);

#[derive(Debug, thiserror::Error)]
pub enum RepeatError {
    #[error("both URLs name the same database, or this command already runs")]
    SameDatabase,
    #[error(
        "the restored database knows of later changes than the previous one. Are the URLs swapped?"
    )]
    NotLater,
    #[error("{0} of these changes could not be made or verified")]
    Unconfirmed(usize),
    #[error("database error (details redacted)")]
    Database(#[from] sqlx::Error),
}

/// How much there was to do. Never says about whom.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Repeated {
    pub opt_outs: usize,
    pub opt_ins: usize,
    pub deletions: usize,
    /// Receipts of `erase-member` that only the previous database has. They do not
    /// name the member, so nothing here can repeat them.
    pub operator_erasures: usize,
}

#[derive(Default)]
struct Evidence {
    receipts: HashSet<(Pair, OffsetDateTime)>,
    /// The latest receipt of each pair.
    purged: HashMap<Pair, OffsetDateTime>,
    opted_out: HashMap<Pair, OffsetDateTime>,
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
}

#[derive(Default)]
struct Work {
    /// Since when the member is opted out, unless they opted in again.
    opt_outs: Vec<(Pair, Option<OffsetDateTime>)>,
    opt_ins: Vec<Pair>,
    deletions: Vec<Pair>,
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
            let purged = previous.purged.get(pair);
            let purge = purged > here.purged.get(pair)
                || opted_out.is_some()
                    && (here_since.is_none() || holds_rows(restored, pair).await?);
            if purge {
                work.opt_outs.push((pair.clone(), opted_out));
            } else if opted_out.is_none() && here_since.is_some_and(|since| purged >= Some(since)) {
                // The previous database knows this opt-out and no longer has it.
                work.opt_ins.push(pair.clone());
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
            if rows.iter().any(|table| table.rows > 0) {
                work.deletions.push(pair.clone());
            }
        }
        Ok(work)
    }
}

/// Whether anything is left that an opt-out deletes.
async fn holds_rows(db: &CutoverDb, (guild, member): &Pair) -> Result<bool, sqlx::Error> {
    for (table, predicate) in purge_predicates()? {
        let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {predicate})");
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(guild)
            .bind(member)
            .fetch_one(db.pool())
            .await?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Purge whatever the restored choice is, and leave the latest choice.
async fn repeat_opt_out(
    db: &CutoverDb,
    (guild, member): &Pair,
    actor: &str,
    opted_out: Option<OffsetDateTime>,
) -> Result<(), sqlx::Error> {
    let mut tx = begin_member_change(db, guild, member).await?;
    purge(&mut tx, guild, member).await?;
    sqlx::query("DELETE FROM privacy_opt_outs WHERE guild_id = $1 AND member_id = $2")
        .bind(guild)
        .bind(member)
        .execute(&mut *tx)
        .await?;
    if let Some(since) = opted_out {
        sqlx::query(
            "INSERT INTO privacy_opt_outs (guild_id, member_id, opted_out_at) VALUES ($1, $2, $3)",
        )
        .bind(guild)
        .bind(member)
        .bind(since)
        .execute(&mut *tx)
        .await?;
    }
    write_receipt(&mut tx, guild, member, actor).await?;
    tx.commit().await
}

async fn lock(connection: &mut PgConnection) -> Result<(), RepeatError> {
    if sqlx::query_scalar(LOCK).fetch_one(connection).await? {
        Ok(())
    } else {
        Err(RepeatError::SameDatabase)
    }
}

/// Repeat in `restored` what `previous` shows, then check that nothing is left. Only
/// for the time before the gateway starts on `restored`, because it takes the choices
/// in `previous` for the latest. A second run finds nothing more to do.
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
    let work = Work::left_in(restored, &evidence).await?;
    let mut repeated = Repeated {
        opt_outs: work.opt_outs.len(),
        opt_ins: work.opt_ins.len(),
        deletions: work.deletions.len(),
        operator_erasures: 0,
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
        // One that fails is still there in the check below.
        for (guild, member) in &work.deletions {
            let mode = ErasureMode::Execute { actor: &actor };
            let _ = erase_member(restored.pool(), guild, member, mode).await;
        }
        for (pair, opted_out) in &work.opt_outs {
            let _ = repeat_opt_out(restored, pair, &actor, *opted_out).await;
        }
        for (guild, member) in &work.opt_ins {
            let _ = super::opt_back_in(restored, guild, member).await;
        }
        let left = Work::left_in(restored, &evidence).await?.len();
        if left > 0 {
            return Err(RepeatError::Unconfirmed(left));
        }
    }
    let here = Evidence::read(restored).await?.erasures;
    repeated.operator_erasures = evidence
        .erasures
        .iter()
        .filter(|receipt| !here.contains(receipt))
        .count();
    Ok(repeated)
}
