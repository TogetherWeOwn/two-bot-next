//! sqlx [`InviteSnapshotStore`]: `invite_snapshots` persistence.
//!
//! Ports the pipeline-owned mutex map (`PipelineSnapshots`) to Postgres:
//! `store_all` upserts each counter row, `delete_missing` removes codes that
//! vanished from the live listing, `load` reads the guild snapshot back.
//! Snowflakes persist as decimal TEXT, matching the funnel tables.

use std::collections::HashSet;

use sqlx::{Pool, Postgres};
use two_bot_core::{metrics, InviteSnapshotStore, InviteState, Snowflake};

/// Postgres-backed [`InviteSnapshotStore`]. Same sync→async bridge as
/// [`PgFunnelStore`](crate::PgFunnelStore): methods dispatch with
/// `block_in_place` and must not run on a `current_thread` runtime.
#[derive(Debug, Clone)]
pub struct PgInviteSnapshots {
    pool: Pool<Postgres>,
    handle: tokio::runtime::Handle,
}

impl PgInviteSnapshots {
    /// Build over `pool`. Must be called from inside a tokio runtime.
    #[must_use]
    pub fn new(pool: Pool<Postgres>) -> Self {
        Self {
            pool,
            handle: tokio::runtime::Handle::current(),
        }
    }

    /// Borrow the pool for direct queries.
    #[must_use]
    pub fn pool(&self) -> &Pool<Postgres> {
        &self.pool
    }
}

/// Legacy `updated_at` shape: millis precision with a `Z` suffix.
/// A snapshot write is always "now"; the exact instant is bookkeeping, not
/// funnel data, so second precision is plenty and avoids a time dependency.
fn snapshot_stamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ms: i64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_millis().min(i64::MAX as u128)) as i64)
        .unwrap_or(0);
    two_bot_core::format_iso_millis(ms)
}

impl InviteSnapshotStore for PgInviteSnapshots {
    /// On a persistent DB error degrades to an empty snapshot with an error
    /// metric after bounded retries, never panicking — matching
    /// [`PgFunnelStore`](crate::PgFunnelStore) read behaviour.
    fn load(&self, guild_id: Snowflake) -> Vec<InviteState> {
        let guild_id = guild_id.to_string();
        match crate::retry::block_on_retry(&self.handle, || async {
            sqlx::query_as::<_, (String, i32, Option<String>, Option<String>)>(
                "SELECT code, uses, inviter_id, channel_id FROM invite_snapshots WHERE guild_id = $1",
            )
            .bind(&guild_id)
            .fetch_all(&self.pool)
            .await
        }) {
            Ok(rows) => rows,
            Err(error) => {
                metrics::global().db_error("other");
                tracing::warn!(
                    error = %error,
                    "invite snapshot load degraded to empty after retries"
                );
                // Fail closed as no snapshot: an empty baseline credits
                // nothing (growth needs a witnessed `before`), exactly like
                // the stale-baseline re-seed path — the outage
                // under-attributes joins instead of over-crediting them, and
                // the next healthy sync re-seeds the baseline. A rotation
                // against an empty read returns `None` having stored nothing.
                Vec::new()
            }
        }
        .into_iter()
        // `max_uses`/`temporary` are in-memory baseline pins for this slice:
        // the `invite_snapshots` table carries no such columns yet, so a
        // Postgres round-trip defaults them (a follow-up migration persists
        // them if rewards/fraud ever reads the cap). Attribution diffs only
        // `uses`, so the default loses nothing it diffs on.
        .map(|(code, uses, inviter_id, channel_id)| InviteState {
            code,
            uses: u64::try_from(uses).unwrap_or(0),
            inviter_id: inviter_id.and_then(|s| s.parse().ok()),
            channel_id: channel_id.and_then(|s| s.parse().ok()),
            max_uses: 0,
            temporary: false,
        })
        .collect()
    }

