//! Independent parity-document, publication and runtime authorization contract.

use std::collections::HashSet;
use two_bot_core::command_permissions::{command_permission, CommandSurface, COMMAND_PERMISSIONS};
use two_bot_core::{
    HandlerId, InteractionRouter, ModerationAction, RouterGates, SlashContext, SlashOutcome,
};

const GUILD: u64 = 1545644954272137297;
const APP: u64 = 1469137636663758888;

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

#[test]
fn every_retained_command_rechecks_resolved_permissions_before_returning_a_handler() {
    let mut router = InteractionRouter::new(all_on());
    router.enable_mod_preflight(APP);
    router.enable_home_stats(APP);
    for row in COMMAND_PERMISSIONS
        .iter()
        .filter(|row| row.surface == CommandSurface::BuiltinSlash)
    {
        let ctx = |actor_permissions| SlashContext {
            name: row.command,
            guild_id: Some(GUILD),
            actor_permissions,
            // Even a same-named enabled custom row cannot bypass a builtin.
            custom_row: Some(true),
        };
        for permissions in [
            None,
            Some(0),
            Some(1 << 3),
            Some(!row.required_permissions),
            Some(!(row.required_permissions | (1 << 3))),
        ] {
            let outcome = router.route_slash(&ctx(permissions));
            let staff_admin = matches!(row.command, "game-mix" | "stats")
                && permissions.is_some_and(|bits| bits & (1 << 3) != 0);
            if row.required_permissions == 0 || staff_admin {
                assert!(
                    matches!(outcome, SlashOutcome::Handled { .. }),
                    "{}: {outcome:?}",
                    row.command
                );
            } else {
                assert!(
                    matches!(outcome, SlashOutcome::Refuse { .. }),
                    "{}: {outcome:?}",
                    row.command
                );
            }
        }
        for permissions in [
            row.required_permissions,
            row.required_permissions | (1 << 60),
            u64::MAX,
        ] {
            assert!(
                matches!(
                    router.route_slash(&ctx(Some(permissions))),
                    SlashOutcome::Handled { .. }
                ),
                "{}",
                row.command
            );
        }
    }
}

#[test]
fn every_routed_builtin_name_has_a_permission_row() {
    let mut router = InteractionRouter::new(all_on());
    router.enable_mod_preflight(APP);
    router.enable_home_stats(APP);
    let published = router.publish_set(&[]).unwrap();
    let mut universe: HashSet<&str> = published
        .iter()
        .map(|definition| definition.name.as_str())
        .collect();
    universe.extend(
        COMMAND_PERMISSIONS
            .iter()
            .filter(|row| row.surface == CommandSurface::BuiltinSlash)
            .map(|row| row.command),
    );
    universe.extend(
        ModerationAction::ALL
            .iter()
            .map(|action| action.command_name()),
    );
    // The router safety argument, pinned: `permission_allowed` unwraps the
    // permission row for every name `route_builtin` matches, so each one must
    // resolve. Probing through `route_slash` with no custom row keeps an
    // unrouted name visible as `Unknown` instead of the custom fallthrough.
    let mut routed = 0;
    for name in universe {
        match router.route_slash(&SlashContext {
            name,
            guild_id: Some(GUILD),
            actor_permissions: Some(u64::MAX),
            custom_row: None,
        }) {
            SlashOutcome::Handled { handler } => {
                assert_ne!(
                    handler,
                    HandlerId::AutomationCustom,
                    "{name} fell through to the custom path"
                );
                assert!(
                    command_permission(name).is_some(),
                    "{name} routes as a builtin but has no permission row"
                );
                routed += 1;
            }
            other => panic!("{name} is published or retained but does not route: {other:?}"),
        }
    }
    assert_eq!(routed, 52, "every retained builtin routes");
}

#[test]
fn next_event_publishes_and_routes_only_in_its_configured_two_guild() {
    let live = two_bot_core::TWO_GUILD_ID.parse().ok();
    let handled = SlashOutcome::Handled {
        handler: HandlerId::NextEvent,
    };
    for (configured_guild, enabled) in [(live, true), (Some(GUILD), true), (Some(2222), false)] {
        let router = InteractionRouter::new(RouterGates {
            configured_guild,
            ..all_on()
        });
        let published = router.publish_set(&[]).unwrap();
        let listed = published.iter().any(|def| def.name == "next-event");
        assert_eq!(listed, enabled);
        let outcome = router.route_slash(&SlashContext {
            name: "next-event",
            guild_id: configured_guild,
            actor_permissions: None,
            custom_row: Some(true),
        });
        if enabled {
            assert_eq!(outcome, handled);
        } else {
            assert_eq!(outcome, SlashOutcome::Ignore);
        }
    }
}
