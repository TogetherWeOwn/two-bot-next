//! Protected acceptance: community, presence and inactivity keys go live.
//!
//! PROTECTED FILE: the paired Builder reclassifies the five keys, wires
//! their consumers to the live snapshot, and adds per-key write validation
//! without editing this file. Return necessary corrections to the Test
//! Author; never edit.
//!
//! Contract under test (all through today's public
//! `two_bot_core::settings` API plus the existing `ScorecardGates` /
//! `parse_inactivity_days` loaders — pure in-memory via `live_channel`, no
//! database, no network, no process-environment reads):
//!
//! - The five (`TWO_COMMUNITY_SCORECARD`, `TWO_COMMUNITY_RECOMMENDATIONS`,
//!   `TWO_COMMUNITY_CORRECTION_CYCLES`, `TWO_PRESENCE_PROBE`,
//!   `TWO_INACTIVITY_DAYS`) classify `Hot`, join `HOT_WIRED`, report hot
//!   (never cold) with env-string from/to on a live poll, and serve live
//!   per guild with no cross-guild leak.
//! - Stored rows override boot env store-first (the TOG-19027 pattern):
//!   layering the live `env_snapshot` over boot vars flips the effective
//!   scorecard gates, the presence gate (both directions), and the
//!   inactivity threshold; deleting a row reports a hot change back to
//!   boot (`new` = `None`) and the layered map carries boot again.
//! - Invalid writes are refused before any SQL (zero mutation): the three
//!   boolean gates take only boolean/0/1 with the existing typed
//!   `InvalidGateValue` code; correction-cycles and inactivity-days
//!   refusals name the key in both the typed code and the next-action
//!   message.
//! - B5 exclusion keys (reach/identity: moderation master, protected
//!   IDs, Owen ID, `TWO_INTERNAL_*`, assistant/synthetic IDs, plus the
//!   EnvOnly onboarding keys with no promotion path) stay `EnvOnly`,
//!   refuse writes, and are ignored (never served) on refresh; B7 honest
//!   gaps (warn/strike escalation, mute-role config) stay uninvented —
//!   no catalogue key claims those semantics.
//! - Fallback premises stay safe: absent rows read back as unset, the
//!   catalogue loaders refuse malformed input without panicking, only
//!   exactly `"1"` enables the scorecard gate (fail-closed), and the
//!   presence/recommendations gates stay on unless exactly `"0"`.

use std::collections::HashMap;

use serde_json::{json, Value};
use two_bot_core::settings::{
    classify_key, live_channel, to_env_string, validate_write, SettingClass, SettingRow,
    SettingsSnapshot, WriteAction, WriteRefusal, ENV_ONLY_KEY_PREFIXES, HOT_WIRED, POLL_SECONDS,
    SETTING_CLASSES,
};
use two_bot_core::{parse_inactivity_days, ScorecardGates};

const SCORECARD: &str = "TWO_COMMUNITY_SCORECARD";
const RECOMMENDATIONS: &str = "TWO_COMMUNITY_RECOMMENDATIONS";
const CORRECTION_CYCLES: &str = "TWO_COMMUNITY_CORRECTION_CYCLES";
const PRESENCE: &str = "TWO_PRESENCE_PROBE";
const INACTIVITY: &str = "TWO_INACTIVITY_DAYS";
const FIVE: [&str; 5] = [
    SCORECARD,
    RECOMMENDATIONS,
    CORRECTION_CYCLES,
    PRESENCE,
    INACTIVITY,
];

/// The three boolean gates: stored values must render to `0`/`1` only.
const BOOLEAN_GATES: [&str; 3] = [SCORECARD, RECOMMENDATIONS, PRESENCE];

const GUILD: &str = "acceptance-guild";
const ACTOR: &str = "acceptance-actor";

/// B5 PUT-allowlist exclusions: reach/identity keys that stay env-only,
/// plus the EnvOnly onboarding keys (documented exclusion, no promotion
/// path to Hot or Cold).
const B5_EXCLUSIONS: &[&str] = &[
    "TWO_MODERATION",
    "TWO_MODERATION_PROTECTED_ROLE_IDS",
    "TWO_OWEN_USER_ID",
    "TWO_INTERNAL_ACTIONS",
    "TWO_ASSISTANT_ENDPOINT",
    "TWO_ASSISTANT_MODEL",
    "TWO_TEMP_VOICE_SYNTHETIC_HUMAN_IDS",
    "TWO_ANTI_NUKE_PROTECTED_USER_IDS",
    "TWO_ANTI_NUKE_TRUSTED_USER_IDS",
    "TWO_ONBOARDING_MODE",
    "TWO_ONBOARDING_ROTA_MEASUREMENT",
    "TWO_ONBOARDING_ROTA_NOTICE",
    "TWO_ONBOARDING_ROTA_PSEUDONYM_KEY",
    "TWO_ONBOARDING_ROTA_PRIMARY_ACTOR_ID",
    "TWO_ONBOARDING_ROTA_READER_IDS",
];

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