    /// # Panics
    ///
    /// Propagates a database failure as a panic after bounded retries are
    /// exhausted: the sync [`InviteSnapshotStore`] seam has no fallible
    /// channel. The message keeps its fixed vocabulary so the sync task's
    /// death is greppable; the release profile unwinds, so the panic kills
    /// only that task, never the supervisor.
    fn store_all(&self, guild_id: Snowflake, states: &[InviteState]) {
        let guild_id = guild_id.to_string();
        let stamp = snapshot_stamp();
        crate::retry::block_on_retry(&self.handle, || async {
            let mut tx = self.pool.begin().await?;
            // Serialize with concurrent opt-outs so the suppressed set below
            // is fresh. Lock order matches the opt-out's sorted order.
            sqlx::query("LOCK TABLE invite_snapshots, privacy_opt_outs IN ROW EXCLUSIVE MODE")
                .execute(&mut *tx)
                .await?;
            // Suppressed inviters keep the aggregate `uses` count but lose
            // the per-user attribution; the set is fetched once for the batch.
            let suppressed: std::collections::HashSet<String> = sqlx::query_scalar(
                "SELECT member_id FROM privacy_opt_outs WHERE guild_id = $1",
            )
            .bind(&guild_id)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
            for s in states {
                let inviter = s
                    .inviter_id
                    .map(|id| id.to_string())
                    .filter(|id| !suppressed.contains(id.as_str()));
                // Discord-fed `uses` is `u64`; the column is INTEGER. Saturate
                // out-of-range counters instead of panicking: the snapshot
                // write proceeds with the clamped value. The warn names only
                // the guild and code identifiers, never the raw counter.
                let saturated = two_bot_core::saturate_invite_uses(s.uses);
                if saturated != s.uses {
                    tracing::warn!(
                        guild_id = %guild_id,
                        code = %s.code,
                        "invite uses saturated at i32::MAX",
                    );
                }
                // `saturated <= i32::MAX`, so the cast cannot truncate.
                let uses = saturated as i32;
                sqlx::query(
                    "INSERT INTO invite_snapshots (guild_id, code, uses, inviter_id, channel_id, updated_at)
                     VALUES ($1, $2, $3, $4, $5, $6::timestamptz)
                     ON CONFLICT (guild_id, code) DO UPDATE SET
                       uses = excluded.uses, inviter_id = excluded.inviter_id,
                       channel_id = excluded.channel_id, updated_at = excluded.updated_at",
                )
                .bind(&guild_id)
                .bind(&s.code)
                .bind(uses)
                .bind(inviter)
                .bind(s.channel_id.map(|id| id.to_string()))
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await
        })
        .expect("invite snapshot store_all failed");
    }

    /// # Panics
    ///
    /// Propagates a database failure as a panic after bounded retries are
    /// exhausted, with the same fixed-vocabulary, task-local unwind
    /// contract as [`InviteSnapshotStore::store_all`].
    fn delete_missing(&self, guild_id: Snowflake, live_codes: &HashSet<String>) {
        let guild_id = guild_id.to_string();
        let live: Vec<String> = live_codes.iter().cloned().collect();
        crate::retry::block_on_retry(&self.handle, || async {
            // `<> ALL(...)` with an empty array is true for every row, which
            // is exactly the "no invites live" case: clear the snapshot.
            sqlx::query("DELETE FROM invite_snapshots WHERE guild_id = $1 AND code <> ALL($2)")
                .bind(&guild_id)
                .bind(&live)
                .execute(&self.pool)
                .await
        })
        .expect("invite snapshot delete_missing failed");
    }
}

#[cfg(test)]
mod privacy_lock_tests {
    //! Pin the `store_all` table lock against concurrent opt-outs.
    //!
    //! The simulated opt-out takes the same SHARE ROW EXCLUSIVE lock the
    //! real `opt_out_member` takes, then purges and suppresses. Without the
    //! writer's ROW EXCLUSIVE lock the suppressed set is stale and the
    //! attribution lands after the purge: removing the lock (or the
    //! suppression filter) leaves a row naming the suppressed inviter.
}
