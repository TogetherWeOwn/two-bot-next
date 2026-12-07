//! FUTURE-API contract: central consumers derive from the descriptor registry.
//!
//! NOT compiled today (see `README.md`). Phase 2 of the descriptor migration:
//! it needs the foundation interface AND the shipping commands moved into their
//! own descriptors. Enable it only for the PR that completes that move; before
//! then the foundation file alone is the gate. The builder must never edit this
//! file.
//!
//! The oracle is `frozen_baseline.rs`, hand-written from the legacy behavior.
//! Nothing here derives an expectation from the registry under test.

#[path = "frozen_baseline.rs"]
mod frozen_baseline;

use frozen_baseline::{gate_env_flag, FROZEN, MEMBER_HANDLER_GAPS};
use frozen_e2e::FROZEN_E2E;
use two_bot_core::command_descriptor::{CommandDescriptor, DescriptorRegistry, HelpPlacement};
use two_bot_core::command_permissions::{CommandSurface, COMMAND_PERMISSIONS};
use two_bot_core::commands::PERM_MANAGE_GUILD;
use two_bot_core::e2e_matrix::{e2e_command_matrix, E2eGate};
use two_bot_core::{
    help_text, help_text_with_registry, CommandDefinition, HandlerId, InteractionRouter,
    RouterGates, RouterRefusal, SlashContext,
};

const GUILD: u64 = 2222;

#[derive(Debug, Clone, Copy)]
struct On {
    scorecard: bool,
    automations: bool,
    announcements: bool,
    moderation: bool,
    voice: bool,
}

fn gate_sets() -> Vec<RouterGates> {
    (0u8..32)
        .map(|bits| {
            let on = On {
                scorecard: bits & 1 != 0,
                automations: bits & 2 != 0,
                announcements: bits & 4 != 0,
                moderation: bits & 8 != 0,
                voice: bits & 16 != 0,
            };
            RouterGates {
                configured_guild: Some(GUILD),
                scorecard: on.scorecard,
                automations: on.automations,
                announcements: on.announcements,
                moderation: on.moderation,
                voice: on.voice,
                voice_assistant: false,
                tickets: true,
                self_roles: true,
                onboarding_picker: true,
                session_picker: true,
            }
        })
        .collect()
}

fn route(router: &InteractionRouter, name: &str, guild: Option<u64>, bits: Option<u64>) -> String {
    format!(
        "{:?}",
        router.route_slash(&SlashContext {
            name,
            guild_id: guild,
            actor_permissions: bits,
            custom_row: None,
        })
    )
}

// ---------------------------------------------------------------------------
// The shipping registry reproduces the frozen contract
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Consumers are derived, not parallel
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// End state: no parallel per-command lists in the central consumers
// ---------------------------------------------------------------------------

/// The production part of a source file: everything before its test module,
/// with line comments removed so prose cannot hide or fake a match.
fn production_source(source: &str) -> String {
    let cut = source.find("#[cfg(test)]").unwrap_or(source.len());
    source[..cut]
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}
