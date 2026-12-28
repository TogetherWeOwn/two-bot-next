//! sqlx store for guild settings (TOG-10096, S6 slice of TOG-9811).
//!
//! Ports the database half of legacy `src/core/settings.ts`
//! (`SettingsStore.load`, `refreshIfChanged`, `set` + audit row, all against
//! `guild_settings` / `guild_settings_audit`, migration `0330`). All
//! classification, validation, caching and poll-change partitioning live in
//! [`two_bot_core::settings`] — framework-free and unit-testable without a
//! database. This module is the thin sqlx seam: run the queries, hand rows to
//! the core cache, execute validated writes transactionally.
//!
//! Poll loop: read the transactional revision, with a row count for
//! reconciliation. When the marks move, refetch the whole small
//! table and let [`two_bot_core::settings::SettingsCache`] partition the change
//! into hot (apply live, one `setting_changed` log line each), cold (stored,
//! restart to apply), and ignored env-only/unknown rows (one log line each,
//! never applied).

use sqlx::{Executor, Pool, Postgres, Transaction};
use two_bot_core::settings::{
    validate_write, IgnoreReason, KeyChange, RefreshReport, SettingRow, SettingsSnapshot,
    ValidatedWrite, WriteAction, WriteRefusal,
};

/// Live poll view over the settings tables.
pub struct SettingsStore<'a> {
    pool: &'a Pool<Postgres>,
}

/// Committed revision and identity of the singleton row that carries it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SettingsRevision {
    pub revision: i64,
    transaction_id: i64,
}

impl<'a> SettingsStore<'a> {
    /// Borrow the pool; migrations (including `0330`–`0334`) are applied by
    /// [`crate::CutoverDb::migrate`], not here.
    #[must_use]
    pub fn new(pool: &'a Pool<Postgres>) -> Self {
        Self { pool }
    }

