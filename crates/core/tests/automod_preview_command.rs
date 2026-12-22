//! Slice 2: `/automod-preview` command definition + permission row (unpublished).
//!
//! The definition is pinned here but stays dark until the publication slice:
//! routed and adjudicated, absent from `publish_set`, reserved against custom
//! rows. Covers spec §3.1 (options), §4.1 (ManageGuild, router-enforced) and
//! the T8 permission-matrix shape. Offline only.

use two_bot_core::commands::PERM_MANAGE_GUILD;
use two_bot_core::{
    HandlerId, InteractionRouter, RouterGates, RouterRefusal, SlashContext, SlashOutcome,
};

const GUILD: u64 = 2222;

fn all_on() -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD),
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

fn ctx(name: &str, guild_id: Option<u64>, perms: Option<u64>) -> SlashContext<'_> {
    SlashContext {
        name,
        guild_id,
        actor_permissions: perms,
        custom_row: None,
    }
}

#[test]
fn routes_for_manage_guild_and_refuses_without() {
    let router = InteractionRouter::new(all_on());
    for perms in [Some(PERM_MANAGE_GUILD), Some(u64::MAX)] {
        assert_eq!(
            router.route_slash(&ctx("automod-preview", Some(GUILD), perms)),
            SlashOutcome::Handled {
                handler: HandlerId::AutomodPreview
            },
            "ManageGuild bits {perms:?} reach the handler"
        );
    }
    for perms in [Some(0), Some(8192), Some(1_099_511_627_776), None] {
        assert_eq!(
            router.route_slash(&ctx("automod-preview", Some(GUILD), perms)),
            SlashOutcome::Refuse {
                refusal: RouterRefusal::AutomodPreviewPermission
            },
            "moderator-level bits {perms:?} get the Manage Server refusal"
        );
    }
    assert_eq!(
        RouterRefusal::AutomodPreviewPermission.message(),
        "You need the Manage Server permission to use /automod-preview. Ask a server admin to grant it.",
    );
}
