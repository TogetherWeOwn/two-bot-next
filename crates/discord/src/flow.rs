//! Twilight adapter for [`two_bot_core::interaction_scope`]: names one
//! interaction or gateway message as a flow and runs its work inside it.
//!
//! Labels carry names only. A slash flow is labelled with the command name
//! plus any subcommand group/subcommand names (Discord validates these as
//! short lowercase identifiers); option values never appear. A component or
//! modal flow is labelled from a fixed table of the bot's own `custom_id`
//! prefixes, so no part of a `custom_id` reaches a log or metric.

use std::{borrow::Cow, future::Future};

use twilight_model::{
    application::command::CommandType,
    application::interaction::{
        application_command::{CommandData, CommandOptionValue},
        Interaction, InteractionData, InteractionType,
    },
    channel::{message::MessageFlags, Message},
    http::interaction::{InteractionResponse, InteractionResponseType},
};
use two_bot_core::interaction_scope::{self, builtin_command, FlowKind, FlowMeta};

/// Bot-owned `custom_id` prefixes, most specific first. Each label is a
/// static string; anything unmatched is `other`.
const COMPONENT_LABELS: &[(&str, &str)] = &[
    ("two:lfg:", "two:lfg"),
    ("two:self-role:", "two:self-role"),
    ("two:voice:", "two:voice"),
    ("two:beacon:", "two:beacon"),
    ("two:onboarding:", "two:onboarding"),
    ("two:tickets:", "two:tickets"),
    ("two-ticket:", "two-ticket"),
    ("lockdown-preview:", "lockdown-preview"),
    ("automod-preview:", "automod-preview"),
    ("audit-event:", "audit-event"),
    ("votekick:", "votekick"),
    ("h1:", "help"),
    ("gw:", "gw"),
    ("wh1:", "wh1"),
];

fn component_label(custom_id: &str) -> &'static str {
    COMPONENT_LABELS
        .iter()
        .find(|(prefix, _)| custom_id.starts_with(prefix))
        .map_or("other", |(_, label)| label)
}

/// Discord's command-name shape (1-32 letters, digits, `-` or `_`). Names
/// are checked again here, so a malformed payload can't put free text,
/// control characters or oversized strings into a log line.
fn command_name(name: &str) -> Option<&str> {
    let valid = (1..=32).contains(&name.chars().count())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_');
    valid.then_some(name)
}

fn slash_label(data: &CommandData) -> String {
    let Some(name) = command_name(&data.name) else {
        return "other".to_owned();
    };
    let mut label = name.to_owned();
    let mut options = &data.options;
    // At most a group and a subcommand: Discord's nesting limit.
    for _ in 0..2 {
        let Some(nested) = options.iter().find_map(|option| match &option.value {
            CommandOptionValue::SubCommand(inner) | CommandOptionValue::SubCommandGroup(inner) => {
                Some((option.name.as_str(), inner))
            }
            _ => None,
        }) else {
            break;
        };
        let Some(name) = command_name(nested.0) else {
            return "other".to_owned();
        };
        label.push(' ');
        label.push_str(name);
        options = nested.1;
    }
    label
}

/// The flow identity of one interaction; `None` for pings, autocomplete and
/// payloads without routable data (no member-visible reply to reference).
#[must_use]
pub fn interaction_meta(interaction: &Interaction) -> Option<FlowMeta> {
    let (kind, command, command_static) = match (&interaction.kind, interaction.data.as_ref()) {
        // Chat-input slash commands only; context-menu commands are not flows.
        (InteractionType::ApplicationCommand, Some(InteractionData::ApplicationCommand(data)))
            if data.kind == CommandType::ChatInput =>
        {
            (
                FlowKind::Slash,
                slash_label(data),
                builtin_command(&data.name),
            )
        }
        (InteractionType::MessageComponent, Some(InteractionData::MessageComponent(data))) => {
            let label = component_label(&data.custom_id);
            (
                FlowKind::Component,
                format!("component:{label}"),
                Some(label),
            )
        }
        (InteractionType::ModalSubmit, Some(InteractionData::ModalSubmit(data))) => {
            let label = component_label(&data.custom_id);
            (FlowKind::Modal, format!("modal:{label}"), Some(label))
        }
        _ => return None,
    };
    Some(FlowMeta {
        source_id: interaction.id.get(),
        guild_id: interaction.guild_id.map(|id| id.get()),
        kind,
        command,
        command_static,
    })
}

/// Run one interaction's work as a flow (see the module docs). Interactions
/// with no flow identity run unchanged.
pub async fn in_interaction_flow<F: Future>(interaction: &Interaction, work: F) -> F::Output {
    in_flow(interaction_meta(interaction), work).await
}

