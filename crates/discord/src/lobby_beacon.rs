//! Discord wire format for automated lobby controls.
use twilight_model::{
    application::interaction::{
        application_command::{CommandDataOption, CommandOptionValue},
        modal::ModalInteractionComponent,
        Interaction, InteractionData, InteractionType,
    },
    channel::message::component::{ActionRow, Button, ButtonStyle, Component, ComponentType},
    http::interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
};
use two_bot_core::{
    commands::LOBBY_BEACON_COMMANDS,
    lobby_beacon::{bounded_note, Quiet, MAX_NOTE_LENGTH},
};

const PREFIX: &str = "two:beacon:";

pub fn buttons(id: u64, allow_opt_in: bool) -> Vec<Component> {
    let components = [
        ("role", "Get / Drop @Voice Open"),
        ("note", "Add Note"),
        ("quiet", "Go Quiet"),
    ]
    .into_iter()
    .filter(|(action, _)| allow_opt_in || *action != "role")
    .map(|(action, label)| {
        Component::Button(Button {
            id: None,
            custom_id: Some(format!("{PREFIX}{action}:{id}")),
            disabled: false,
            emoji: None,
            label: Some(label.to_owned()),
            style: ButtonStyle::Secondary,
            url: None,
            sku_id: None,
        })
    })
    .collect();
    vec![Component::ActionRow(ActionRow {
        id: None,
        components,
    })]
}

pub enum Action {
    Quiet(Quiet),
    Note(Option<String>),
    Role,
    Modal { quiet: bool },
    Invalid,
}

fn slash_option<'a>(
    options: &'a [CommandDataOption],
    key: &str,
    default: &'a str,
) -> Option<&'a str> {
    match options {
        [] => Some(default),
        [option] if option.name == key => match &option.value {
            CommandOptionValue::String(value) => Some(value),
            _ => None,
        },
        _ => None,
    }
}

pub fn decode(
    interaction: &Interaction,
    identities: &crate::command_identity::CommandIdentities,
) -> Option<(Option<u64>, Action)> {
    let (custom_id, value) = match (interaction.kind, interaction.data.as_ref()?) {
        (InteractionType::ApplicationCommand, InteractionData::ApplicationCommand(command)) => {
            let name = identities.slash_name(interaction)?;
            if !LOBBY_BEACON_COMMANDS.contains(&name.as_str()) {
                return None;
            }
            let action = if name == "quiet" {
                slash_option(&command.options, "mode", "session")
                    .and_then(Quiet::parse)
                    .map(Action::Quiet)
            } else {
                slash_option(&command.options, "text", "")
                    .and_then(bounded_note)
                    .map(Action::Note)
            };
            return Some((None, action.unwrap_or(Action::Invalid)));
        }
        (InteractionType::MessageComponent, InteractionData::MessageComponent(data))
            if data.component_type == ComponentType::Button && data.values.is_empty() =>
        {
            (data.custom_id.as_str(), None)
        }
        (InteractionType::ModalSubmit, InteractionData::ModalSubmit(data)) => {
            let [ModalInteractionComponent::Label(label)] = data.components.as_slice() else {
                return None;
            };
            let ModalInteractionComponent::TextInput(input) = label.component.as_ref() else {
                return None;
            };
            if input.custom_id != "value" {
                return None;
            }
            (data.custom_id.as_str(), Some(input.value.as_str()))
        }
        _ => return None,
    };
    let (action, id) = custom_id.strip_prefix(PREFIX)?.split_once(':')?;
    let id = id.parse().ok()?;
    let action = match (action, value) {
        ("role", None) => Action::Role,
        ("quiet", None) => Action::Modal { quiet: true },
        ("note", None) => Action::Modal { quiet: false },
        ("quiet-submit", Some(value)) => Quiet::parse(&value.trim().to_ascii_lowercase())
            .filter(|mode| *mode != Quiet::Off)
            .map(Action::Quiet)
            .unwrap_or(Action::Invalid),
        ("note-submit", Some(value)) => bounded_note(value)
            .map(Action::Note)
            .unwrap_or(Action::Invalid),
        _ => return None,
    };
    Some((Some(id), action))
}

