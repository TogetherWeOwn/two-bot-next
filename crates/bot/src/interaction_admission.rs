//! Admission policy for gateway interactions: who may hold a worker slot.
//!
//! The interaction lanes are shared and bounded, and most commands are open to
//! every member. Without a policy one member can occupy every slot and the next
//! moderator command is dropped with no callback. Three rules keep that from
//! happening:
//!
//! - **Per-member cap.** One member holds at most [`PER_USER_IN_FLIGHT`] slots.
//! - **Reserved capacity.** A command whose permission row demands guild
//!   permissions, invoked by a member who holds them, may use a reserved lane
//!   that open commands and component selects never touch.
//! - **Busy reply.** An event that cannot be admitted is answered with an
//!   ephemeral [`BUSY_REPLY`] on its own small lane instead of being dropped.
//!
//! Privilege is read from the invoker's resolved permission bits in the payload
//! (the same bits the router checks), so a member who lacks them cannot reach
//! the reserved lane by invoking a moderation command.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use two_bot_core::command_permissions::command_permission;

/// Interactions one member may have admitted at once. Covers a quick double
/// click without letting a single account hold the lane.
pub(crate) const PER_USER_IN_FLIGHT: usize = 3;

/// Ephemeral reply for an interaction that could not be admitted.
pub(crate) const BUSY_REPLY: &str = "The bot is busy right now. Try again in a few seconds.";

/// A busy callback is a member-visible failure: [`BUSY_REPLY`] followed by
/// the interaction's `Ref:` line (`two_bot_core::interaction_scope`).
/// `path` is the callback route; its interaction id fixes the exact reference.
#[cfg(test)]
pub(crate) fn assert_busy_reply(path: &str, content: &serde_json::Value) {
    let id = path
        .split('/')
        .skip_while(|segment| *segment != "interactions")
        .nth(1)
        .and_then(|id| id.parse::<u64>().ok());
    assert!(id.is_some(), "callback path names the interaction: {path}");
    let reference = two_bot_core::reference::Reference::from_snowflake(id.unwrap_or_default());
    let expected = format!("{BUSY_REPLY}\n-# Ref: {reference}");
    assert_eq!(content.as_str(), Some(expected.as_str()));
}

/// Per-member count of admitted interactions.
#[derive(Debug, Clone, Default)]
pub(crate) struct UserSlots(Arc<Mutex<HashMap<u64, usize>>>);

impl UserSlots {
    /// Claim a slot for `user`, or `None` when they already hold the cap.
    pub(crate) fn acquire(&self, user: u64) -> Option<UserSlot> {
        let mut counts = self.0.lock().expect("user slot counts");
        let held = counts.entry(user).or_default();
        if *held >= PER_USER_IN_FLIGHT {
            return None;
        }
        *held += 1;
        Some(UserSlot {
            counts: Arc::clone(&self.0),
            user,
        })
    }

    #[cfg(test)]
    pub(crate) fn tracked_users(&self) -> usize {
        self.0.lock().expect("user slot counts").len()
    }
}

/// A claimed slot; released on drop, including when the task is aborted.
#[derive(Debug)]
pub(crate) struct UserSlot {
    counts: Arc<Mutex<HashMap<u64, usize>>>,
    user: u64,
}

impl Drop for UserSlot {
    fn drop(&mut self) {
        let mut counts =
            two_bot_core::metrics::recover_drop_poison(self.counts.lock(), "user_slot");
        if let Some(held) = counts.get_mut(&self.user) {
            *held -= 1;
            if *held == 0 {
                counts.remove(&self.user);
            }
        }
    }
}

/// True for a builtin slash command that needs guild permissions and was
/// invoked by a member who holds them. Open commands, custom commands, selects
/// and anything without resolved permissions are not privileged.
pub(crate) fn is_privileged(interaction: &Interaction) -> bool {
    if interaction.kind != InteractionType::ApplicationCommand {
        return false;
    }
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref() else {
        return false;
    };
    let Some(row) = command_permission(&data.name) else {
        return false;
    };
    let actor = interaction
        .member
        .as_ref()
        .and_then(|member| member.permissions)
        .map(|permissions| permissions.bits());
    row.required_permissions != 0 && row.allows(actor)
}