    /// Load rows and their revision from one MVCC snapshot. Using separate
    /// read-committed queries could label old rows with a newer revision and
    /// suppress the next refresh.
    pub async fn load_snapshot(&self) -> Result<SettingsSnapshot, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        Self::load_snapshot_in(tx).await
    }

    /// Finish a repeatable-read poll with the rows from that same snapshot.
    pub async fn load_snapshot_in(
        mut tx: Transaction<'_, Postgres>,
    ) -> Result<SettingsSnapshot, sqlx::Error> {
        let revision = sqlx::query_scalar(
            "SELECT revision FROM guild_settings_revision WHERE singleton = TRUE",
        )
        .fetch_one(&mut *tx)
        .await?;
        let rows: Vec<(String, String, serde_json::Value, i64)> =
            sqlx::query_as("SELECT guild_id, key, value, version FROM guild_settings")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(SettingsSnapshot {
            revision,
            rows: rows
                .into_iter()
                .map(|(guild_id, key, value, version)| SettingRow {
                    guild_id,
                    key,
                    value,
                    version,
                })
                .collect(),
        })
    }

    /// Per-event read: the global revision and only this guild's rows from
    /// one MVCC snapshot. Never loads another guild's settings. The supervisor
    /// keeps using `load_snapshot` for its deliberately global cache.
    pub async fn load_guild_snapshot(
        &self,
        guild_id: &str,
    ) -> Result<SettingsSnapshot, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let revision = sqlx::query_scalar(
            "SELECT revision FROM guild_settings_revision WHERE singleton = TRUE",
        )
        .fetch_one(&mut *tx)
        .await?;
        let rows: Vec<(String, String, serde_json::Value, i64)> = sqlx::query_as(
            "SELECT guild_id, key, value, version FROM guild_settings WHERE guild_id = $1",
        )
        .bind(guild_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(SettingsSnapshot {
            revision,
            rows: rows
                .into_iter()
                .map(|(guild_id, key, value, version)| SettingRow {
                    guild_id,
                    key,
                    value,
                    version,
                })
                .collect(),
        })
    }

    /// Read the revision without scanning settings rows. A restore may replay
    /// the same revision with a new transaction ID. Resolve and check access
    /// to the settings table even on this path so schema failures surface.
    pub async fn poll_revision(&self) -> Result<SettingsRevision, sqlx::Error> {
        Self::poll_revision_on(self.pool).await
    }

    pub async fn poll_revision_on(
        db: impl Executor<'_, Database = Postgres>,
    ) -> Result<SettingsRevision, sqlx::Error> {
        let (revision, transaction_id) = sqlx::query_as(
            "SELECT revision, xmin::text::bigint
             FROM guild_settings_revision WHERE singleton = TRUE
             AND NOT EXISTS (SELECT 1 FROM guild_settings WHERE FALSE)",
        )
        .fetch_one(db)
        .await?;
        Ok(SettingsRevision {
            revision,
            transaction_id,
        })
    }

    /// Read the commit-safe revision and row count in one snapshot.
    /// The revision also sees deletes, rollbacks do not advance it, and a
    /// late commit with a lower row version cannot hide behind a sequence max.
    pub async fn poll_marks(&self) -> Result<(i64, i64), sqlx::Error> {
        let (revision, rows) = self.poll_counted_revision().await?;
        Ok((revision.revision, rows))
    }

    /// Read the revision identity and count together for poll reconciliation.
    pub async fn poll_counted_revision(&self) -> Result<(SettingsRevision, i64), sqlx::Error> {
        Self::poll_counted_revision_on(self.pool).await
    }

    pub async fn poll_counted_revision_on(
        db: impl Executor<'_, Database = Postgres>,
    ) -> Result<(SettingsRevision, i64), sqlx::Error> {
        let (revision, transaction_id, rows) = sqlx::query_as(
            "SELECT revision, xmin::text::bigint, (SELECT count(*) FROM guild_settings)
             FROM guild_settings_revision WHERE singleton = TRUE",
        )
        .fetch_one(db)
        .await?;
        Ok((
            SettingsRevision {
                revision,
                transaction_id,
            },
            rows,
        ))
    }

    /// Poll marks for a scoped cache; the count must cover the same guild as
    /// `load_guild_snapshot`, not the supervisor's global row count.
    pub async fn poll_guild_marks(&self, guild_id: &str) -> Result<(i64, i64), sqlx::Error> {
        sqlx::query_as(
            "SELECT revision, (SELECT count(*) FROM guild_settings WHERE guild_id = $1)
             FROM guild_settings_revision WHERE singleton = TRUE",
        )
        .bind(guild_id)
        .fetch_one(self.pool)
        .await
    }

    /// Read a stored override only. The key guard runs before any SQL, even
    /// if a forbidden row somehow exists in the database.
    pub async fn get(
        &self,
        guild_id: &str,
        key: &str,
    ) -> Result<Option<(serde_json::Value, i64)>, SettingsWriteError> {
        validate_write(guild_id, key, None, "settings-reader")?;
        Ok(sqlx::query_as(
            "SELECT value, cas_version FROM guild_settings WHERE guild_id = $1 AND key = $2",
        )
        .bind(guild_id)
        .bind(key)
        .fetch_optional(self.pool)
        .await?)
    }

    /// Write one setting and its audit row in one transaction, bumping the
    /// global version so every process's next poll picks it up (legacy
    /// `SettingsStore.set`).
    ///
    /// Validation runs first, before any SQL: a refusal writes no row and no
    /// audit row. `None` value deletes the row, handing the key back to the
    /// environment — the documented undo path, audited like any other change.
    /// The revision-row lock precedes the old-value read, including for absent
    /// keys. The schema takes the same lock before every settings statement,
    /// so audit transitions and poll revisions follow commit order.
    ///
    /// Returns the validated write so the caller can log it by class (cold
    /// writes need a restart before consumers pick them up).
    pub async fn set(
        &self,
        guild_id: &str,
        key: &str,
        value: Option<serde_json::Value>,
        actor: &str,
    ) -> Result<ValidatedWrite, SettingsWriteError> {
        self.set_if_version(guild_id, key, value, actor, None)
            .await
            .map(|(validated, _)| validated)
    }

    /// Compare under the same revision-row lock used by every settings writer.
    /// Zero expects an absent override. None retains legacy unconditional saves.
    /// Negative CAS tokens are separate from copyable legacy row versions; old
    /// nonnegative tokens never match an existing override after migration 0334.
    /// Returns the committed CAS token (zero after delete), without a value.
    pub async fn set_if_version(
        &self,
        guild_id: &str,
        key: &str,
        value: Option<serde_json::Value>,
        actor: &str,
        expected_version: Option<i64>,
    ) -> Result<(ValidatedWrite, i64), SettingsWriteError> {
        let validated = validate_write(guild_id, key, value, actor)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "SELECT revision FROM guild_settings_revision WHERE singleton = TRUE FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await?;

        let previous: Option<(serde_json::Value, i64)> = sqlx::query_as(
            "SELECT value, cas_version FROM guild_settings WHERE guild_id = $1 AND key = $2",
        )
        .bind(guild_id)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;

        if expected_version.is_some_and(|expected| match previous.as_ref() {
            None => expected != 0,
            Some((_, version)) => expected == 0 || expected != *version,
        }) {
            tx.rollback().await?;
            return Err(SettingsWriteError::VersionConflict);
        }

        let catalogue_changed = key == "TWO_SELF_ROLE_PANELS"
            && match &validated.action {
                WriteAction::Upsert(next) => {
                    previous.as_ref().map(|(value, _)| value) != Some(next)
                }
                WriteAction::Delete => previous.is_some(),
            };
        if catalogue_changed {
            let (unfinished,): (bool,) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM self_role_audit a WHERE guild_id=$1 AND (
                 outcome='processing' OR exchange_pending
                 OR (outcome='rejected' AND code='superseded_by_later_event' AND NOT repair_complete
                     AND (added_role_ids <> '[]' OR removed_role_ids <> '[]'
                          OR attempted_added_role_ids <> '[]' OR attempted_removed_role_ids <> '[]'
                          OR compensated_added_role_ids <> '[]' OR compensated_removed_role_ids <> '[]'
                          OR unresolved_added_role_ids <> '[]' OR unresolved_removed_role_ids <> '[]'))
                 OR EXISTS (SELECT 1 FROM self_role_exchanges e WHERE e.event_id=a.event_id AND e.retired_at IS NULL)
                 OR EXISTS (SELECT 1 FROM self_role_exchange_baselines b WHERE b.event_id=a.event_id AND b.legacy_pending)))",
            )
            .bind(guild_id)
            .fetch_one(&mut *tx)
            .await?;
            if unfinished {
                tx.rollback().await?;
                return Err(SettingsWriteError::SelfRoleRecoveryPending);
            }
        }

        let version = match &validated.action {
            WriteAction::Delete => {
                sqlx::query("DELETE FROM guild_settings WHERE guild_id = $1 AND key = $2")
                    .bind(guild_id)
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
                0
            }
            WriteAction::Upsert(value) => {
                sqlx::query_scalar(
                    "INSERT INTO guild_settings (guild_id, key, value, updated_at, updated_by)
                     VALUES ($1, $2, $3, now(), $4)
                     ON CONFLICT (guild_id, key) DO UPDATE
                       SET value = EXCLUDED.value,
                           version = EXCLUDED.version,
                           updated_at = EXCLUDED.updated_at,
                           updated_by = EXCLUDED.updated_by
                     RETURNING cas_version",
                )
                .bind(guild_id)
                .bind(key)
                .bind(value)
                .bind(&validated.actor)
                .fetch_one(&mut *tx)
                .await?
            }
        };

        let old_json = previous.map(|(v, _)| v);
        let new_json = match &validated.action {
            WriteAction::Upsert(value) => Some(value.clone()),
            WriteAction::Delete => None,
        };
        sqlx::query(
            "INSERT INTO guild_settings_audit (guild_id, key, old_value, new_value, actor, at)
             VALUES ($1, $2, $3, $4, $5, now())",
        )
        .bind(guild_id)
        .bind(key)
        .bind(old_json)
        .bind(new_json)
        .bind(&validated.actor)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok((validated, version))
    }
}

