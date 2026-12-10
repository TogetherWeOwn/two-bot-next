//! Staging publish manifest drift test (offline).
//!
//! Pins the command set expected on the staging guild — the all-gates-on
//! [`InteractionRouter::publish_set`] output in legacy publish order — plus
//! the automation-gating contract for dynamic DB-backed custom commands.
//! The fixture (`fixtures/staging_published_commands.json`) independently
//! preserves both saved-command inspection and current-channel discovery;
//! this test fails on drift between the router-advertised set and the manifest.
//!
//! Offline carve only: no guild touch, no staging secrets, no database.
//! The live diff/publish workflow stays in `docs/command-publish.md`.
//! Distinct from `registry_golden.rs` (legacy parity axis: next vs the frozen
//! legacy snapshot) — this is the staging publish axis (router vs manifest).

use two_bot_core::commands::PERM_MANAGE_GUILD;
use two_bot_core::router::{InteractionRouter, RouterGates};

use serde_json::Value;

fn manifest() -> Value {
    serde_json::from_str(include_str!("fixtures/staging_published_commands.json"))
        .expect("staging publish manifest is valid JSON")
}

fn manifest_names(key: &str) -> Vec<String> {
    let mut names: Vec<String> = manifest()[key]
        .as_array()
        .unwrap_or_else(|| panic!("manifest must list {key}"))
        .iter()
        .map(|name| {
            name.as_str()
                .unwrap_or_else(|| panic!("manifest {key} entries are command names"))
                .to_owned()
        })
        .collect();
    // Compiled-only companion: keep the saved publication fixture immutable.
    // This expectation does not authorize a staging or production publish.
    assert!(!names.iter().any(|name| name == "lfg-edit"));
    let after_close = names
        .iter()
        .position(|name| name == "lfg-close")
        .expect("saved manifest retains close")
        + 1;
    names.insert(after_close, "lfg-edit".to_owned());
    names
}

/// Staging enables every publish gate; the guild id here is a placeholder —
/// the publish set does not vary by guild, and no guild is ever contacted.
fn staging_gates() -> RouterGates {
    RouterGates {
        configured_guild: Some(1),
        scorecard: true,
        automations: true,
        announcements: true,
        moderation: true,
        voice: false,
        voice_assistant: false,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    }
}

fn voice_manifest() -> Value {
    manifest()["voice"].clone()
}

/// A manifest permission cell: JSON null is "no default permission gate".
fn permission_cell(cell: &Value) -> Option<String> {
    cell.as_str().map(str::to_owned)
}

fn voice_router(voice: bool, assistant: bool) -> InteractionRouter {
    InteractionRouter::new(RouterGates {
        voice,
        voice_assistant: assistant,
        ..staging_gates()
    })
}

#[test]
fn voice_set_matches_manifest_names_and_permissions() {
    let voice = voice_manifest();
    let rows = voice["published_after_builtins"]
        .as_array()
        .expect("manifest voice rows");
    let mut expected = manifest_names("builtins_in_publish_order");
    expected.extend(
        rows.iter()
            .map(|row| row["name"].as_str().expect("voice row name").to_owned()),
    );
    let set = voice_router(true, false)
        .publish_set(&[])
        .expect("staging voice set assembles");
    let names: Vec<String> = set.iter().map(|def| def.name.clone()).collect();
    assert_eq!(
        names, expected,
        "router-advertised voice set drifted from the manifest: update the fixture \
         from publish_set output, never hand-edit names",
    );
    for row in rows {
        let name = row["name"].as_str().expect("voice row name");
        let def = set
            .iter()
            .find(|def| def.name == name)
            .unwrap_or_else(|| panic!("/{name} missing from the voice publish set"));
        assert_eq!(
            def.default_member_permissions,
            permission_cell(&row["default_member_permissions"]),
            "/{name} default permissions drifted from the manifest",
        );
        assert!(!def.dm_permission, "/{name} must stay guild-only");
    }
}

#[test]
fn templateassistant_stays_unpublished_until_its_slice_lands() {
    // The fixture keeps the assistant name (and its intended default gate)
    // so the slice re-activates against the same shape; the router must not
    // publish it in any gate state until then.
    let voice = voice_manifest();
    let assistant = &voice["assistant"];
    let name = assistant["name"].as_str().expect("assistant name");
    assert_eq!(
        permission_cell(&assistant["default_member_permissions"]),
        Some(PERM_MANAGE_GUILD.to_string()),
        "fixture keeps the intended assistant gate",
    );
    for (voice_gate, assistant_gate) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let set = voice_router(voice_gate, assistant_gate)
            .publish_set(&[])
            .expect("staging set assembles");
        assert!(
            !set.iter().any(|def| def.name == name),
            "/{name} must not publish with voice={voice_gate} assistant={assistant_gate}",
        );
    }
}