/// [`in_interaction_flow`] for callers that computed the identity before
/// moving the interaction into the work.
pub async fn in_flow<F: Future>(meta: Option<FlowMeta>, work: F) -> F::Output {
    match meta {
        Some(meta) => interaction_scope::run(meta, work).await,
        None => work.await,
    }
}

/// Run one gateway message's work as a flow keyed by the message id. The
/// label is fixed: message text is never inspected or logged here.
pub async fn in_message_flow<F: Future>(message: &Message, work: F) -> F::Output {
    let meta = FlowMeta {
        source_id: message.id.get(),
        guild_id: message.guild_id.map(|id| id.get()),
        kind: FlowKind::Message,
        command: "message".to_owned(),
        command_static: Some("message"),
    };
    interaction_scope::run(meta, work).await
}

/// Member-visible content for the current flow: unchanged on the success
/// path (no allocation), or with the flow's `Ref:` line once it has
/// recorded a failure. Every interaction reply the bot sends passes through
/// here, so any error reply after a recorded failure shows the reference.
#[must_use]
pub fn reply_content(content: &str) -> Cow<'_, str> {
    match interaction_scope::decorate_failure(content) {
        Some(decorated) => Cow::Owned(decorated),
        None => Cow::Borrowed(content),
    }
}

/// [`reply_content`] for router text that has not been through
/// `message_safety`: a failed flow's text is sanitized before the reference
/// is added. The success path stays borrowed and unchanged.
#[must_use]
pub fn raw_reply_content(content: &str) -> Cow<'_, str> {
    match interaction_scope::failed_reference() {
        Some(reference) => Cow::Owned(interaction_scope::with_reference(
            &two_bot_core::message_safety::content(content),
            reference,
        )),
        None => Cow::Borrowed(content),
    }
}

