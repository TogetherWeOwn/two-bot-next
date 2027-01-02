//! Read-only Next-window delta report for rollback decisions (TOG-12022).
//!
//! The forward upsert is not a rollback delta exporter: rollback needs the
//! full captured Next delta measured from the `T_f` baseline. This module
//! supplies the read-only measurement. The reverse import lives in
//! [`crate::rollback_import`] (`rollback-delta import`).
//!
//! For every bot-owned table the report counts rows inserted or updated after
//! `T_f`, using that table's timestamp column(s). Timestamp storage is mixed
//! across the migration chain (`timestamptz` in the cutover chain, ISO-8601
//! UTC text in the store chain), so every recency predicate casts to
//! `timestamptz`: the cast is a no-op on real timestamps and parses the
//! canonical text format. A table with no usable timestamp column is reported
//! as `unmeasurable` with a reason and a rollback disposition
//! (`accept-with-reason` or `manual-reconcile-required`, see
//! `docs/rollback-delta.md`), never silently skipped; a table absent
//! from the database is reported as `missing`.
//!
//! All reads run inside one `REPEATABLE READ, READ ONLY` transaction (see
//! [`crate::legacy_verify::read_only_transaction`]), so the per-table counts
//! share a single snapshot. Nothing here writes: migrations are never applied
//! by this path (the binary opens the database with `migrations_off`).

use std::collections::HashMap;
use std::path::Path;

use serde::Serialize;
use sqlx::postgres::PgArguments;
use sqlx::query::QueryScalar;
use sqlx::{PgPool, Postgres, Transaction};
use thiserror::Error;
use two_bot_core::backup::dump::WAITING_FOR_ROW;
use two_bot_core::backup::dump_file;

use crate::rollback_erasures::{
    is_always_exported, note_backup, receipt_row, rows_of_removed_members,
};

/// Report format version, bumped only for breaking JSON changes.
pub const REPORT_VERSION: u32 = 1;

/// Maximum rows exported per table by [`export_delta`]. A rollback window is
/// small by construction; an unbounded export would let a mis-set `--since`
/// spill the whole database into a file.
pub const MAX_EXPORT_ROWS_PER_TABLE: u64 = 50_000;

/// The size limit of an export file, for the export and for the import. So the import takes
/// every file that the export writes. Each export has all opt-outs with their receipts, and
/// this has room for [`MAX_EXPORT_ROWS_PER_TABLE`] of both.
pub const MAX_EXPORT_BYTES: usize = 64 * 1024 * 1024;

/// How that limit renders in refusals.
pub const MAX_EXPORT_LABEL: &str = "64 MiB";

/// Rollback disposition for an `unmeasurable` table, recorded in the delta
/// report so a rollback decision never meets an unmeasurable table with no
/// named handling. See `docs/rollback-delta.md` for the semantics.
pub const DISPOSITION_ACCEPT_WITH_REASON: &str = "accept-with-reason";
/// Rollback disposition for an `unmeasurable` table that needs an explicit
/// manual reconciliation step. See `docs/rollback-delta.md` for the semantics.
pub const DISPOSITION_MANUAL_RECONCILE_REQUIRED: &str = "manual-reconcile-required";

/// How a table's recency is measured.
#[derive(Debug, Clone, Copy)]
pub enum TableMeasure {
    /// Timestamp columns that record the row's last write. One column uses a
    /// plain comparison; several use `GREATEST` over null-tolerant casts, so
    /// projection tables (e.g. `members`) catch updates to any column.
    Columns(&'static [&'static str]),
    /// No usable timestamp column: `.0` names the gap (reason) and `.1`
    /// names its rollback handling (`accept-with-reason` or
    /// `manual-reconcile-required`). Tuple form (not a struct variant) so
    /// `matches!(m, TableMeasure::Unmeasurable(..))` keeps compiling.
    Unmeasurable(&'static str, &'static str),
}

/// One bot-owned table and how its Next-window delta is measured.
#[derive(Debug, Clone, Copy)]
pub struct TableSpec {
    pub table: &'static str,
    pub measure: TableMeasure,
}