pub fn modal(id: u64, quiet: bool) -> Option<InteractionResponse> {
    let (action, title, label, limit, required) = if quiet {
        ("quiet", "Go Quiet", "Type session or always", 7, true)
    } else {
        (
            "note",
            "Add Note",
            "Lobby note",
            MAX_NOTE_LENGTH as u16,
            false,
        )
    };
    let component: Component = serde_json::from_value(serde_json::json!({
        "type": 18, "label": label,
        "component": {"type": 4, "custom_id": "value", "style": 1, "max_length": limit, "required": required}
    })).ok()?;
    Some(InteractionResponse {
        kind: InteractionResponseType::Modal,
        data: Some(InteractionResponseData {
            custom_id: Some(format!("{PREFIX}{action}-submit:{id}")),
            title: Some(title.to_owned()),
            components: Some(vec![component]),
            ..InteractionResponseData::default()
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_identity::CommandIdentities;
    use serde_json::{json, Value};

    fn wire(kind: u8, data: Value) -> Interaction {
        serde_json::from_value(json!({
            "id": "11", "application_id": "12", "guild_id": "13", "type": kind,
            "token": "fixture", "attachment_size_limit": 10485760, "entitlements": [], "authorizing_integration_owners": {},
            "data": data
        }))
        .expect("Discord interaction")
    }

    fn slash(name: &str, options: Value) -> Interaction {
        wire(
            2,
            json!({"id": "14", "type": 1, "name": name, "options": options}),
        )
    }

    #[test]
    fn parses_both_slash_controls_with_strict_shapes_and_lengths() {
        let ids = CommandIdentities::default();
        let action = |name, options| decode(&slash(name, options), &ids).map(|(_, action)| action);
        assert!(matches!(
            action("quiet", json!([])),
            Some(Action::Quiet(Quiet::Session))
        ));
        for (value, mode) in [("always", Quiet::Always), ("off", Quiet::Off)] {
            let options = json!([{"name": "mode", "type": 3, "value": value}]);
            assert!(
                matches!(action("quiet", options), Some(Action::Quiet(actual)) if mode == actual)
            );
        }
        let input = json!([{"name": "text", "type": 3, "value": "ready"}]);
        assert!(
            matches!(action("lobby-note", input), Some(Action::Note(Some(value))) if value == "ready")
        );
        assert!(matches!(
            action("lobby-note", json!([])),
            Some(Action::Note(None))
        ));
        let input = json!([{"name": "text", "type": 3, "value": "x".repeat(141)}]);
        assert!(matches!(action("lobby-note", input), Some(Action::Invalid)));
        let wrong = json!([{"name": "text", "type": 4, "value": 1}]);
        assert!(matches!(action("lobby-note", wrong), Some(Action::Invalid)));
        assert!(action("open-lobby", json!([])).is_none());
    }

    #[test]
    fn card_buttons_and_modal_controls_round_trip() {
        let ids = CommandIdentities::default();
        let buttons = serde_json::to_value(buttons(15, true)).expect("buttons");
        for (index, label) in ["Get / Drop @Voice Open", "Add Note", "Go Quiet"]
            .into_iter()
            .enumerate()
        {
            assert_eq!(buttons[0]["components"][index]["label"], label);
            let custom_id = &buttons[0]["components"][index]["custom_id"];
            let input = wire(3, json!({"component_type": 2, "custom_id": custom_id}));
            assert!(matches!(
                (index, decode(&input, &ids)),
                (0, Some((Some(15), Action::Role)))
                    | (1, Some((Some(15), Action::Modal { quiet: false })))
                    | (2, Some((Some(15), Action::Modal { quiet: true })))
            ));
        }
        for quiet in [false, true] {
            let reply =
                serde_json::to_value(modal(15, quiet).expect("valid modal")).expect("modal");
            let input = wire(
                5,
                json!({"custom_id": reply["data"]["custom_id"], "components": [
                    {"type": 18, "id": 1, "component": {"type": 4, "id": 2, "custom_id": "value", "value": "always"}}
                ]}),
            );
            assert!(
                matches!(decode(&input, &ids), Some((Some(15), Action::Quiet(Quiet::Always))) if quiet)
                    || matches!(decode(&input, &ids), Some((Some(15), Action::Note(Some(value)))) if !quiet && value == "always")
            );
        }
    }
}
