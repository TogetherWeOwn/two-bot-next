//! Protected discovery contract for the read-only /myroom voice command.
//! Keep this file unchanged in the paired implementation. Existing staging
//! manifest/reference-doc tests own byte-for-byte compatibility pin updates.

use two_bot_core::{InteractionRouter, RouterGates, SlashContext, SlashOutcome};

const GUILD: u64 = 2222;

fn gates(voice: bool, assistant: bool) -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD),
        scorecard: false,
        automations: false,
        announcements: false,
        moderation: false,
        voice,
        voice_assistant: assistant,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

#[test]
fn myroom_shared_router_yields_to_the_voice_sink_even_with_a_same_named_custom_row() {
    // Break caught: published-but-unclaimed command, admin permission check,
    // or a custom command taking precedence over the private room read.
    let router = InteractionRouter::new(gates(true, false));
    assert!(router.voice_owns_command("myroom"));
    for permissions in [None, Some(0), Some(u64::MAX)] {
        for custom_row in [None, Some(true), Some(false)] {
            let context = SlashContext {
                name: "myroom",
                guild_id: Some(GUILD),
                actor_permissions: permissions,
                custom_row,
            };
            assert_eq!(router.route_slash(&context), SlashOutcome::Ignore);
        }
    }
}

#[test]
fn control_voice_off_does_not_claim_or_advertise_myroom() {
    let router = InteractionRouter::new(gates(false, false));
    assert!(!router.voice_owns_command("myroom"));
    assert_eq!(
        router.route_slash(&SlashContext {
            name: "myroom",
            guild_id: Some(GUILD),
            actor_permissions: Some(0),
            custom_row: None,
        }),
        SlashOutcome::Unknown
    );
}
