//! Baseline characterization of the built-in slash-command contract.
//!
//! This is the BEFORE picture for the command-owned descriptor migration. It
//! observes only public behavior of today's registry, router, `/help`, E2E
//! matrix and permission table, against the independent literal oracle in
//! `support/command_descriptors/frozen_baseline.rs`. It passes on `main` and
//! must keep passing, unedited, after every command has moved into its own
//! descriptor: the migration may change where the metadata lives, never what
//! members, the live E2E suite or the parity ledger observe.
//!
//! Pure checks: no database, no network, no Discord. The same source is meant
//! to run unchanged with and without `--features db`; nothing here may depend
//! on that feature. Command comparisons cover the 43 frozen commands; full
//! help comparisons also preserve the existing voice groups and custom rows.
//! Unrelated new commands are excluded from those controlled help inputs.

#[path = "support/command_descriptors/frozen_baseline.rs"]
mod frozen_baseline;

use frozen_baseline::{gate_refusal, Frozen, Gate, ADMINISTRATOR, FROZEN};
use std::collections::BTreeSet;
use two_bot_core::command_permissions::command_permission;
use two_bot_core::{
    CommandDefinition, CustomCommand, InteractionRouter, RouterGates, SlashContext,
};

const GUILD: u64 = 2222;
const OTHER_GUILD: u64 = 3333;

/// The five gate flags that decide which commands exist. Everything else in
/// `RouterGates` is component-surface wiring and stays fixed.
#[derive(Debug, Clone, Copy)]
struct On {
    scorecard: bool,
    automations: bool,
    announcements: bool,
    moderation: bool,
    voice: bool,
}

impl On {
    fn gate(self, gate: Gate) -> bool {
        match gate {
            Gate::Always => true,
            Gate::Scorecard => self.scorecard,
            Gate::Automations => self.automations,
            Gate::Announcements => self.announcements,
            Gate::Moderation => self.moderation,
        }
    }

    fn gates(self) -> RouterGates {
        RouterGates {
            configured_guild: Some(GUILD),
            scorecard: self.scorecard,
            automations: self.automations,
            announcements: self.announcements,
            moderation: self.moderation,
            voice: self.voice,
            voice_assistant: false,
            tickets: true,
            self_roles: true,
            onboarding_picker: true,
            session_picker: true,
        }
    }

    fn router(self) -> InteractionRouter {
        InteractionRouter::new(self.gates())
    }
}

/// All 32 combinations of the five gate flags, in a fixed order.
fn every_gate_set() -> Vec<On> {
    (0u8..32)
        .map(|bits| On {
            scorecard: bits & 1 != 0,
            automations: bits & 2 != 0,
            announcements: bits & 4 != 0,
            moderation: bits & 8 != 0,
            voice: bits & 16 != 0,
        })
        .collect()
}

fn route(
    router: &InteractionRouter,
    name: &str,
    guild: Option<u64>,
    permissions: Option<u64>,
    custom_row: Option<bool>,
) -> String {
    format!(
        "{:?}",
        router.route_slash(&SlashContext {
            name,
            guild_id: guild,
            actor_permissions: permissions,
            custom_row,
        })
    )
}

fn handled(f: &Frozen) -> String {
    format!("Handled {{ handler: {} }}", f.handler)
}

fn refuse(refusal: &str) -> String {
    format!("Refuse {{ refusal: {refusal} }}")
}

fn published(on: On) -> Vec<CommandDefinition> {
    on.router().publish_set(&[]).expect("publish set assembles")
}

fn frozen_names() -> BTreeSet<&'static str> {
    FROZEN.iter().map(|f| f.name).collect()
}

// ---------------------------------------------------------------------------
// Routing: fence -> gate -> permission, with the exact refusal for each.
// ---------------------------------------------------------------------------

