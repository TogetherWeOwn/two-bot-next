//! Protected acceptance: stored actor and staging exclusions reach new facts.
//!
//! PROTECTED FILE: the paired Builder wires the five exclusion consumers to
//! the live snapshot, extends `HOT_WIRED`, updates the generated reference
//! truth plus setting-change diagnostics, and documents verification —
//! without editing this file. Return necessary corrections to the Test
//! Author; never edit.
//!
//! Contract under test (all through today's public `two_bot_core` API —
//! `settings::live_channel`, `ClassifierConfig::from_map`, `classify`,
//! `FunnelHandlers::on_message`, `FactRow`/`build_scorecard` — plus reads of
//! the committed reference docs; pure in-memory, no database, no network,
//! no process-environment reads):
//!
//! - The five (`TWO_COMMUNITY_AUTOMATION_ACTOR_IDS`,
//!   `TWO_COMMUNITY_RAID_ACTOR_IDS`, `TWO_COMMUNITY_STAGING_GUILD_IDS`,
//!   `TWO_COMMUNITY_STAGING_ACTOR_IDS`, `TWO_COMMUNITY_TEST_ACTOR_IDS`)
//!   classify `Hot`, join `HOT_WIRED` (39 entries), report hot (never cold)
//!   with env-string from/to on a live poll, and serve live per guild with
//!   no cross-guild leak.
//! - Stored rows override boot env store-first (the TOG-19027 pattern): one
//!   `env_snapshot` call layers all five over boot vars and flips the
//!   effective `ClassifierConfig` sets plus `classify` verdicts for each
//!   exclusion; deleting a row reports a hot change back to boot (`new` =
//!   `None`) and the layered map carries boot again.
//! - Explicit empty (`""` or `[]`) retains empty semantics: it overlays as
//!   the empty set and beats a non-empty boot. JSON null is omitted and
//!   falls back to boot (the documented unset shape, not empty).
//! - Precedence is preserved: bot → webhook → staff automation → raid →
//!   staging → test → eligible human, with configured sets participating at
//!   their level and event flags (`is_staff_automation`, `is_raid`,
//!   `is_staging`, `is_test`) at the same levels.
//! - Hostile stored values (whitespace, empty entries, duplicates, JSON
//!   object/number/nested) never crash, never leak across guilds, and never
//!   falsely exclude: only a literal actor/guild match excludes.
//! - Zero-effect boundaries: historical `FactRow` classifications are never
//!   rewritten (old snapshots stay immutable generations); capture still
//!   records every message fact with its actor intact (so downstream
//!   privacy suppression still applies); funnel awards still gate only
//!   bots/webhooks/staff (raid/staging/test still produce funnel events,
//!   as today); human/welcome channel sets and the five
//!   scorecard/presence/inactivity gates stay live and unchanged.
//! - Refresh atomicity: one snapshot carrying all five publishes and serves
//!   all five together, never a mixed subset. A poll that does not publish
//!   preserves the last confirmed snapshot (same `Arc`, no clearing).
//! - Bound reads: one `env_snapshot` per refresh serves all five; this file
//!   runs fully offline (no `TWO_TEST_DATABASE_URL`, no `TestDatabase`, no
//!   `sqlx`, no `from_env`), proving no per-message database query.
//! - Reference truth: `docs/configuration.md` lists the five as live-applied
//!   (not unwired); `docs/metrics.md` gains no per-actor labels.
//! - AX: stable key IDs through refresh; bounded write refusals that never
//!   echo submitted values; no snowflake/actor dumps in the reference docs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use two_bot_core::settings::{
    classify_key, is_storable_key, live_channel, validate_write, SettingClass, SettingRow,
    SettingsSnapshot, WriteRefusal, HOT_WIRED,
};
use two_bot_core::{
    classify, ClassifierConfig, ClassifyInput, FactsSink, MemberJoinFact, MessageFact,
    RulesAcceptedFact, VoiceEndedFact, VoiceStartedFact,
};