/// Kinds that accept an ephemeral channel-message callback. Autocomplete and
/// ping interactions take a different response type, so they are never answered
/// with the busy text.
pub(crate) fn accepts_busy_reply(interaction: &Interaction) -> bool {
    matches!(
        interaction.kind,
        InteractionType::ApplicationCommand
            | InteractionType::MessageComponent
            | InteractionType::ModalSubmit
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(deprecated)]
    fn command_interaction(name: &str) -> Interaction {
        use twilight_model::{
            application::{command::CommandType, interaction::application_command::CommandData},
            guild::{MemberFlags, PartialMember, Permissions},
            id::{marker::ApplicationMarker, AnonymizableId, Id},
            oauth::ApplicationIntegrationMap,
        };

        Interaction {
            app_permissions: None,
            application_id: Id::<ApplicationMarker>::new(1),
            attachment_size_limit: 10_485_760,
            authorizing_integration_owners: ApplicationIntegrationMap {
                guild: Some(AnonymizableId::Id(Id::new(1))),
                user: None,
            },
            channel: None,
            channel_id: None,
            context: None,
            data: Some(InteractionData::ApplicationCommand(Box::new(CommandData {
                guild_id: None,
                id: Id::new(2),
                name: name.to_owned(),
                kind: CommandType::ChatInput,
                options: Vec::new(),
                resolved: None,
                target_id: None,
            }))),
            entitlements: Vec::new(),
            guild: None,
            guild_id: None,
            guild_locale: None,
            id: Id::new(3),
            kind: InteractionType::ApplicationCommand,
            locale: None,
            member: Some(PartialMember {
                avatar: None,
                avatar_decoration_data: None,
                banner: None,
                communication_disabled_until: None,
                deaf: false,
                flags: MemberFlags::empty(),
                joined_at: None,
                mute: false,
                nick: None,
                permissions: Some(Permissions::empty()),
                premium_since: None,
                roles: Vec::new(),
                user: None,
            }),
            message: None,
            token: String::new(),
            user: None,
        }
    }

    #[test]
    fn privileged_classifier_refuses_every_non_builtin_or_incomplete_shape() {
        use twilight_model::{
            application::interaction::message_component::MessageComponentInteractionData,
            channel::message::component::ComponentType, guild::Permissions,
        };

        let mut wrong_kind = command_interaction("ban");
        wrong_kind.kind = InteractionType::Ping;
        wrong_kind.member.as_mut().unwrap().permissions = Some(Permissions::all());

        let mut mismatched_data = command_interaction("ban");
        mismatched_data.data = Some(InteractionData::MessageComponent(Box::new(
            MessageComponentInteractionData {
                custom_id: "test".to_owned(),
                component_type: ComponentType::Button,
                resolved: None,
                values: Vec::new(),
            },
        )));

        let mut absent_member = command_interaction("ban");
        absent_member.member = None;

        let mut absent_permissions = command_interaction("ban");
        absent_permissions.member.as_mut().unwrap().permissions = None;

        let mut unrelated_permissions = command_interaction("ban");
        unrelated_permissions.member.as_mut().unwrap().permissions =
            Some(Permissions::SEND_MESSAGES);

        let mut open_builtin_admin = command_interaction("help");
        open_builtin_admin.member.as_mut().unwrap().permissions = Some(Permissions::ADMINISTRATOR);

        let mut administrator_without_required_bits = command_interaction("ban");
        administrator_without_required_bits
            .member
            .as_mut()
            .unwrap()
            .permissions = Some(Permissions::ADMINISTRATOR);

        let mut missing_data = command_interaction("ban");
        missing_data.data = None;

        let unknown_name = command_interaction("custom-command");

        let cases = [
            ("wrong interaction kind", wrong_kind, false),
            ("missing data", missing_data, false),
            ("mismatched data", mismatched_data, false),
            ("unknown or custom name", unknown_name, false),
            ("absent member", absent_member, false),
            ("absent permissions", absent_permissions, false),
            ("unrelated permissions", unrelated_permissions, false),
            (
                "open builtin despite administrator",
                open_builtin_admin,
                false,
            ),
            (
                "administrator without required bits",
                administrator_without_required_bits,
                false,
            ),
        ];

        for (label, interaction, expected) in cases {
            assert_eq!(is_privileged(&interaction), expected, "{label}");
        }
    }

    #[test]
    fn privileged_classifier_uses_compiled_builtin_permission_rows_exactly() {
        use twilight_model::guild::Permissions;
        use two_bot_core::command_permissions::{CommandSurface, COMMAND_PERMISSIONS};

        for row in COMMAND_PERMISSIONS.iter().filter(|row| {
            row.surface == CommandSurface::BuiltinSlash && row.required_permissions != 0
        }) {
            let mut interaction = command_interaction(row.command);
            interaction.member.as_mut().unwrap().permissions =
                Some(Permissions::from_bits_retain(row.required_permissions));
            assert!(
                is_privileged(&interaction),
                "{} requires its exact row bits",
                row.command
            );

            interaction.member.as_mut().unwrap().permissions = Some(Permissions::ADMINISTRATOR);
            assert_eq!(
                is_privileged(&interaction),
                row.allows(Some(Permissions::ADMINISTRATOR.bits()))
                    && row.required_permissions != 0,
                "{} preserves resolved-bit table semantics for administrators",
                row.command
            );
        }
    }

    #[test]
    fn open_builtin_is_not_privileged_even_with_all_permissions() {
        use twilight_model::guild::Permissions;

        let mut interaction = command_interaction("help");
        interaction.member.as_mut().unwrap().permissions = Some(Permissions::all());
        assert!(!is_privileged(&interaction));
    }

    #[test]
    fn busy_reply_classifier_accepts_only_callback_compatible_kinds() {
        let mut interaction = command_interaction("help");
        for kind in [
            InteractionType::ApplicationCommand,
            InteractionType::MessageComponent,
            InteractionType::ModalSubmit,
        ] {
            interaction.kind = kind;
            assert!(accepts_busy_reply(&interaction), "{kind:?}");
        }
        for kind in [
            InteractionType::Ping,
            InteractionType::ApplicationCommandAutocomplete,
        ] {
            interaction.kind = kind;
            assert!(!accepts_busy_reply(&interaction), "{kind:?}");
        }
    }

    #[test]
    fn member_cap_holds_until_a_slot_is_released() {
        let slots = UserSlots::default();
        let held: Vec<_> = (0..PER_USER_IN_FLIGHT)
            .map(|_| slots.acquire(7).expect("below the cap"))
            .collect();
        assert!(slots.acquire(7).is_none(), "cap reached for this member");
        assert!(slots.acquire(8).is_some(), "other members are unaffected");
        drop(held);
        assert!(slots.acquire(7).is_some(), "released slots are reusable");
    }

    #[test]
    fn released_members_leave_no_residue() {
        let slots = UserSlots::default();
        let first = slots.acquire(1).expect("slot");
        let second = slots.acquire(2).expect("slot");
        assert_eq!(slots.tracked_users(), 2);
        drop((first, second));
        assert_eq!(slots.tracked_users(), 0, "counts never grow unbounded");
    }
}

#[cfg(test)]
#[path = "interaction_admission_poison_acceptance.rs"]
mod slot_poison_acceptance;