/// [`reply_content`] for an initial callback. Only a new message
/// (`ChannelMessageWithSource`) is decorated; deferrals, modals and
/// component updates of an existing (often public) message are not, and
/// neither are component-bearing edits after a `DeferredUpdateMessage`.
#[must_use]
pub fn reply_response(mut response: InteractionResponse) -> InteractionResponse {
    if response.kind == InteractionResponseType::ChannelMessageWithSource {
        // Components V2 messages may not carry `content` (Discord rejects it).
        let components_v2 = |data: &twilight_model::http::interaction::InteractionResponseData| {
            data.flags
                .is_some_and(|flags| flags.contains(MessageFlags::IS_COMPONENTS_V2))
        };
        if let Some(data) = response.data.as_mut().filter(|data| !components_v2(data)) {
            let current = data.content.as_deref().unwrap_or_default();
            if let Cow::Owned(decorated) = reply_content(current) {
                data.content = Some(decorated);
            }
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interaction(kind: u8, data: serde_json::Value) -> Interaction {
        serde_json::from_value(serde_json::json!({
            "id": "1445123456789012345", "application_id": "1111", "type": kind,
            "token": "SENTINEL_TOKEN", "version": 1, "attachment_size_limit": 10485760,
            "guild_id": "2222", "channel": {"id": "4444", "type": 0, "name": "commands"},
            "authorizing_integration_owners": {"0": "2222"}, "entitlements": [],
            "data": data,
        }))
        .expect("interaction fixture")
    }

    #[test]
    fn flow_metadata_carries_names_only() {
        let slash = interaction(
            2,
            serde_json::json!({"id": "5555", "name": "lfg", "type": 1, "options": [{
                "name": "create", "type": 1,
                "options": [{"name": "title", "type": 3, "value": "SENTINEL_VALUE"}],
            }]}),
        );
        let component = interaction(
            3,
            serde_json::json!({"custom_id": "two:lfg:SENTINEL_ID", "component_type": 2, "values": []}),
        );
        let grouped = interaction(
            2,
            serde_json::json!({"id": "5556", "name": "voice", "type": 1, "options": [{
                "name": "room", "type": 2, "options": [{
                    "name": "rename", "type": 1,
                    "options": [{"name": "name", "type": 3, "value": "SENTINEL_VALUE"}],
                }],
            }]}),
        );
        let modal = interaction(
            5,
            serde_json::json!({"custom_id": "two:voice:name:SENTINEL_ID", "components": []}),
        );
        let grouped = interaction_meta(&grouped).expect("grouped slash flow");
        assert_eq!(grouped.command, "voice room rename");
        let modal = interaction_meta(&modal).expect("modal flow");
        assert_eq!(
            (modal.kind, modal.command.as_str()),
            (FlowKind::Modal, "modal:two:voice")
        );
        let context_menu = interaction(
            2,
            serde_json::json!({"id": "5557", "name": "ping", "type": 2, "target_id": "3333"}),
        );
        assert_eq!(
            interaction_meta(&context_menu),
            None,
            "context menus are not slash flows"
        );
        let slash = interaction_meta(&slash).expect("slash flow");
        let component = interaction_meta(&component).expect("component flow");
        assert_eq!(
            (slash.kind, slash.command.as_str()),
            (FlowKind::Slash, "lfg create")
        );
        assert_eq!(component.command, "component:two:lfg");
        assert_eq!(component.command_static, Some("two:lfg"));
        for meta in [slash, component, grouped, modal] {
            assert_eq!(meta.source_id, 1_445_123_456_789_012_345);
            let shown = format!("{meta:?}");
            for sentinel in ["SENTINEL_TOKEN", "SENTINEL_VALUE", "SENTINEL_ID"] {
                assert!(!shown.contains(sentinel), "{sentinel} leaked: {shown}");
            }
        }
    }

    fn meta() -> FlowMeta {
        FlowMeta {
            source_id: 42,
            guild_id: None,
            kind: FlowKind::Slash,
            command: "rank".into(),
            command_static: Some("rank"),
        }
    }

    #[tokio::test]
    async fn reply_helpers_decorate_only_failed_flows() {
        use two_bot_core::reference::Reference;
        let line = format!("-# Ref: {}", Reference::from_snowflake(42));
        let callback = |kind| InteractionResponse {
            kind,
            data: Some(twilight_model::http::interaction::InteractionResponseData {
                content: Some("Saved.".into()),
                ..Default::default()
            }),
        };
        in_flow(Some(meta()), async {
            assert!(matches!(reply_content("Saved."), Cow::Borrowed("Saved.")));
            assert!(matches!(
                raw_reply_content("@everyone"),
                Cow::Borrowed("@everyone")
            ));
            let before =
                reply_response(callback(InteractionResponseType::ChannelMessageWithSource));
            assert_eq!(
                before.data.and_then(|data| data.content).as_deref(),
                Some("Saved.")
            );
            interaction_scope::record_failure("test_failure");
            assert_eq!(reply_content("Failed."), format!("Failed.\n{line}"));
            assert_eq!(
                raw_reply_content("@everyone"),
                format!("@\u{200b}everyone\n{line}")
            );
            let after = reply_response(callback(InteractionResponseType::ChannelMessageWithSource));
            assert_eq!(
                after.data.and_then(|data| data.content),
                Some(format!("Saved.\n{line}"))
            );
            let mut v2 = callback(InteractionResponseType::ChannelMessageWithSource);
            if let Some(data) = v2.data.as_mut() {
                data.content = None;
                data.flags = Some(MessageFlags::IS_COMPONENTS_V2);
            }
            let v2 = reply_response(v2);
            assert_eq!(
                v2.data.and_then(|data| data.content),
                None,
                "Components V2 stays valid"
            );
            let update = reply_response(callback(InteractionResponseType::UpdateMessage));
            assert_eq!(
                update.data.and_then(|data| data.content).as_deref(),
                Some("Saved.")
            );
        })
        .await;
    }

    #[test]
    fn malformed_command_names_collapse_to_other() {
        for (name, sub) in [
            ("x".repeat(33), "create".to_owned()),
            ("lfg".to_owned(), "cre\nate".to_owned()),
            ("bad name".to_owned(), "create".to_owned()),
            ("lfg".to_owned(), String::new()),
        ] {
            let payload = interaction(
                2,
                serde_json::json!({"id": "5555", "name": name, "type": 1, "options": [{
                    "name": sub, "type": 1, "options": [],
                }]}),
            );
            let meta = interaction_meta(&payload).expect("slash flow");
            assert_eq!(meta.command, "other", "{name:?} / {sub:?}");
        }
    }

    #[test]
    fn component_labels_come_only_from_the_fixed_table() {
        let overhead = format!(
            "two_bot_interaction_outcomes_total{{kind=\"component\",command=\"\",outcome=\"missed_3s_deadline\"}} {}\n",
            u64::MAX
        ).len();
        let bytes = COMPONENT_LABELS
            .iter()
            .map(|&(_, label)| label)
            .chain(std::iter::once("other"))
            .map(|label| 3 * (overhead + label.len()))
            .sum::<usize>();
        assert!(bytes <= two_bot_core::metrics::COMPONENT_OUTCOME_SCRAPE_RESERVE);
        assert_eq!(component_label("two:lfg:join:1234"), "two:lfg");
        assert_eq!(
            component_label("lockdown-preview:confirm:99"),
            "lockdown-preview"
        );
        assert_eq!(component_label("gw:12345"), "gw");
        assert_eq!(component_label("h1:0123abcd:1:2:1"), "help");
        assert_eq!(component_label("two:onboarding:games"), "two:onboarding");
        assert_eq!(component_label("anything a client sent"), "other");
        assert_eq!(component_label(""), "other");
        assert_eq!(
            component_label("help"),
            "other",
            "a bare label is not a prefix"
        );
    }
}