/// Every table in `sql/database_role_matrix.sql` (`kind = 'table'`) or the
/// backup allowlist ([`two_bot_core::backup::DUMP_TABLES`]), plus the two
/// feed tables the role-matrix assertion does not cover yet. Keep this list
/// exhaustive: the coverage test fails on any matrix/allowlist table missing
/// here, and on any entry here that appears in neither list (outside the two
/// documented feed tables).
pub const TABLE_SPECS: &[TableSpec] = &[
    TableSpec { table: "admin_api_tokens", measure: TableMeasure::Columns(&["issued_at", "revoked_at", "last_used_at"]) },
    TableSpec { table: "announcements_audit_log", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "assistant_monthly_builds", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "audit_kill_switch", measure: TableMeasure::Columns(&["engaged_at"]) },
    TableSpec { table: "automation_audit_log", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "automation_command_registry_resync", measure: TableMeasure::Columns(&["requested_at"]) },
    TableSpec { table: "automation_commands", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "automod_delivery_claims", measure: TableMeasure::Columns(&["claimed_at", "completed_at"]) },
    TableSpec { table: "automod_processed_messages", measure: TableMeasure::Columns(&["processed_at"]) },
    TableSpec { table: "automod_violations", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "backfill_cursors", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec {
        table: "backfill_history_messages",
        measure: TableMeasure::Unmeasurable("sent_at records message time, not when catch-up inserted the row", DISPOSITION_MANUAL_RECONCILE_REQUIRED),
    },
    TableSpec { table: "backfill_history_counts", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "backfill_metadata_daily_counts", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "community_facts", measure: TableMeasure::Columns(&["recorded_at"]) },
    TableSpec { table: "community_scorecard_alerts", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec {
        table: "community_scorecard_attempts",
        measure: TableMeasure::Unmeasurable("no timestamp column; next_attempt_at is an epoch-ms retry deadline, and a completed week is visible via community_scorecard_runs.generated_at", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "community_scorecard_runs", measure: TableMeasure::Columns(&["generated_at"]) },
    TableSpec { table: "community_stream_heartbeats", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "containment_events", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "containment_incidents", measure: TableMeasure::Columns(&["started_at"]) },
    TableSpec { table: "counter_snapshots", measure: TableMeasure::Columns(&["human_member_count_at", "online_count_at"]) },
    TableSpec { table: "event_attendance_windows", measure: TableMeasure::Columns(&["changed_at"]) },
    TableSpec { table: "event_instance_windows", measure: TableMeasure::Columns(&["observed_at", "omitted_at", "revoked_at"]) },
    TableSpec { table: "event_rsvps", measure: TableMeasure::Columns(&["responded_at"]) },
    TableSpec { table: "event_store", measure: TableMeasure::Columns(&["event_time", "received_at"]) },
    TableSpec { table: "events", measure: TableMeasure::Columns(&["recorded_at"]) },
    TableSpec { table: "event_voice_channels", measure: TableMeasure::Columns(&["created_at", "updated_at"]) },
    TableSpec { table: "event_voice_presence", measure: TableMeasure::Columns(&["joined_at", "left_at"]) },
    TableSpec { table: "event_voice_sessions", measure: TableMeasure::Columns(&["changed_at"]) },
    TableSpec { table: "feed_deliveries", measure: TableMeasure::Columns(&["first_seen_at"]) },
    TableSpec { table: "feed_relays", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "game_activity_guild_aggregates", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "gateway_boot_directives", measure: TableMeasure::Columns(&["armed_at", "consumed_at"]) },
    TableSpec {
        table: "gateway_onboarding_jobs",
        measure: TableMeasure::Unmeasurable("transient restart-recovery queue with no timestamp column (occurred_at_ms is a gateway event time); rows hold no durable member state", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "gateway_sessions", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec {
        table: "gateway_starts",
        measure: TableMeasure::Unmeasurable("local gateway-start marker cleared on restore and import; holds no durable member state", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "giveaways", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "giveaway_entries", measure: TableMeasure::Columns(&["entered_at"]) },
    TableSpec {
        table: "giveaway_draws",
        measure: TableMeasure::Unmeasurable("drawn_at records the draw only. Reconcile all rounds and later winner erasures before reopening access", DISPOSITION_MANUAL_RECONCILE_REQUIRED),
    },
    TableSpec { table: "guild_analytics_settings", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "guild_counters", measure: TableMeasure::Columns(&["human_member_count_at", "online_count_at"]) },
    TableSpec { table: "guild_settings", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "guild_settings_audit", measure: TableMeasure::Columns(&["at"]) },
    TableSpec {
        table: "guild_settings_revision",
        measure: TableMeasure::Unmeasurable("monotonic revision counter with no timestamp column; changes are visible via guild_settings.updated_at", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "internal_action_log", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "internal_clock_high_water", measure: TableMeasure::Columns(&["observed_at"]) },
    TableSpec { table: "internal_discord_events", measure: TableMeasure::Columns(&["claimed_at"]) },
    TableSpec { table: "internal_event_keys", measure: TableMeasure::Columns(&["created_at", "updated_at"]) },
    TableSpec { table: "internal_idempotency", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "internal_nonces", measure: TableMeasure::Columns(&["burned_at"]) },
    TableSpec { table: "invite_campaigns", measure: TableMeasure::Columns(&["created_at", "disabled_at"]) },
    TableSpec { table: "invite_snapshots", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "join_risk_flags", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "lobby_beacons", measure: TableMeasure::Columns(&["created_at", "closed_at", "updated_at"]) },
    TableSpec { table: "level_import_runs", measure: TableMeasure::Columns(&["imported_at"]) },
    TableSpec {
        table: "level_role_rewards",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see replace_role_rewards)", DISPOSITION_MANUAL_RECONCILE_REQUIRED),
    },
    TableSpec {
        table: "lfg_posts",
        measure: TableMeasure::Columns(&["created_at"]),
    },
    TableSpec {
        table: "lfg_roles",
        measure: TableMeasure::Unmeasurable("no timestamp column; child rows are created and updated with the parent lfg_posts row", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "lfg_signups", measure: TableMeasure::Columns(&["joined_at"]) },
    TableSpec { table: "member_catchup_cursors", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "member_catchup_members", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "member_erasure_audit", measure: TableMeasure::Columns(&["erased_at"]) },
    TableSpec { table: "member_exclusions", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "member_badges", measure: TableMeasure::Columns(&["granted_at"]) },
    TableSpec { table: "member_beacon_opt_outs", measure: TableMeasure::Columns(&["opted_out_at"]) },
    TableSpec {
        table: "leaderboard_hide_revision",
        measure: TableMeasure::Unmeasurable("monotonic revision counter with no timestamp column; changes are visible via leaderboard_hides, privacy_opt_outs, member_exclusions and web_contract_meta", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "leaderboard_hides", measure: TableMeasure::Columns(&["opted_out_at"]) },
    TableSpec { table: "member_levels", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "member_ranks", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "member_voice_seeding_stats", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "member_season_xp", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec {
        table: "members",
        measure: TableMeasure::Columns(&[
            "joined_at",
            "first_message_at",
            "third_message_at",
            "first_voice_at",
            "last_active_at",
            "left_at",
            "inactive_flagged_at",
            "gate_cleared_at",
        ]),
    },
    TableSpec { table: "moderation_audit", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec {
        table: "moderation_channel_executions",
        measure: TableMeasure::Unmeasurable("no timestamp column; the execution fence row is written with its parent moderation_idempotency claim (measured via claimed_at)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "moderation_idempotency", measure: TableMeasure::Columns(&["claimed_at"]) },
    TableSpec { table: "moderation_lockdowns", measure: TableMeasure::Columns(&["locked_at"]) },
    TableSpec { table: "moderation_member_bans", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "moderation_scheduled_unbans", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "moderation_warnings", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "operational_audit_log", measure: TableMeasure::Columns(&["occurred_at"]) },
    TableSpec { table: "presence_probe", measure: TableMeasure::Columns(&["observed_at"]) },
    TableSpec { table: "privacy_opt_out_audit", measure: TableMeasure::Columns(&["opted_out_at"]) },
    TableSpec { table: "privacy_opt_outs", measure: TableMeasure::Columns(&["opted_out_at"]) },
    TableSpec {
        table: "rank_ladder",
        measure: TableMeasure::Unmeasurable("no timestamp column; rows are rewritten with each rank snapshot (measured via rank_snapshots.snapshot_at in the same transaction, see WebsiteStore::write_rank_snapshot)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "rank_snapshots", measure: TableMeasure::Columns(&["snapshot_at"]) },
    TableSpec { table: "rollback_journal", measure: TableMeasure::Columns(&["recorded_at"]) },
    TableSpec { table: "rollback_watermarks", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "retention_alerts", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec {
        table: "retention_deletion_requests",
        measure: TableMeasure::Columns(&["requested_at", "completed_at"]),
    },
    TableSpec { table: "retention_guild_purge_queue", measure: TableMeasure::Columns(&["enqueued_at"]) },
    TableSpec {
        table: "retention_purge_checks",
        measure: TableMeasure::Unmeasurable("due_at is the deadline of the purge, not when the row was written", DISPOSITION_MANUAL_RECONCILE_REQUIRED),
    },
    TableSpec { table: "scheduled_events", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "guild_event_tools", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "scheduled_events_claim", measure: TableMeasure::Columns(&["epoch"]) },
    TableSpec { table: "scheduled_events_tombstone", measure: TableMeasure::Columns(&["deleted_at"]) },
    TableSpec { table: "scheduled_messages", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "self_role_audit", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec {
        table: "self_role_exchange_baselines",
        measure: TableMeasure::Unmeasurable("no timestamp column; baseline rows are pinned/retired in place by the legacy-journal path without touching self_role_exchanges (see pin_legacy_exchange, retire_exchange_evidence); accepted with a per-event baseline dump comparison as alternate evidence", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "self_role_exchanges",
        measure: TableMeasure::Columns(&["created_at", "completed_at", "retired_at"]),
    },
    TableSpec { table: "self_role_panel_claims", measure: TableMeasure::Columns(&["processing_expires_at"]) },
    TableSpec { table: "starboard_config", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "starboard_starrers", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "starboard_posts", measure: TableMeasure::Columns(&["created_at", "updated_at"]) },
    TableSpec { table: "steam_member_erasure_fences", measure: TableMeasure::Columns(&["erased_at"]) },
    TableSpec { table: "steam_member_games", measure: TableMeasure::Unmeasurable("derived snapshot cleared on restore and rebuilt from the web contract", DISPOSITION_ACCEPT_WITH_REASON) },
    TableSpec { table: "steam_member_links", measure: TableMeasure::Unmeasurable("derived snapshot cleared on restore and rebuilt from the web contract", DISPOSITION_ACCEPT_WITH_REASON) },
    TableSpec { table: "music_favorites", measure: TableMeasure::Unmeasurable("member favorites have no write timestamp and are excluded from logical archives", DISPOSITION_MANUAL_RECONCILE_REQUIRED) },
    TableSpec { table: "music_member_settings", measure: TableMeasure::Unmeasurable("naming preferences have no write timestamp and are excluded from logical archives", DISPOSITION_MANUAL_RECONCILE_REQUIRED) },
    TableSpec { table: "music_member_erasure_fences", measure: TableMeasure::Columns(&["fenced_at"]) },
    TableSpec { table: "music_play_history", measure: TableMeasure::Unmeasurable("excluded from logical archives to preserve erasures and DJ clears", DISPOSITION_ACCEPT_WITH_REASON) },
    TableSpec { table: "music_playlists", measure: TableMeasure::Unmeasurable("private playlist names are excluded from logical archives", DISPOSITION_MANUAL_RECONCILE_REQUIRED) },
    TableSpec { table: "music_playlist_items", measure: TableMeasure::Unmeasurable("private playlist tracks are excluded from logical archives", DISPOSITION_MANUAL_RECONCILE_REQUIRED) },
    TableSpec { table: "sticky_messages", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "sticky_old_messages", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "stream_live_claims", measure: TableMeasure::Columns(&["claimed_at", "send_started_at", "delivered_at"]) },
    TableSpec { table: "ticket_transcripts", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec {
        table: "tickets",
        measure: TableMeasure::Columns(&["created_at", "closing_started_at", "closed_at"]),
    },
    TableSpec {
        table: "voice_creators",
        measure: TableMeasure::Unmeasurable("no timestamp column; creator configuration is upserted in place (see PgRoomStore::add_creator)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_heat_hours",
        measure: TableMeasure::Unmeasurable("timestamps record observations, not writes; derived calibration is excluded from backups and discarded on restore", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "voice_room_blocks", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec { table: "voice_join_grants", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec {
        table: "voice_rooms",
        measure: TableMeasure::Columns(&["created_at", "owner_touched_at", "name_touched_at", "privacy_touched_at"]),
    },
    TableSpec { table: "voice_create_reservations", measure: TableMeasure::Columns(&["created_at", "settled_at"]) },
    TableSpec {
        table: "voice_create_reservation_deletions",
        measure: TableMeasure::Unmeasurable("settled reservation erasure operation persists no rows", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "voice_owner_grants", measure: TableMeasure::Columns(&["touched_at"]) },
    TableSpec { table: "voice_text_companions", measure: TableMeasure::Columns(&["created_at"]) },
    TableSpec {
        table: "voice_channel_templates",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_game_aliases",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_random_lists",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_random_list_choices",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_logging",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_logging_mention_members",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_logging_mention_roles",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_guild_settings",
        measure: TableMeasure::Unmeasurable("no timestamp column; configuration is replaced wholesale (see PgVoiceConfigStore::apply)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_command_roles",
        measure: TableMeasure::Unmeasurable("no timestamp column; legacy table nothing writes since #1934 (the gate's store is voice_access_controls)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_command_role_members",
        measure: TableMeasure::Unmeasurable("no timestamp column; legacy table nothing writes since #1934 (the gate's store is voice_access_controls)", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_logging_settings",
        measure: TableMeasure::Unmeasurable("mutable per-guild settings row with no timestamp column; no member IDs", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec {
        table: "voice_access_controls",
        measure: TableMeasure::Unmeasurable("mutable per-guild settings row with no timestamp column; no member IDs", DISPOSITION_ACCEPT_WITH_REASON),
    },
    TableSpec { table: "voice_seeding_daily", measure: TableMeasure::Columns(&["updated_at"]) },
    TableSpec { table: "voice_spark_events", measure: TableMeasure::Columns(&["recorded_at"]) },
    TableSpec { table: "voice_vote_kick_audit", measure: TableMeasure::Columns(&["occurred_at"]) },
    TableSpec {
        table: "web_contract_meta",
        measure: TableMeasure::Unmeasurable("singleton contract row with no timestamp column", DISPOSITION_MANUAL_RECONCILE_REQUIRED),
    },
    TableSpec { table: "xp_awards", measure: TableMeasure::Columns(&["occurred_at"]) },
    TableSpec { table: "xp_cooldowns", measure: TableMeasure::Columns(&["last_awarded_at"]) },
];

/// Tables the exporter emits only as parents of exported rows, never via a
/// timestamp predicate. `lfg_roles` has no timestamp column, but an exported
/// post-freeze `lfg_posts` row is unusable without its roles: `lfg_signups`
/// references `(lfg_id, role_key)`, so the signup insert aborts the whole
/// transaction on the missing parent. [`export_delta`] therefore emits the
/// roles of every exported post alongside the measured rows; [`crate::rollback_import`]
/// accepts these tables even though [`report`] still lists them as
/// `unmeasurable` (no timestamp column to measure).
pub const PARENT_JOINED_TABLES: &[&str] = &["lfg_roles"];

/// Feed tables predate the role-matrix assertion; they are measured here and
/// the coverage test names them explicitly so a future matrix addition cannot
/// hide behind this list.
pub const EXTRA_MEASURED_TABLES: &[&str] = &["feed_relays", "feed_deliveries"];

#[derive(Debug, Error)]
pub enum DeltaError {
    #[error("database error (details omitted)")]
    Database(#[from] sqlx::Error),
    #[error("{0}")]
    Usage(String),
    #[error("export row cap exceeded for table {0}")]
    ExportCap(String),
    #[error(
        "the export exceeds {MAX_EXPORT_LABEL} at table {0}, and no import takes a larger file"
    )]
    ExportSize(String),
    #[error("cannot write export file")]
    ExportIo(#[from] std::io::Error),
    #[error("cannot use the backup file: {0}")]
    Backup(String),
}

/// What the export needs from a backup file: the id and message time of its `events`
/// rows, who was opted out, and when the bot last saved its position.
///
/// `T_f` alone cannot tell what a backup has if the bot wrote during it. A
/// transaction that began before the backup and ended after it is not in the
/// file, and its stored time is before `T_f`. The file itself is exact.
#[derive(Debug)]
pub struct BackupRows {
    ids: Vec<i64>,
    occurred_at: Vec<String>,
    /// Since when, by server and member.
    pub(crate) opted_out: HashMap<(String, String), String>,
    pub(crate) bot_ran_until: Vec<String>,
}

impl BackupRows {
    /// Read and check the whole file, as a restore does.
    pub fn read(path: &Path) -> Result<Self, DeltaError> {
        let mut file =
            dump_file::inspect(path).map_err(|error| DeltaError::Backup(error.to_string()))?;
        let rows = file.buffers.remove("events").unwrap_or_default();
        let mut backup = Self {
            ids: Vec::with_capacity(rows.len()),
            occurred_at: Vec::with_capacity(rows.len()),
            opted_out: HashMap::new(),
            bot_ran_until: Vec::new(),
        };
        for row in rows {
            // Version 3 files have numbers, later ones text.
            let id = row
                .get("id")
                .and_then(|id| id.as_i64().or_else(|| id.as_str()?.parse().ok()));
            let at = row.get("occurred_at").and_then(serde_json::Value::as_str);
            let (Some(id), Some(at)) = (id, at) else {
                return Err(DeltaError::Backup("an events row has no id or time".into()));
            };
            backup.ids.push(id);
            backup.occurred_at.push(at.to_owned());
        }
        let text = |row: &serde_json::Map<String, serde_json::Value>, column: &str| {
            let cell = row.get(column).and_then(serde_json::Value::as_str);
            cell.map(str::to_owned)
        };
        for row in file.buffers.remove("privacy_opt_outs").unwrap_or_default() {
            let member = text(&row, "guild_id").zip(text(&row, "member_id"));
            let Some((member, since)) = member.zip(text(&row, "opted_out_at")) else {
                return Err(DeltaError::Backup(
                    "an opt-out has no member or time".into(),
                ));
            };
            backup.opted_out.insert(member, since);
        }
        let sessions = file.buffers.remove("gateway_sessions").unwrap_or_default();
        backup.bot_ran_until = sessions
            .iter()
            .filter_map(|row| text(row, "updated_at"))
            .collect();
        Ok(backup)
    }
}

/// What the delta is measured against: `T_f`, and the backup file if there is
/// one. With the file, `events` and `members` do not depend on `T_f`.
#[derive(Debug, Clone, Copy)]
pub struct Baseline<'a> {
    pub since: &'a str,
    pub backup: Option<&'a BackupRows>,
}

impl<'a> From<&'a str> for Baseline<'a> {
    fn from(since: &'a str) -> Self {
        Self {
            since,
            backup: None,
        }
    }
}

impl<'a> Baseline<'a> {
    /// Bind the parameters of [`changed_predicate`].
    fn bind<O>(
        self,
        query: QueryScalar<'a, Postgres, O, PgArguments>,
        table: &str,
    ) -> QueryScalar<'a, Postgres, O, PgArguments> {
        let backup = self
            .backup
            .filter(|_| ["events", "members"].contains(&table));
        query
            .bind(self.since)
            .bind(backup.map(|backup| backup.ids.as_slice()))
            .bind(backup.map(|backup| backup.occurred_at.as_slice()))
    }
}

/// `--since` validation failure.
#[derive(Debug, PartialEq, Eq)]
pub enum SinceError {
    Missing,
    Invalid,
    Future,
}

impl std::fmt::Display for SinceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SinceError::Missing => write!(f, "--since <RFC3339> is required"),
            SinceError::Invalid => write!(f, "--since must be RFC3339 (e.g. 2026-09-30T12:00:00Z)"),
            SinceError::Future => write!(f, "--since must not be in the future"),
        }
    }
}

/// Validate the `T_f` baseline: present, RFC3339, not in the future.
pub fn parse_since(raw: Option<&str>) -> Result<time::OffsetDateTime, SinceError> {
    let raw = raw
        .filter(|s| !s.trim().is_empty())
        .ok_or(SinceError::Missing)?;
    let since = time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
        .map_err(|_| SinceError::Invalid)?;
    if since > time::OffsetDateTime::now_utc() {
        return Err(SinceError::Future);
    }
    Ok(since)
}

/// Quote a static identifier. Table/column names are compile-time constants,
/// so this only ever fails on a programming error; still, never interpolate
/// an unquoted name (`at` is a reserved word).
fn quote(name: &str) -> Result<String, DeltaError> {
    if name.len() > 63
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        || !name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
    {
        return Err(DeltaError::Usage(format!("invalid identifier: {name}")));
    }
    Ok(format!("\"{name}\""))
}

/// `recency > T_f` for one spec's columns. Single column: plain comparison.
/// Several: `GREATEST` over null-tolerant casts so a NULL column never sinks
/// the row (`GREATEST` returns NULL if any argument is NULL, hence `COALESCE`
/// to `-infinity`).
pub(crate) fn recency_predicate(spec: &TableSpec) -> Result<String, DeltaError> {
    let TableMeasure::Columns(columns) = spec.measure else {
        return Err(DeltaError::Usage(format!(
            "table {} is unmeasurable",
            spec.table
        )));
    };
    if columns.is_empty() {
        return Err(DeltaError::Usage(format!(
            "table {} has no columns",
            spec.table
        )));
    }
    let cast = |column: &str| -> Result<String, DeltaError> {
        Ok(format!("{}::timestamptz", quote(column)?))
    };
    let expr = if columns.len() == 1 {
        cast(columns[0])?
    } else {
        let arms = columns
            .iter()
            .map(|c| Ok(format!("COALESCE({}, '-infinity'::timestamptz)", cast(c)?)))
            .collect::<Result<Vec<_>, DeltaError>>()?
            .join(", ");
        format!("GREATEST({arms})")
    };
    Ok(format!("{expr} > $1::timestamptz"))
}

/// [`recency_predicate`], except for three tables whose own columns do not show
/// every change.
///
/// With a backup file, an `events` row counts unless the file has it with the
/// same message time. Without one, its `recorded_at` counts, and so does the
/// journal entry of a milestone that moved to an earlier message, because that
/// row keeps its `recorded_at`. Both times are when the transaction began, cut
/// to the millisecond, so cut `T_f` too. This misses a transaction that was
/// open at `T_f`.
///
/// A `members` row holds message times, not write times, so it also counts if
/// one of the member's `events` rows does.
///
/// A late message that waits in `backfill_cursors` counts whenever it was noted,
/// because no backup has that table. It does not count once its `events` row is
/// gone, which means that the member was removed. The other cursors count by time.
///
/// Several sources are one `IN` and not `recent OR id IN (moved)`: PostgreSQL can
/// join the list, but behind an `OR` it searches a list that it expects not to
/// fit in memory again for every row.
async fn changed_predicate(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TableSpec,
    base: Baseline<'_>,
) -> Result<String, DeltaError> {
    let recent = write_predicate(tx, spec).await?;
    if !["events", "members", "backfill_cursors"].contains(&spec.table)
        || !table_exists(tx, "events").await?
    {
        return Ok(recent);
    }
    if spec.table == "backfill_cursors" {
        return Ok(format!(
            "CASE WHEN starts_with(family, 'late-message:')
                 THEN {WAITING_FOR_ROW} IS NOT NULL ELSE {recent} END"
        ));
    }
    let events = if base.backup.is_some() {
        "NOT EXISTS (SELECT FROM unnest($2::bigint[], $3::text[]) AS held (held_id, held_at)
            WHERE held_id = id AND held_at::timestamptz = occurred_at::timestamptz)"
            .to_owned()
    } else {
        let recorded = "recorded_at::timestamptz >= date_trunc('milliseconds', $1::timestamptz)";
        if table_exists(tx, "rollback_journal").await? {
            format!(
                "id IN (
                     SELECT id FROM events WHERE {recorded}
                     UNION ALL
                     SELECT row_identity::bigint FROM rollback_journal
                     WHERE table_name = 'events' AND op = 'update' AND pre_image IS NULL
                       AND {recorded})"
            )
        } else {
            recorded.to_owned()
        }
    };
    if spec.table == "events" {
        return Ok(events);
    }
    Ok(format!(
        "(guild_id, member_id) IN (
             SELECT guild_id, member_id FROM members WHERE {recent}
             UNION ALL
             SELECT guild_id, member_id FROM events WHERE {events})"
    ))
}

/// Per-table delta entry in the JSON summary.
#[derive(Debug, Serialize)]
pub struct TableDelta {
    pub table: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Present only on `unmeasurable` entries: `accept-with-reason` or
    /// `manual-reconcile-required`. Absent (not null) on `measured` and
    /// `missing` entries so those entries stay byte-identical to before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposition: Option<String>,
}

/// The JSON summary: one entry per spec table, never silently skipped.
#[derive(Debug, Serialize)]
pub struct DeltaReport {
    pub version: u32,
    pub since: String,
    pub generated_at: String,
    pub tables: Vec<TableDelta>,
}

async fn table_exists(tx: &mut Transaction<'_, Postgres>, table: &str) -> Result<bool, DeltaError> {
    Ok(sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(table)
        .fetch_one(&mut **tx)
        .await?)
}

async fn write_predicate(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TableSpec,
) -> Result<String, DeltaError> {
    let mut predicate = recency_predicate(spec)?;
    if spec.table == "rank_snapshots" {
        // snapshot_at dates the scan. Use the publication time from the same
        // transaction (xmin), never a later counter tick or another guild.
        // Member rows survive counter ticks, counters cover an empty roster.
        for (table, column) in [
            ("member_ranks", "updated_at"),
            ("member_exclusions", "updated_at"),
            ("counter_snapshots", "human_member_count_at"),
        ] {
            if table_exists(tx, table).await? {
                predicate.push_str(&format!(
                    " OR EXISTS (SELECT FROM {table} w WHERE w.guild_id = rank_snapshots.guild_id
                        AND w.xmin = rank_snapshots.xmin AND w.{column}::timestamptz > $1::timestamptz)"
                ));
            }
        }
    }
    Ok(predicate)
}

fn missing_table(table: &str) -> TableDelta {
    TableDelta {
        table: table.to_owned(),
        status: "missing".to_owned(),
        columns: None,
        count: None,
        reason: Some("table not present in this database".to_owned()),
        disposition: None,
    }
}

/// Count one measured table inside the caller's read-only transaction. A
/// missing table (partially migrated database) is reported, not an error.
async fn count_table(
    tx: &mut Transaction<'_, Postgres>,
    spec: &TableSpec,
    base: Baseline<'_>,
) -> Result<TableDelta, DeltaError> {
    let table = quote(spec.table)?;
    if !table_exists(tx, spec.table).await? {
        return Ok(missing_table(spec.table));
    }
    let predicate = changed_predicate(tx, spec, base).await?;
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE {predicate}");
    let count: i64 = base
        .bind(sqlx::query_scalar(sqlx::AssertSqlSafe(sql)), spec.table)
        .fetch_one(&mut **tx)
        .await?;
    Ok(TableDelta {
        table: spec.table.to_owned(),
        status: "measured".to_owned(),
        columns: match spec.measure {
            TableMeasure::Columns(columns) => {
                Some(columns.iter().map(|c| (*c).to_owned()).collect())
            }
            TableMeasure::Unmeasurable(..) => None,
        },
        count: Some(count),
        reason: None,
        disposition: None,
    })
}

/// Build the full summary inside one read-only snapshot transaction.
pub async fn report(
    pool: &PgPool,
    base: impl Into<Baseline<'_>>,
) -> Result<DeltaReport, DeltaError> {
    report_at(pool, base.into(), crate::cli::now_iso()).await
}

async fn report_at(
    pool: &PgPool,
    base: Baseline<'_>,
    generated_at: String,
) -> Result<DeltaReport, DeltaError> {
    let mut conn = pool.acquire().await?;
    let mut tx = crate::legacy_verify::read_only_transaction(&mut conn)
        .await
        .map_err(|e| match e {
            crate::legacy_verify::VerifyError::Database(inner) => DeltaError::Database(inner),
            other => DeltaError::Usage(other.to_string()),
        })?;
    let mut tables = Vec::with_capacity(TABLE_SPECS.len());
    for spec in TABLE_SPECS {
        if matches!(spec.table, "voice_heat_hours" | "giveaway_draws")
            && !table_exists(&mut tx, spec.table).await?
        {
            tables.push(missing_table(spec.table));
            continue;
        }
        match spec.measure {
            TableMeasure::Unmeasurable(reason, disposition) => tables.push(TableDelta {
                table: spec.table.to_owned(),
                status: "unmeasurable".to_owned(),
                columns: None,
                count: None,
                reason: Some(reason.to_owned()),
                disposition: Some(disposition.to_owned()),
            }),
            TableMeasure::Columns(_) => tables.push(count_table(&mut tx, spec, base).await?),
        }
    }
    tx.rollback().await?;
    Ok(DeltaReport {
        version: REPORT_VERSION,
        since: base.since.to_owned(),
        generated_at,
        tables,
    })
}

/// Export every measured post-`T_f` row as NDJSON (`{"table": ..., "row": ...}`
/// per line) into the caller's read-only snapshot, plus the [`PARENT_JOINED_TABLES`]
/// rows of every exported `lfg_posts` row (parent join, not a timestamp
/// predicate). Whatever their time, it also has the rows that show the removal of
/// a member, and what is left of the members who were removed since `T_f` (see
/// `rollback_erasures`). Refuses when any table exceeds
/// [`MAX_EXPORT_ROWS_PER_TABLE`] or the lines exceed [`MAX_EXPORT_BYTES`], rather than
/// silently truncating.
pub async fn export_delta(
    pool: &PgPool,
    base: impl Into<Baseline<'_>>,
    writer: &mut dyn FnMut(String) -> std::io::Result<()>,
) -> Result<u64, DeltaError> {
    let base = base.into();
    let mut conn = pool.acquire().await?;
    let mut tx = crate::legacy_verify::read_only_transaction(&mut conn)
        .await
        .map_err(|e| match e {
            crate::legacy_verify::VerifyError::Database(inner) => DeltaError::Database(inner),
            other => DeltaError::Usage(other.to_string()),
        })?;
    let mut exported: u64 = 0;
    let mut bytes: usize = 0;
    let mut write = |table: &str, line: String| {
        bytes += line.len() + 1;
        if bytes > MAX_EXPORT_BYTES {
            return Err(DeltaError::ExportSize(table.to_owned()));
        }
        writer(line).map_err(DeltaError::from)
    };
    let mut exported_post_ids: Vec<String> = Vec::new();
    let of_removed = rows_of_removed_members(&mut tx, base.since).await?;
    for spec in TABLE_SPECS {
        let TableMeasure::Columns(_) = spec.measure else {
            continue;
        };
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(spec.table)
            .fetch_one(&mut *tx)
            .await?;
        if !exists {
            continue;
        }
        let mut predicate = if is_always_exported(spec.table) {
            "TRUE".to_owned()
        } else {
            changed_predicate(&mut tx, spec, base).await?
        };
        if let Some(of_removed) = of_removed.get(spec.table) {
            predicate = format!("({predicate}){of_removed}");
        }
        let table = quote(spec.table)?;
        let mut row = format!("to_jsonb({table}.*)");
        if spec.table == "backfill_cursors" && table_exists(&mut tx, "events").await? {
            // The import must know which row a waiting message belongs to.
            row = format!(
                "(to_jsonb(backfill_cursors.*) || jsonb_strip_nulls(jsonb_build_object('waits_for_row', {WAITING_FOR_ROW})))"
            );
        } else if let Some((with_notes, others)) = receipt_row(spec.table) {
            let mut complete = true;
            for other in others {
                complete &= table_exists(&mut tx, other).await?;
            }
            if complete {
                row = with_notes.to_owned();
            }
        }
        let count_sql = format!("SELECT COUNT(*) FROM {table} WHERE {predicate}");
        let count: i64 = base
            .bind(
                sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql)),
                spec.table,
            )
            .fetch_one(&mut *tx)
            .await?;
        if count as u64 > MAX_EXPORT_ROWS_PER_TABLE {
            return Err(DeltaError::ExportCap(spec.table.to_owned()));
        }
        if count == 0 {
            continue;
        }
        let row_sql = format!("SELECT {row} FROM {table} WHERE {predicate}");
        let mut rows: Vec<serde_json::Value> = base
            .bind(sqlx::query_scalar(sqlx::AssertSqlSafe(row_sql)), spec.table)
            .fetch_all(&mut *tx)
            .await?;
        if let Some(backup) = base.backup {
            note_backup(&mut tx, spec.table, &mut rows, backup).await?;
        }
        for row in rows {
            if spec.table == "lfg_posts" {
                if let Some(id) = row["id"].as_str() {
                    exported_post_ids.push(id.to_owned());
                }
            }
            let line = serde_json::json!({"table": spec.table, "row": row});
            write(spec.table, line.to_string())?;
            exported += 1;
        }
    }
    if !exported_post_ids.is_empty() {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass('lfg_roles') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
        if exists {
            let count: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM lfg_roles WHERE lfg_id = ANY($1)")
                    .bind(&exported_post_ids)
                    .fetch_one(&mut *tx)
                    .await?;
            if count as u64 > MAX_EXPORT_ROWS_PER_TABLE {
                return Err(DeltaError::ExportCap("lfg_roles".to_owned()));
            }
            if count > 0 {
                let rows: Vec<String> = sqlx::query_scalar(
                    "SELECT to_jsonb(t.*)::text FROM lfg_roles t WHERE lfg_id = ANY($1)",
                )
                .bind(&exported_post_ids)
                .fetch_all(&mut *tx)
                .await?;
                for row in rows {
                    let value: serde_json::Value =
                        serde_json::from_str(&row).unwrap_or(serde_json::Value::Null);
                    let line = serde_json::json!({"table": "lfg_roles", "row": value});
                    write("lfg_roles", line.to_string())?;
                    exported += 1;
                }
            }
        }
    }
    tx.rollback().await?;
    Ok(exported)
}

/// File-writing sink for [`export_delta`].
pub fn file_writer(file: std::fs::File) -> impl FnMut(String) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut file = file;
    move |line: String| {
        writeln!(file, "{line}")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recency_predicates_cast_and_guard_nulls() {
        let single = TableSpec {
            table: "events",
            measure: TableMeasure::Columns(&["recorded_at"]),
        };
        assert_eq!(
            recency_predicate(&single).unwrap(),
            "\"recorded_at\"::timestamptz > $1::timestamptz"
        );
        let multi = TableSpec {
            table: "members",
            measure: TableMeasure::Columns(&["joined_at", "left_at"]),
        };
        assert_eq!(
            recency_predicate(&multi).unwrap(),
            "GREATEST(COALESCE(\"joined_at\"::timestamptz, '-infinity'::timestamptz), COALESCE(\"left_at\"::timestamptz, '-infinity'::timestamptz)) > $1::timestamptz"
        );
        assert!(recency_predicate(&TableSpec {
            table: "rank_ladder",
            measure: TableMeasure::Unmeasurable("seed data", DISPOSITION_ACCEPT_WITH_REASON),
        })
        .is_err());
        assert!(quote("guild_settings; DROP TABLE x").is_err());
        assert!(quote("at").is_ok());
    }
}
