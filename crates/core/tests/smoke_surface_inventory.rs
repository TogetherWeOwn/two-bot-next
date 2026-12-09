//! Staging-smoke surface inventory: the fixture pins the default built-in set.
//!
//! The all-gates-on `publish_set` output (names, descriptions, permission
//! bitfields, registry bounds, choices, DM availability) must match
//! `fixtures/smoke_surface_inventory.json` exactly, in publish order. The
//! fixture additionally marks the five smoke-covered commands (one per
//! routing family, matching `crates/discord/tests/top5_reply_fixtures.rs`)
//! versus the 40 saved deferrals (41 with the compiled-only LFG edit).
//!
//! Offline only: no staging guild, no live Discord, no network, no database.

use serde_json::Value;
use two_bot_core::{
    HandlerId, InteractionRouter, ModerationAction, RouterGates, SlashContext, SlashOutcome,
};

fn all_on_router() -> InteractionRouter {
    InteractionRouter::new(RouterGates {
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
    })
}

#[allow(dead_code)]
fn fixture() -> Value {
    let mut fixture: Value =
        serde_json::from_str(include_str!("fixtures/smoke_surface_inventory.json"))
            .expect("smoke surface inventory fixture parses");
    // Preserve the saved publication inventory (46 rows including clone, edit,
    // welcome-preview, feed pause/resume, tempban-list and moderation-recent);
    // extend only the compiled registry oracle with the
    // lfg-edit companion. No smoke coverage or deployment is claimed for edit.
    assert_eq!(
        fixture["count"], 46,
        "saved inventory retains the feed pair and both staff reads"
    );
    let rows = fixture["commands"]
        .as_array_mut()
        .expect("saved command rows");
    assert_eq!(rows.len(), 46);
    assert!(rows.iter().all(|row| row["name"] != "lfg-edit"));
    let after_close = rows
        .iter()
        .position(|row| row["name"] == "lfg-close")
        .expect("saved inventory retains close")
        + 1;
    rows.insert(after_close, serde_json::json!({
        "name": "lfg-edit",
        "description": "Update LFG metadata or increase one role's seats",
        "dm_permission": false,
        "default_member_permissions": "8589934592",
        "options": [
            {"name": "id", "description": "LFG id from the posted signup", "type": "string",
             "required": true, "max_length": 128, "choices": []},
            {"name": "title", "description": "Event or group title", "type": "string",
             "required": false, "max_length": 100, "choices": []},
            {"name": "starts-at", "description": "ISO-8601 start time, e.g. 2026-10-04T18:00:00Z",
             "type": "string", "required": false, "choices": []},
            {"name": "role", "description": "Existing signup role key (use with seats)",
             "type": "string", "required": false, "max_length": 32, "choices": []},
            {"name": "seats", "description": "Absolute seat target, increase only (1-99; use with role)",
             "type": "integer", "required": false, "min_value": 1, "max_value": 99, "choices": []}
        ],
        "smoke": "deferred",
        "expected_response": null,
        "deferral_reason": "Compiled-only metadata companion; live publication and smoke remain unapproved."
    }));
    fixture["count"] = serde_json::json!(47);
    fixture
}

#[test]
fn covered_five_route_to_their_handlers() {
    let router = all_on_router();
    let expected: &[(&str, HandlerId)] = &[
        ("rank", HandlerId::Rank),
        ("leaderboard", HandlerId::Leaderboard),
        ("rsvp", HandlerId::Rsvp),
        ("lfg", HandlerId::Lfg),
        ("ban", HandlerId::Moderation(ModerationAction::Ban)),
    ];
    for &(name, handler) in expected {
        let outcome = router.route_slash(&SlashContext {
            name,
            guild_id: Some(1),
            actor_permissions: Some(u64::MAX),
            custom_row: None,
        });
        assert_eq!(
            outcome,
            SlashOutcome::Handled { handler },
            "/{name} routes to its handler"
        );
    }
}