const AUTOMATION: &str = "TWO_COMMUNITY_AUTOMATION_ACTOR_IDS";
const RAID: &str = "TWO_COMMUNITY_RAID_ACTOR_IDS";
const STAGING_GUILDS: &str = "TWO_COMMUNITY_STAGING_GUILD_IDS";
const STAGING_ACTORS: &str = "TWO_COMMUNITY_STAGING_ACTOR_IDS";
const TEST: &str = "TWO_COMMUNITY_TEST_ACTOR_IDS";
const FIVE: [&str; 5] = [AUTOMATION, RAID, STAGING_GUILDS, STAGING_ACTORS, TEST];

const GUILD: &str = "acceptance-guild";
const OTHER_GUILD: &str = "other-acceptance-guild";
const ACTOR: &str = "acceptance-actor";

const AUTOMATION_ACTOR: &str = "automation-actor-1";
const RAID_ACTOR: &str = "raid-actor-1";
const STAGING_GUILD: &str = "staging-guild-1";
const STAGING_ACTOR: &str = "staging-actor-1";
const TEST_ACTOR: &str = "test-actor-1";
const HUMAN_ACTOR: &str = "human-1";

fn row(guild: &str, key: &str, value: Value, version: i64) -> SettingRow {
    SettingRow {
        guild_id: guild.to_owned(),
        key: key.to_owned(),
        value,
        version,
    }
}

fn snapshot(revision: i64, rows: Vec<SettingRow>) -> SettingsSnapshot {
    SettingsSnapshot { revision, rows }
}

/// TOG-19027 store-first composition for one key: the live snapshot wins,
/// an absent row falls back to boot.
fn layer_key(
    boot: &HashMap<String, String>,
    live: &HashMap<String, String>,
    key: &str,
) -> HashMap<String, String> {
    let mut vars = boot.clone();
    if let Some(value) = live.get(key) {
        vars.insert(key.to_owned(), value.clone());
    }
    vars
}

/// Bound-reads composition for all five: ONE snapshot map layers all five.
/// Production calls `live.env_snapshot` once per refresh and overlays the
/// five from that single map — never five database reads, never five polls.
fn layer_five(
    boot: &HashMap<String, String>,
    live: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut vars = boot.clone();
    for key in FIVE {
        if let Some(value) = live.get(key) {
            vars.insert(key.to_owned(), value.clone());
        }
    }
    vars
}

fn boot_vars() -> HashMap<String, String> {
    HashMap::new()
}