/// A settings write failure: refused before SQL vs database error.
#[derive(Debug, thiserror::Error)]
pub enum SettingsWriteError {
    #[error("self-role work must drain before changing TWO_SELF_ROLE_PANELS")]
    SelfRoleRecoveryPending,
    #[error("settings version conflict")]
    VersionConflict,
    #[error("{0}")]
    Refused(#[from] WriteRefusal),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Emit the per-change log lines for one poll that moved (legacy
/// `settings_reloaded` + `setting_changed`): one line per hot key with
/// from/to, one line naming stored-but-restart-needed cold keys, one line per
/// ignored env-only/unknown DB row.
pub fn log_refresh_report(report: &RefreshReport) {
    tracing::info!(
        from_revision = report.from_revision,
        to_revision = report.to_revision,
        from_rows = report.from_rows,
        to_rows = report.to_rows,
        "settings_reloaded"
    );
    for change in &report.hot {
        log_key_change(change);
    }
    tracing::info!(
        msg = "settings_applied",
        revision = report.to_revision,
        hot_keys = report.hot.len()
    );
    for change in &report.cold {
        tracing::info!(
            key = change.key.as_str(),
            guild_id = change.guild_id.as_str(),
            "setting_stored_needs_restart"
        );
    }
    for ignored in &report.ignored {
        let reason = match ignored.reason {
            IgnoreReason::EnvOnly => "env_only",
            IgnoreReason::Unknown => "unknown",
        };
        tracing::info!(
            key = ignored.key.as_str(),
            guild_id = ignored.guild_id.as_str(),
            reason,
            "setting_ignored_not_applied"
        );
    }
}

fn log_key_change(change: &KeyChange) {
    tracing::info!(
        key = change.key.as_str(),
        guild_id = change.guild_id.as_str(),
        from = change.old.as_deref().unwrap_or("(unset)"),
        to = change.new.as_deref().unwrap_or("(unset)"),
        "setting_changed"
    );
}
