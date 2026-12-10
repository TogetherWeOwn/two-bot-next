//! Acceptance corpus: hostile dashboard settings maps against the pure
//! `from_map` parsers (`AssistantConfig`, `ModerationGates`, `DisableGates`).
//!
//! Written from the documented contracts only (module docs on each parser,
//! `docs/command-wiring-security.md` TA-04, and the fuzz target's stated
//! properties). Every parser must fail closed — refused-or-ignored per its
//! existing contract — with no panic, hang or allocation beyond the input,
//! and no rendering of supplied values in errors or `Debug` output. Valid
//! maps must parse byte-identically; unknown keys must be ignored.
//!
//! Run: `python3 scripts/cargo_cache.py run -- test -p two-bot-core --test settings_map_hostile`

use std::collections::HashMap;

use two_bot_core::moderation::{ModerationGateError, ModerationGates};
use two_bot_core::voice_assistant::AssistantConfig;

const MARKER: &str = "hostilemarker7f3a";
const VALID_ROLE: &str = "234567890123456789";

fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

// --- AssistantConfig -------------------------------------------------------

#[test]
fn assistant_non_http_or_scheme_only_endpoints_disabled() {
    for endpoint in [
        "ftp://assistant.example.test",
        "javascript:alert",
        "assistant.example.test",
        "//assistant.example.test",
        "http:/\\assistant.example.test",
        "http://",
        "https://",
        "https://   ",
        "https:assistant.example.test",
        "null",
        "true",
        "123",
        "{}",
        "[]",
    ] {
        assert_eq!(
            AssistantConfig::from_map(&map(&[
                ("TWO_ASSISTANT_ENDPOINT", endpoint),
                ("TWO_ASSISTANT_API_KEY", "fixture-assistant-credential"),
            ])),
            None,
            "endpoint {endpoint:?} must stay disabled"
        );
    }
}

#[test]
fn assistant_debug_never_renders_supplied_values() {
    // TA-04: even an endpoint path may carry credentials. Userinfo is now
    // refused by TA-02; use an admitted path/model to exercise Debug itself.
    let config = AssistantConfig::from_map(&map(&[
        (
            "TWO_ASSISTANT_ENDPOINT",
            &format!("https://assistant.example.test/{MARKER}/v1"),
        ),
        ("TWO_ASSISTANT_MODEL", MARKER),
        ("TWO_ASSISTANT_API_KEY", "fixture-assistant-credential"),
    ]));
    let Some(config) = config else {
        panic!("path sentinel with a bound credential must enable the assistant");
    };
    for rendered in [format!("{config:?}"), format!("{config:#?}")] {
        assert!(
            !rendered.contains(MARKER),
            "Debug output must not render supplied endpoint/model values"
        );
    }
}

// --- ModerationGates -------------------------------------------------------

#[test]
fn moderation_flag_strictly_one() {
    for value in ["true", "yes", "0", "01", " 1", "1 ", "1\n", "-1", "１", ""] {
        let Ok(gates) = ModerationGates::from_map(&map(&[
            ("TWO_MODERATION", value),
            ("TWO_OWEN_USER_ID", "not-a-snowflake"),
        ])) else {
            panic!("non-\"1\" flag means disabled; the owner id is validated only while enabled");
        };
        assert!(!gates.enabled, "flag value {value:?} must not enable");
    }
}

#[test]
fn moderation_enabled_requires_snowflake_owner() {
    let big_digits = "1".repeat(1_000_000);
    for owner in [
        "",
        "123",
        "1234567890123456",
        "123456789012345678901",
        "12345678901234567a",
        "+123456789012345678",
        " 123456789012345678",
        "123456789012345678 ",
        "12345678 9012345678",
        "１２３４５６７８９０１２３４５６７８",
        MARKER,
        &big_digits,
    ] {
        assert_eq!(
            ModerationGates::from_map(&map(&[
                ("TWO_MODERATION", "1"),
                ("TWO_OWEN_USER_ID", owner),
            ])),
            Err(ModerationGateError::InvalidOwenUserId),
            "owner of length {} must be refused",
            owner.len()
        );
    }
    // Snowflake length window: 17 and 20 digits both accepted.
    for owner in ["12345678901234567", "12345678901234567890"] {
        assert!(
            ModerationGates::from_map(&map(&[
                ("TWO_MODERATION", "1"),
                ("TWO_OWEN_USER_ID", owner),
            ]))
            .is_ok(),
            "owner length {} is in the snowflake window",
            owner.len()
        );
    }
}

#[test]
fn moderation_protected_roles_hostile_shapes_refused() {
    let big_token = "7".repeat(1_000_000);
    for roles in [
        format!("{VALID_ROLE},,345678901234567890"),
        format!("{VALID_ROLE},"),
        format!(",{VALID_ROLE}"),
        ",".to_owned(),
        " ".to_owned(),
        format!(" {VALID_ROLE}"),
        format!("{VALID_ROLE} "),
        format!("{VALID_ROLE}, 345678901234567890"),
        format!("{VALID_ROLE};345678901234567890"),
        format!("{VALID_ROLE}\n345678901234567890"),
        big_token,
    ] {
        assert_eq!(
            ModerationGates::from_map(&map(&[(
                "TWO_MODERATION_PROTECTED_ROLE_IDS",
                roles.as_str()
            )])),
            Err(ModerationGateError::InvalidProtectedRoleId),
            "protected-role list starting {:?} must be refused",
            &roles[..roles.len().min(24)]
        );
    }
}

// --- DisableGates ----------------------------------------------------------

// --- Cross-cutting ---------------------------------------------------------