#[test]
fn routing_order_and_denials_match_the_frozen_contract_in_every_gate_set() {
    for on in every_gate_set() {
        let router = on.router();
        for f in &FROZEN {
            let ctx = format!("{} with {on:?}", f.name);
            let moderation_family = f.gate == Gate::Moderation;

            // Guild fence first. Moderation answers a refusal, every other
            // built-in stays silent; neither depends on the gate or the bits.
            for (guild, permissions) in [
                (None, None),
                (None, Some(u64::MAX)),
                (Some(OTHER_GUILD), Some(u64::MAX)),
            ] {
                let expected = if moderation_family {
                    refuse("GuildRestricted")
                } else {
                    "Ignore".to_owned()
                };
                assert_eq!(
                    route(&router, f.name, guild, permissions, None),
                    expected,
                    "fence: {ctx} guild={guild:?}"
                );
            }

            // Gate second: a disabled family still routes the name and refuses
            // it, whatever the invoker's bits. It never falls through.
            if !on.gate(f.gate) {
                let expected = refuse(gate_refusal(f.gate).expect("gated family refusal"));
                for permissions in [None, Some(0), Some(u64::MAX)] {
                    assert_eq!(
                        route(&router, f.name, Some(GUILD), permissions, None),
                        expected,
                        "gate: {ctx} permissions={permissions:?}"
                    );
                }
                continue;
            }

            // Permission third.
            let allowed = handled(f);
            assert_eq!(
                route(&router, f.name, Some(GUILD), Some(u64::MAX), None),
                allowed,
                "all bits: {ctx}"
            );
            assert_eq!(
                route(&router, f.name, Some(GUILD), Some(f.mask), None),
                allowed,
                "exact bits: {ctx}"
            );
            if f.mask == 0 {
                for permissions in [None, Some(0)] {
                    assert_eq!(
                        route(&router, f.name, Some(GUILD), permissions, None),
                        allowed,
                        "open command: {ctx} permissions={permissions:?}"
                    );
                }
            } else {
                let denied = refuse(f.denial.expect("restricted command has a refusal"));
                // Every other bit except Administrator still denies;
                // Administrator alone is checked below.
                for permissions in [None, Some(0), Some(!f.mask & !ADMINISTRATOR)] {
                    assert_eq!(
                        route(&router, f.name, Some(GUILD), permissions, None),
                        denied,
                        "denial: {ctx} permissions={permissions:?}"
                    );
                }
                // Administrator alone is not a substitute for the listed bit,
                // except for the Next-only /game-mix staff read.
                let admin_only = route(&router, f.name, Some(GUILD), Some(ADMINISTRATOR), None);
                if f.name == "game-mix" {
                    assert_eq!(admin_only, allowed, "game-mix admits Administrator alone");
                } else {
                    assert_eq!(admin_only, denied, "Administrator alone is denied: {ctx}");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Publication: order, gating, wire shape.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Help, E2E matrix and parity metadata.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Registration is not publication is not execution.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Negative controls: resemblance is not registration.
// ---------------------------------------------------------------------------

/// Names that look like a built-in to a human or to a sloppy matcher but are
/// not one. None may ever reach a built-in handler or the permission table.
const LOOKALIKES: &[&str] = &[
    "",
    " ",
    "Rank",
    "RANK",
    "rank ",
    " rank",
    "/rank",
    "rank2",
    "ranks",
    "ran",
    "r\u{430}nk",   // Cyrillic a
    "rank\u{200b}", // zero-width space
    "ban ",
    "Ban",
    "tempban2",
    "kick-user",
    "sticky_remove",
    "stickyremove",
    "command_list",
    "Command-Inspect",
    "lfg-edit ",
    "lfg_edit",
    "lfg-edit2",
    "feed-add\n",
    "feed",
    "rsvp-attendence",
    "attendance ",
    "game_mix",
    "gamemix",
    "welcome_preview",
    "purge-previews",
    "channel_inspect",
    "<custom>",
    "<trigger>",
    "rota-acknowledge",
    "templateassistant",
];

#[test]
fn lookalike_names_never_reach_a_builtin_handler_or_the_permission_table() {
    let frozen = frozen_names();
    for on in every_gate_set() {
        let router = on.router();
        let defs = published(on);
        for name in LOOKALIKES {
            assert!(
                !frozen.contains(name),
                "control name {name:?} is a real built-in"
            );
            assert!(
                command_permission(name).is_none(),
                "{name:?} resolved a permission row"
            );
            assert!(
                !defs.iter().any(|d| d.name == *name),
                "{name:?} was published with {on:?}"
            );
            // No row, any bits: stale/unknown reply inside the configured
            // guild, silence everywhere else.
            assert_eq!(
                route(&router, name, Some(GUILD), Some(u64::MAX), None),
                "Unknown",
                "{name:?} in guild with {on:?}"
            );
            assert_eq!(
                route(&router, name, Some(OTHER_GUILD), Some(u64::MAX), None),
                "Ignore",
                "{name:?} outside the guild with {on:?}"
            );
            assert_eq!(
                route(&router, name, None, None, None),
                "Ignore",
                "{name:?} in a DM with {on:?}"
            );
            assert!(
                !router.voice_owns_command(name),
                "{name:?} claimed by voice"
            );
        }
    }
}

#[test]
fn a_custom_row_never_takes_over_a_builtin_name_in_routing_or_publication() {
    for on in every_gate_set() {
        let router = on.router();
        for f in &FROZEN {
            // Builtins are matched first, so a stored custom row (enabled or
            // not) cannot change the answer, including while the family is off.
            let baseline = route(&router, f.name, Some(GUILD), Some(u64::MAX), None);
            for row in [Some(true), Some(false)] {
                assert_eq!(
                    route(&router, f.name, Some(GUILD), Some(u64::MAX), row),
                    baseline,
                    "/{} with custom row {row:?} and {on:?}",
                    f.name
                );
            }
        }
        // Publication withholds every custom row that squats a built-in name.
        let squatters: Vec<CustomCommand> = FROZEN
            .iter()
            .map(|f| CustomCommand {
                name: f.name.to_owned(),
                description: "squatter".to_owned(),
                enabled: true,
            })
            .collect();
        let with = on
            .router()
            .publish_set(&squatters)
            .expect("squatters publish");
        assert_eq!(
            serde_json::to_value(with).unwrap(),
            serde_json::to_value(published(on)).unwrap(),
            "custom rows named like built-ins changed publication: {on:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Determinism.
// ---------------------------------------------------------------------------