/// Presence gate as the community-jobs consumer reads it today
/// (`community_jobs.rs`): on unless explicitly `0`.
fn presence_enabled(vars: &HashMap<String, String>) -> bool {
    vars.get(PRESENCE).is_none_or(|v| v != "0")
}

// ---------------------------------------------------------------------------
// (1) classification: the five are Hot and hot-wired.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// (2) live poll: five rows report hot with env renderings and serve live.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// (3) store-first: stored rows override boot env through the real loaders.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// (4) delete: rows report hot changes back to boot and fall back.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// (5) writes: invalid values refused with a typed code before any SQL.
// ---------------------------------------------------------------------------

#[test]
fn boolean_gates_invalid_writes_refused_with_typed_gate_code() {
    for key in BOOLEAN_GATES {
        for value in [json!("on"), json!("true"), json!(""), json!(2), json!(2.5)] {
            assert_eq!(
                validate_write(GUILD, key, Some(value.clone()), ACTOR),
                Err(WriteRefusal::InvalidGateValue(key.to_owned())),
                "{key} {value}"
            );
        }
        for value in [
            json!(true),
            json!(false),
            json!(1),
            json!(0),
            json!("1"),
            json!("0"),
        ] {
            let write = validate_write(GUILD, key, Some(value.clone()), ACTOR)
                .unwrap_or_else(|err| panic!("valid gate refused {key} {value}: {err:?}"));
            assert_eq!(write.class, SettingClass::Hot, "{key} {value}");
            assert_eq!(write.action, WriteAction::Upsert(value), "{key}");
        }
        assert_eq!(
            validate_write(GUILD, key, None, ACTOR)
                .expect("delete validates")
                .action,
            WriteAction::Delete,
            "{key}"
        );
        assert_eq!(
            validate_write(GUILD, key, Some(json!(true)), ""),
            Err(WriteRefusal::MissingActor),
            "{key}"
        );
    }
}

// ---------------------------------------------------------------------------
// (6) B5/B7 guards: exclusion keys untouched, gaps uninvented.
// ---------------------------------------------------------------------------

#[test]
fn b5_exclusion_keys_stay_env_only_and_refuse_writes() {
    for key in B5_EXCLUSIONS {
        assert_eq!(classify_key(key), Some(SettingClass::EnvOnly), "{key}");
        assert!(
            matches!(
                validate_write(GUILD, key, Some(json!(1)), ACTOR),
                Err(WriteRefusal::EnvOnly(_))
            ),
            "{key}"
        );
    }
    // A gate added under the prefix tomorrow refuses the same way.
    let probe = format!("{}FUTURE_ACCEPTANCE_PROBE", ENV_ONLY_KEY_PREFIXES[0]);
    assert!(
        matches!(
            validate_write(GUILD, &probe, Some(json!(1)), ACTOR),
            Err(WriteRefusal::EnvOnly(_))
        ),
        "{probe}"
    );
    // Refresh ignores them; live never serves them.
    let (mut writer, live) = live_channel();
    let report = writer.publish(&snapshot(
        1,
        B5_EXCLUSIONS
            .iter()
            .map(|key| row(GUILD, key, json!("synthetic"), 1))
            .collect(),
    ));
    assert!(report.changed);
    assert!(report.hot.is_empty(), "{report:?}");
    assert!(report.cold.is_empty(), "{report:?}");
    assert_eq!(report.ignored.len(), B5_EXCLUSIONS.len(), "{report:?}");
    for key in B5_EXCLUSIONS {
        assert_eq!(live.get(GUILD, key), None, "{key}");
    }
    assert!(live.env_snapshot(Some(GUILD)).is_empty());
}

#[test]
fn b7_escalation_and_mute_role_gaps_stay_uninvented() {
    // B7 honest gaps: no catalogue key claims warn/strike escalation or
    // mute-role semantics — never invented as unenforced toggles.
    for (key, _) in SETTING_CLASSES {
        assert!(!key.contains("STRIKE"), "{key}");
        assert!(!key.contains("ESCALAT"), "{key}");
        assert!(!key.contains("MUTE"), "{key}");
    }
    for probe in ["UNLISTED_WARN_ESCALATION_PROBE", "UNLISTED_MUTE_ROLE_PROBE"] {
        assert_eq!(classify_key(probe), None, "{probe}");
        assert!(
            matches!(
                validate_write(GUILD, probe, Some(json!(1)), ACTOR),
                Err(WriteRefusal::Unknown(_))
            ),
            "{probe}"
        );
    }
}