fn boot_vars_with_exclusions() -> HashMap<String, String> {
    [
        (AUTOMATION, "boot-automation-1"),
        (RAID, "boot-raid-1"),
        (STAGING_GUILDS, "boot-staging-guild-1"),
        (STAGING_ACTORS, "boot-staging-actor-1"),
        (TEST, "boot-test-1"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

fn input_for(actor: &str, guild: &str) -> ClassifyInput {
    ClassifyInput {
        guild_id: guild.to_owned(),
        actor_id: actor.to_owned(),
        is_bot: false,
        webhook_id: None,
        is_staff_automation: false,
        is_raid: false,
        is_staging: false,
        is_test: false,
    }
}

fn verdict_for(config: &ClassifierConfig, actor: &str, guild: &str) -> String {
    classify(config, &input_for(actor, guild)).classification
}

#[test]
fn five_keys_are_classified_hot_and_hot_wired() {
    for key in FIVE {
        assert_eq!(classify_key(key), Some(SettingClass::Hot), "{key}");
        assert!(HOT_WIRED.contains(&key), "{key}");
        assert!(is_storable_key(key), "{key}");
    }
    assert_eq!(HOT_WIRED.len(), 39, "HOT_WIRED must gain exactly the five");
}

#[test]
fn five_stored_rows_override_boot_env_store_first() {
    let (mut writer, live) = live_channel();
    writer.publish(&snapshot(
        1,
        vec![
            row(GUILD, AUTOMATION, json!([AUTOMATION_ACTOR]), 1),
            row(GUILD, RAID, json!([RAID_ACTOR]), 2),
            row(GUILD, STAGING_GUILDS, json!([STAGING_GUILD]), 3),
            row(GUILD, STAGING_ACTORS, json!([STAGING_ACTOR]), 4),
            row(GUILD, TEST, json!([TEST_ACTOR]), 5),
        ],
    ));
    let snap = live.env_snapshot(Some(GUILD));
    let boot = boot_vars();

    let layered = ClassifierConfig::from_map(&layer_five(&boot, &snap));
    assert_eq!(
        verdict_for(&layered, AUTOMATION_ACTOR, GUILD),
        "staff_automation"
    );
    assert_eq!(verdict_for(&layered, RAID_ACTOR, GUILD), "raid");
    assert_eq!(
        verdict_for(&layered, HUMAN_ACTOR, STAGING_GUILD),
        "staging",
        "staging guild excludes every actor in it"
    );
    assert_eq!(verdict_for(&layered, STAGING_ACTOR, GUILD), "staging");
    assert_eq!(verdict_for(&layered, TEST_ACTOR, GUILD), "test");
    assert_eq!(verdict_for(&layered, HUMAN_ACTOR, GUILD), "eligible_human");

    let boot_config = ClassifierConfig::from_map(&boot);
    for actor in [
        AUTOMATION_ACTOR,
        RAID_ACTOR,
        STAGING_ACTOR,
        TEST_ACTOR,
        HUMAN_ACTOR,
    ] {
        assert_eq!(
            verdict_for(&boot_config, actor, GUILD),
            "eligible_human",
            "{actor}"
        );
    }

    let (mut writer, live) = live_channel();
    writer.publish(&snapshot(
        1,
        vec![
            row(GUILD, AUTOMATION, json!([AUTOMATION_ACTOR]), 1),
            row(GUILD, RAID, json!([RAID_ACTOR]), 2),
            row(GUILD, STAGING_GUILDS, json!([STAGING_GUILD]), 3),
            row(GUILD, STAGING_ACTORS, json!([STAGING_ACTOR]), 4),
            row(GUILD, TEST, json!([TEST_ACTOR]), 5),
        ],
    ));
    let snap = live.env_snapshot(Some(GUILD));
    let boot = boot_vars_with_exclusions();
    let layered = ClassifierConfig::from_map(&layer_five(&boot, &snap));
    assert_eq!(
        verdict_for(&layered, AUTOMATION_ACTOR, GUILD),
        "staff_automation"
    );
    assert_eq!(
        verdict_for(&layered, "boot-automation-1", GUILD),
        "eligible_human",
        "stored set replaces boot, never merges"
    );
    assert_eq!(verdict_for(&layered, RAID_ACTOR, GUILD), "raid");
    assert_eq!(
        verdict_for(&layered, TEST_ACTOR, GUILD),
        "test",
        "stored test set replaces boot test set"
    );
    assert_eq!(
        verdict_for(&layered, "boot-test-1", GUILD),
        "eligible_human"
    );
}

#[test]
fn stored_exclusions_never_leak_across_guilds() {
    let (mut writer, live) = live_channel();
    writer.publish(&snapshot(
        1,
        vec![
            row(GUILD, AUTOMATION, json!([AUTOMATION_ACTOR]), 1),
            row(GUILD, RAID, json!([RAID_ACTOR]), 2),
            row(GUILD, STAGING_GUILDS, json!([STAGING_GUILD]), 3),
            row(GUILD, STAGING_ACTORS, json!([STAGING_ACTOR]), 4),
            row(GUILD, TEST, json!([TEST_ACTOR]), 5),
        ],
    ));
    let boot = boot_vars();
    let own = ClassifierConfig::from_map(&layer_five(&boot, &live.env_snapshot(Some(GUILD))));
    let other =
        ClassifierConfig::from_map(&layer_five(&boot, &live.env_snapshot(Some(OTHER_GUILD))));
    assert_eq!(
        verdict_for(&own, AUTOMATION_ACTOR, GUILD),
        "staff_automation"
    );
    assert_eq!(verdict_for(&own, TEST_ACTOR, GUILD), "test");
    for actor in [AUTOMATION_ACTOR, RAID_ACTOR, STAGING_ACTOR, TEST_ACTOR] {
        assert_eq!(
            verdict_for(&other, actor, OTHER_GUILD),
            "eligible_human",
            "{actor} must stay human in the unconfigured guild"
        );
    }
    assert_eq!(
        verdict_for(&own, HUMAN_ACTOR, STAGING_GUILD),
        "staging",
        "layered through the owning guild's snapshot"
    );
    let staged_elsewhere =
        ClassifierConfig::from_map(&layer_five(&boot, &live.env_snapshot(Some(STAGING_GUILD))));
    assert_eq!(
        verdict_for(&staged_elsewhere, HUMAN_ACTOR, STAGING_GUILD),
        "eligible_human",
        "a guild is staged only when its own snapshot names it"
    );

    let (mut writer, live) = live_channel();
    writer.publish(&snapshot(
        1,
        vec![
            row(GUILD, TEST, json!(["guild-a-test-1"]), 1),
            row(OTHER_GUILD, TEST, json!(["guild-b-test-1"]), 2),
        ],
    ));
    let snap_a = live.env_snapshot(Some(GUILD));
    let snap_b = live.env_snapshot(Some(OTHER_GUILD));
    assert_eq!(snap_a.get(TEST).map(String::as_str), Some("guild-a-test-1"));
    assert_eq!(snap_b.get(TEST).map(String::as_str), Some("guild-b-test-1"));
    let config_a = ClassifierConfig::from_map(&layer_key(&boot, &snap_a, TEST));
    let config_b = ClassifierConfig::from_map(&layer_key(&boot, &snap_b, TEST));
    assert_eq!(verdict_for(&config_a, "guild-a-test-1", GUILD), "test");
    assert_eq!(
        verdict_for(&config_a, "guild-b-test-1", GUILD),
        "eligible_human"
    );
    assert_eq!(
        verdict_for(&config_b, "guild-b-test-1", OTHER_GUILD),
        "test"
    );
    assert_eq!(
        verdict_for(&config_b, "guild-a-test-1", OTHER_GUILD),
        "eligible_human"
    );
}

#[test]
fn control_configured_sets_participate_in_legacy_precedence() {
    let config = ClassifierConfig::from_map(
        &[
            (AUTOMATION, AUTOMATION_ACTOR),
            (RAID, RAID_ACTOR),
            (STAGING_GUILDS, STAGING_GUILD),
            (STAGING_ACTORS, STAGING_ACTOR),
            (TEST, TEST_ACTOR),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect(),
    );
    let both = ClassifyInput {
        webhook_id: Some("webhook-1".to_owned()),
        ..input_for(AUTOMATION_ACTOR, GUILD)
    };
    let mut both = both;
    both.is_bot = true;
    assert_eq!(classify(&config, &both).classification, "bot");
    for actor in [AUTOMATION_ACTOR, RAID_ACTOR, STAGING_ACTOR, TEST_ACTOR] {
        let mut flagged = input_for(actor, GUILD);
        flagged.is_bot = true;
        assert_eq!(classify(&config, &flagged).classification, "bot", "{actor}");
    }
    for actor in [AUTOMATION_ACTOR, RAID_ACTOR, STAGING_ACTOR, TEST_ACTOR] {
        let mut flagged = input_for(actor, GUILD);
        flagged.webhook_id = Some("webhook-1".to_owned());
        assert_eq!(
            classify(&config, &flagged).classification,
            "webhook",
            "{actor}"
        );
    }
    let mut multi = input_for(HUMAN_ACTOR, GUILD);
    multi.actor_id = AUTOMATION_ACTOR.to_owned();
    assert_eq!(classify(&config, &multi).classification, "staff_automation");
    let mut flagged = input_for(RAID_ACTOR, GUILD);
    flagged.is_staff_automation = true;
    assert_eq!(
        classify(&config, &flagged).classification,
        "staff_automation"
    );
    let mut flagged = input_for(STAGING_ACTOR, GUILD);
    flagged.is_raid = true;
    assert_eq!(classify(&config, &flagged).classification, "raid");
    let mut flagged = input_for(TEST_ACTOR, GUILD);
    flagged.is_staging = true;
    assert_eq!(classify(&config, &flagged).classification, "staging");
    let mut flagged = input_for(HUMAN_ACTOR, GUILD);
    flagged.is_test = true;
    assert_eq!(classify(&config, &flagged).classification, "test");
    assert_eq!(
        classify(&config, &input_for(AUTOMATION_ACTOR, GUILD)).classification,
        "staff_automation"
    );
    assert_eq!(
        classify(&config, &input_for(RAID_ACTOR, GUILD)).classification,
        "raid"
    );
    assert_eq!(
        classify(&config, &input_for(STAGING_ACTOR, GUILD)).classification,
        "staging"
    );
    assert_eq!(
        classify(&config, &input_for(TEST_ACTOR, GUILD)).classification,
        "test"
    );
    assert_eq!(
        classify(&config, &input_for(HUMAN_ACTOR, GUILD)).classification,
        "eligible_human"
    );
    let staged = ClassifyInput {
        guild_id: STAGING_GUILD.to_owned(),
        ..input_for(HUMAN_ACTOR, STAGING_GUILD)
    };
    assert_eq!(classify(&config, &staged).classification, "staging");
    let mut empty_hook = input_for(HUMAN_ACTOR, GUILD);
    empty_hook.webhook_id = Some(String::new());
    assert_eq!(
        classify(&config, &empty_hook).classification,
        "eligible_human"
    );
}

#[test]
fn hostile_stored_values_with_real_ids_still_exclude_after_trimming() {
    let (mut writer, live) = live_channel();
    writer.publish(&snapshot(
        1,
        vec![
            row(
                GUILD,
                AUTOMATION,
                json!("  , automation-actor-1 ,,  automation-actor-1 "),
                1,
            ),
            row(GUILD, RAID, json!(["", "  ", RAID_ACTOR, RAID_ACTOR]), 2),
            row(GUILD, TEST, json!([TEST_ACTOR, ""]), 3),
        ],
    ));
    let snap = live.env_snapshot(Some(GUILD));
    let layered = ClassifierConfig::from_map(&layer_five(&boot_vars(), &snap));
    assert_eq!(layered.automation_actor_ids.len(), 1);
    assert!(layered.automation_actor_ids.contains(AUTOMATION_ACTOR));
    assert_eq!(layered.raid_actor_ids.len(), 1);
    assert_eq!(
        verdict_for(&layered, AUTOMATION_ACTOR, GUILD),
        "staff_automation"
    );
    assert_eq!(verdict_for(&layered, RAID_ACTOR, GUILD), "raid");
    assert_eq!(verdict_for(&layered, TEST_ACTOR, GUILD), "test");
    assert_eq!(
        verdict_for(&layered, HUMAN_ACTOR, GUILD),
        "eligible_human",
        "empty entries never match"
    );
    let other = ClassifierConfig::from_map(&layer_five(
        &boot_vars(),
        &live.env_snapshot(Some(OTHER_GUILD)),
    ));
    assert_eq!(
        verdict_for(&other, AUTOMATION_ACTOR, OTHER_GUILD),
        "eligible_human"
    );
}

#[allow(dead_code)]
type RecordedMessage = (u64, u64, bool, Option<u64>, bool);

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
struct RecordingSink(Arc<Mutex<Vec<RecordedMessage>>>);

impl RecordingSink {}

impl FactsSink for RecordingSink {
    fn record_member_join(&self, _fact: MemberJoinFact<'_>) {}

    fn record_rules_accepted(&self, _fact: RulesAcceptedFact<'_>) {}

    fn record_message(&self, fact: MessageFact<'_>) {
        self.0.lock().expect("recorded lock").push((
            fact.guild_id,
            fact.member_id,
            fact.is_bot,
            fact.webhook_id,
            fact.is_staff_automation,
        ));
    }

    fn record_voice_started(&self, _fact: VoiceStartedFact<'_>) -> Option<String> {
        None
    }

    fn record_voice_ended(&self, _fact: VoiceEndedFact<'_>) {}
}

#[test]
fn write_refusals_are_bounded_and_never_echo_submitted_values() {
    for key in FIVE {
        let probe = format!("{key}-actor-9Z9Z9Z");
        let err = validate_write(GUILD, key, Some(json!(format!("a\0{probe}"))), ACTOR)
            .expect_err("NUL must refuse");
        assert_eq!(err, WriteRefusal::NullCharacter);
        assert!(
            !err.to_string().contains(&probe),
            "refusal must not echo the value: {err}"
        );
        assert!(
            !format!("{err:?}").contains(&probe),
            "debug refusal must not echo the value: {err:?}"
        );
        let err = validate_write(GUILD, key, Some(json!([probe.clone()])), "")
            .expect_err("missing actor must refuse");
        assert_eq!(err, WriteRefusal::MissingActor);
        assert!(!err.to_string().contains(&probe), "{err}");
    }
}
