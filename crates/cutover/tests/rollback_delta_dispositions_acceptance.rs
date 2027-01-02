//! Acceptance: every `unmeasurable` rollback-delta table carries a recorded
//! per-table disposition in the JSON report, so a rollback decision never
//! meets an unmeasurable table with no named handling.
//!
//! Contract under test (JSON level, `docs/rollback-delta.md`):
//! - An `unmeasurable` entry gains `"disposition": "accept-with-reason"` or
//!   `"disposition": "manual-reconcile-required"` alongside its `reason`.
//! - `measured` and `missing` entries are byte-identical to before: no
//!   `disposition` key, same field order, same counts.
//! - The pinned map below covers exactly the unmeasurable specs in
//!   `TABLE_SPECS`: adding a new unmeasurable table without a disposition
//!   breaks the coverage test.
//! - The runbook names both disposition literals and their semantics.
//!
//! Disposition rule used for the pinned map: `accept-with-reason` only where
//! the spec reason or the reviewed voice-window disposition in
//! `docs/rollback-delta.md` names alternate measured evidence, an accepted
//! reason, seed reference data, or no durable state; every other
//! unmeasurable table is `manual-reconcile-required`.
//!
//! The database test follows `rollback_delta_db.rs`: real SQL against only
//! the disposable test service (agent-testdb or the CI service container),
//! never an application URL. Missing/refused DB access fails, not skips.

use std::collections::BTreeSet;

use two_bot_cutover::rollback_delta::{TableMeasure, TABLE_SPECS};

const ACCEPT_WITH_REASON: &str = "accept-with-reason";
const MANUAL_RECONCILE_REQUIRED: &str = "manual-reconcile-required";

/// The pinned disposition for every unmeasurable table at the time of
/// writing. This is the coverage pin: it must cover exactly the
/// unmeasurable specs in `TABLE_SPECS`, no more and no fewer.
const EXPECTED_DISPOSITIONS: &[(&str, &str)] = &[
    ("backfill_history_messages", MANUAL_RECONCILE_REQUIRED),
    ("community_scorecard_attempts", ACCEPT_WITH_REASON),
    ("gateway_onboarding_jobs", ACCEPT_WITH_REASON),
    ("gateway_starts", ACCEPT_WITH_REASON),
    ("giveaway_draws", MANUAL_RECONCILE_REQUIRED),
    ("guild_settings_revision", ACCEPT_WITH_REASON),
    ("leaderboard_hide_revision", ACCEPT_WITH_REASON),
    ("level_role_rewards", MANUAL_RECONCILE_REQUIRED),
    ("lfg_roles", ACCEPT_WITH_REASON),
    ("moderation_channel_executions", ACCEPT_WITH_REASON),
    ("music_favorites", MANUAL_RECONCILE_REQUIRED),
    ("music_member_settings", MANUAL_RECONCILE_REQUIRED),
    ("music_play_history", ACCEPT_WITH_REASON),
    ("music_playlist_items", MANUAL_RECONCILE_REQUIRED),
    ("music_playlists", MANUAL_RECONCILE_REQUIRED),
    ("rank_ladder", ACCEPT_WITH_REASON),
    ("retention_purge_checks", MANUAL_RECONCILE_REQUIRED),
    ("self_role_exchange_baselines", ACCEPT_WITH_REASON),
    ("steam_member_games", ACCEPT_WITH_REASON),
    ("steam_member_links", ACCEPT_WITH_REASON),
    ("voice_access_controls", ACCEPT_WITH_REASON),
    ("voice_channel_templates", ACCEPT_WITH_REASON),
    ("voice_command_role_members", ACCEPT_WITH_REASON),
    ("voice_command_roles", ACCEPT_WITH_REASON),
    ("voice_create_reservation_deletions", ACCEPT_WITH_REASON),
    ("voice_creators", ACCEPT_WITH_REASON),
    ("voice_game_aliases", ACCEPT_WITH_REASON),
    ("voice_guild_settings", ACCEPT_WITH_REASON),
    ("voice_heat_hours", ACCEPT_WITH_REASON),
    ("voice_logging", ACCEPT_WITH_REASON),
    ("voice_logging_mention_members", ACCEPT_WITH_REASON),
    ("voice_logging_mention_roles", ACCEPT_WITH_REASON),
    ("voice_logging_settings", ACCEPT_WITH_REASON),
    ("voice_random_list_choices", ACCEPT_WITH_REASON),
    ("voice_random_lists", ACCEPT_WITH_REASON),
    ("web_contract_meta", MANUAL_RECONCILE_REQUIRED),
];

fn unmeasurable_spec_tables() -> BTreeSet<&'static str> {
    TABLE_SPECS
        .iter()
        .filter(|spec| matches!(spec.measure, TableMeasure::Unmeasurable(..)))
        .map(|spec| spec.table)
        .collect()
}

#[test]
fn acceptance_every_unmeasurable_spec_has_a_pinned_disposition() {
    let pinned: BTreeSet<&str> = EXPECTED_DISPOSITIONS.iter().map(|(t, _)| *t).collect();
    assert_eq!(
        pinned.len(),
        EXPECTED_DISPOSITIONS.len(),
        "pinned disposition map has duplicate tables"
    );
    for (table, disposition) in EXPECTED_DISPOSITIONS {
        assert!(
            [ACCEPT_WITH_REASON, MANUAL_RECONCILE_REQUIRED].contains(disposition),
            "table {table} has unknown disposition {disposition}"
        );
    }
    assert!(
        EXPECTED_DISPOSITIONS
            .iter()
            .any(|(_, d)| *d == ACCEPT_WITH_REASON),
        "pinned map lost every accept-with-reason table"
    );
    assert!(
        EXPECTED_DISPOSITIONS
            .iter()
            .any(|(_, d)| *d == MANUAL_RECONCILE_REQUIRED),
        "pinned map lost every manual-reconcile-required table"
    );
    let specs = unmeasurable_spec_tables();
    assert_eq!(
        specs, pinned,
        "unmeasurable specs and pinned dispositions differ; \
         pin a disposition for every unmeasurable table"
    );
}