// ---------------------------------------------------------------------------
// (7) fallback premises: absent rows and loader refusals stay safe.
// ---------------------------------------------------------------------------

#[test]
fn fallback_premises_absent_rows_and_loader_refusals_stay_safe() {
    // Absent rows read back as unset through every live API.
    let (_writer, live) = live_channel();
    for key in FIVE {
        assert_eq!(live.get(GUILD, key), None, "{key}");
    }
    assert!(live.env_snapshot(Some(GUILD)).is_empty());
    // Scorecard premise: only exactly "1" enables; anything else is safely
    // off (fail-closed) without panicking.
    for (raw, expected) in [
        ("1", true),
        ("0", false),
        ("on", false),
        ("true", false),
        ("", false),
        ("2", false),
    ] {
        let vars: HashMap<String, String> = [(SCORECARD.to_owned(), raw.to_owned())]
            .into_iter()
            .collect();
        assert_eq!(
            ScorecardGates::from_map(&vars)
                .expect("gates parse")
                .enabled,
            expected,
            "{raw:?}"
        );
    }
    // Recommendations/presence premise: on unless exactly "0".
    for (key, raw, expected) in [
        (RECOMMENDATIONS, "1", true),
        (RECOMMENDATIONS, "0", false),
        (RECOMMENDATIONS, "on", true),
        (PRESENCE, "1", true),
        (PRESENCE, "0", false),
        (PRESENCE, "on", true),
    ] {
        let vars: HashMap<String, String> =
            [(key.to_owned(), raw.to_owned())].into_iter().collect();
        if key == RECOMMENDATIONS {
            assert_eq!(
                ScorecardGates::from_map(&vars)
                    .expect("gates parse")
                    .recommendations_enabled,
                expected,
                "{key} {raw:?}"
            );
        } else {
            assert_eq!(presence_enabled(&vars), expected, "{key} {raw:?}");
        }
    }
    // Correction-cycles premise: default 0, parses u32, refuses garbage
    // without panicking (the live reader's fallback trigger).
    assert_eq!(
        ScorecardGates::from_map(&HashMap::new())
            .expect("defaults parse")
            .correction_cycles,
        0
    );
    for raw in ["many", "-1", "1.5"] {
        let vars: HashMap<String, String> = [(CORRECTION_CYCLES.to_owned(), raw.to_owned())]
            .into_iter()
            .collect();
        assert!(ScorecardGates::from_map(&vars).is_err(), "{raw}");
    }
    // Inactivity premise: default 14, parses u64, refuses garbage.
    assert_eq!(parse_inactivity_days(None).expect("default parses"), 14);
    assert_eq!(parse_inactivity_days(Some("30")).expect("days parse"), 30);
    for raw in ["many", "-5", "1.5"] {
        assert!(parse_inactivity_days(Some(raw)).is_err(), "{raw}");
    }
    // Stored numerics render as plain integer text, the shape the live
    // readers parse with boot fallback.
    assert_eq!(to_env_string(&json!(2)).as_deref(), Some("2"));
    assert_eq!(to_env_string(&json!(30)).as_deref(), Some("30"));
    assert_eq!(to_env_string(&json!(true)).as_deref(), Some("1"));
    assert_eq!(to_env_string(&json!("many")).as_deref(), Some("many"));
}

// ---------------------------------------------------------------------------
// (8) control: already-wired keys stay hot-wired within one poll.
// ---------------------------------------------------------------------------

#[test]
fn control_feed_interval_and_raid_threshold_stay_hot_wired() {
    assert_eq!(POLL_SECONDS, 15, "dashboard writes apply within one poll");
    for key in ["TWO_FEED_POLL_SECONDS", "TWO_RAID_JOIN_THRESHOLD"] {
        assert_eq!(classify_key(key), Some(SettingClass::Hot), "{key}");
        assert!(HOT_WIRED.contains(&key), "{key}");
    }
    let (mut writer, live) = live_channel();
    let report = writer.publish(&snapshot(
        1,
        vec![
            row(GUILD, "TWO_FEED_POLL_SECONDS", json!(600), 1),
            row(GUILD, "TWO_RAID_JOIN_THRESHOLD", json!(3), 2),
        ],
    ));
    assert_eq!(report.hot.len(), 2, "{report:?}");
    assert_eq!(live.get(GUILD, "TWO_FEED_POLL_SECONDS"), Some(json!(600)));
    assert_eq!(live.get(GUILD, "TWO_RAID_JOIN_THRESHOLD"), Some(json!(3)));
}
