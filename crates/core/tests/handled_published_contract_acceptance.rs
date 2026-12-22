//! Protected acceptance: the publish set equals the handled set.
//!
//! Every slash name the router publishes must route to a handler, and every
//! name `/help` lists must be routable. The voice set is the single designed
//! exception: those names publish but route `Ignore` (the voice sink answers
//! them; `router.rs` yields silently). `/templateassistant` is published and
//! listed yet routes `Unknown` ("no handler yet") — the only published
//! command in that state — so the contract tests below fail until the builder
//! unpublishes it. The parity and matrix controls pass before and after.
//!
//! No guild, no network, no database. The builder must not edit this file;
//! GREEN comes from the production fix (unpublish), never from test edits.

use std::collections::HashSet;
use two_bot_core::command_permissions::command_permission;
use two_bot_core::router::{InteractionRouter, RouterGates, SlashContext, SlashOutcome};
use two_bot_core::voice_rooms::voice_commands;

const GUILD: u64 = 2222;
const PERMS: u64 = u64::MAX;

fn all_gates_on() -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD),
        scorecard: true,
        automations: true,
        announcements: true,
        moderation: true,
        voice: true,
        voice_assistant: true,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    }
}

fn ctx(name: &str) -> SlashContext<'_> {
    SlashContext {
        name,
        guild_id: Some(GUILD),
        actor_permissions: Some(PERMS),
        custom_row: None,
    }
}

/// Names published by the public voice set. They route `Ignore` by design —
/// the voice sink owns them — so they are outside the handled contract.
fn voice_names() -> HashSet<String> {
    voice_commands().into_iter().map(|def| def.name).collect()
}

#[test]
fn every_published_non_voice_command_routes_to_a_handler() {
    let router = InteractionRouter::new(all_gates_on());
    let defs = router.publish_set(&[]).expect("full set assembles");
    let voice = voice_names();
    let mut unhandled = Vec::new();
    for def in &defs {
        if voice.contains(&def.name) {
            continue;
        }
        match router.route_slash(&ctx(&def.name)) {
            SlashOutcome::Handled { .. } => {}
            other => unhandled.push((def.name.clone(), format!("{other:?}"))),
        }
    }
    assert!(
        unhandled.is_empty(),
        "published but unhandled (no published command may lack a handler): {unhandled:?}"
    );
}

#[test]
fn every_published_non_voice_command_has_a_permission_row() {
    let router = InteractionRouter::new(all_gates_on());
    let defs = router.publish_set(&[]).expect("full set assembles");
    let voice = voice_names();
    let mut missing = Vec::new();
    for def in &defs {
        if voice.contains(&def.name) {
            continue;
        }
        if command_permission(&def.name).is_none() {
            missing.push(def.name.clone());
        }
    }
    assert!(
        missing.is_empty(),
        "published but without a COMMAND_PERMISSIONS row: {missing:?}"
    );
}
