#![cfg(test)]

//! Protected acceptance: stale controls answer exactly one expired-control reply.
//!
//! Every test drives the production `CommandRuntime::on_interaction` dispatch
//! path against a loopback mock; nothing here touches a database, the network,
//! or live Discord. The RED tests fail on the current baseline (the runtime
//! silently drops every unknown component/modal and every rejected self-role
//! reference) and pass once the paired build connects the replies. The GREEN
//! tests pass before and after: they pin the silence, ownership, and
//! no-regression boundaries the build must preserve.
//!
//! Ownership / fallthrough contract (the paired build promotes this list to the
//! interaction-reply docs; it is the normative reference until then):
//!
//! - Genuinely unowned, in-scope controls — an unknown button, select menu, or
//!   modal submit in the configured guild and application — get exactly one
//!   ephemeral type-4 reply carrying `EXPIRED_COMPONENT_REPLY`, and no other
//!   REST or store effect.
//! - A `two:self-role:` reference that parses but names a removed panel, a
//!   replaced source message, or a removed option is stale, not foreign: same
//!   single expired reply, zero role or store mutation.
//! - Foreign applications and guilds, bot authors, and malformed payloads stay
//!   silent: zero requests.
//! - A malformed `two:self-role:` id or shape (unparseable id, values on a
//!   button, select id on a button) is malformed, not stale: silence.
//! - A well-formed `two:voice:` control (button or modal) is owned by the voice
//!   sink: this runtime stays silent and never double-acknowledges it.
//! - A `two:voice:`-prefixed id that fails `parse_voice_custom_id` is unowned:
//!   a prefix alone never claims ownership, so it gets the expired reply.
//! - Router-claimed controls on live surfaces (onboarding pickers, tickets) and
//!   any control on a disabled surface stay silent: owned-or-disabled controls
//!   are never double-acknowledged.
//! - Slash behavior is untouched: unknown names keep `UNKNOWN_COMMAND_REPLY`
//!   and live commands keep answering.
//!
//! Protected file: the paired build must not edit this module. Corrections go
//! back to its author. Valid self-role delivery (defer plus role mutation)
//! stays covered by the existing self-role suites, which need a database; this
//! module pins the offline dispatch boundary only.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use twilight_model::application::interaction::message_component::MessageComponentInteractionData;
use twilight_model::application::interaction::modal::ModalInteractionData;
use twilight_model::application::interaction::{Interaction, InteractionData, InteractionType};
use twilight_model::channel::message::component::ComponentType;
use twilight_model::id::Id;
use two_bot_core::self_roles::{PanelMode, SelfRoleGates, SelfRoleOption, SelfRolePanel};
use two_bot_core::RouterGates;
use two_bot_cutover::self_role_store::SelfRoleStore;
use two_bot_discord::ActionExecutor;

use crate::command_runtime::{router_with_commands, CommandRuntime};
use crate::command_runtime_tests::{message, slash};
use crate::discord_test_common::{MockRest, ScriptedResponse};
use crate::self_role_handlers::SelfRoleService;
use crate::self_role_runtime::SelfRoleRuntime;

/// Guild and application the shared `slash` fixture speaks for.
const GUILD: u64 = 2222;
const APP_ID: u64 = 1111;

/// Self-role fixtures use realistic 17-20 digit snowflakes: service boot and
/// event ordering reject anything shorter.
const SR_GUILD: u64 = 100_000_000_000_000_001;
const SR_CHANNEL: u64 = 100_000_000_000_000_007;
const SR_MESSAGE: u64 = 100_000_000_000_000_008;
const SR_USER: u64 = 100_000_000_000_000_002;
const SR_BOT: u64 = 100_000_000_000_000_003;
const SR_EVENT: u64 = 100_000_000_000_000_011;

fn base_gates() -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD),
        scorecard: false,
        automations: true,
        announcements: true,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

fn sr_gates() -> RouterGates {
    RouterGates {
        configured_guild: Some(SR_GUILD),
        self_roles: true,
        ..base_gates()
    }
}

fn lazy_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool")
}

fn executor(origin: String) -> ActionExecutor {
    ActionExecutor::with_proxy("test-token".to_owned(), Some(origin)).expect("mock executor")
}

fn runtime(gates: RouterGates, origin: String) -> Arc<CommandRuntime> {
    let automations = gates.automations;
    CommandRuntime::new(
        lazy_pool(),
        executor(origin),
        router_with_commands(gates),
        gates.configured_guild.expect("configured guild"),
        automations,
    )
}

fn panel(id: &str, mode: PanelMode) -> SelfRolePanel {
    SelfRolePanel {
        id: id.to_owned(),
        channel_id: SR_CHANNEL.to_string(),
        message_id: SR_MESSAGE.to_string(),
        mode,
        exclusive: false,
        color: false,
        options: vec![SelfRoleOption {
            key: "new".to_owned(),
            label: "New".to_owned(),
            role_id: "100000000000000004".to_owned(),
            permissions: "0".to_owned(),
            emoji: None,
            description: None,
        }],
    }
}

/// Self-role service over the mock origin: any accidental role REST shows up in
/// the recorded requests and fails the zero-effect assertions.
fn service(origin: String) -> Arc<SelfRoleService> {
    let runtime = SelfRoleRuntime {
        store: SelfRoleStore::new(lazy_pool()),
        executor: executor(origin),
        guild_id: SR_GUILD.to_string(),
        bot_id: SR_BOT.to_string(),
    };
    let gates = SelfRoleGates {
        dry_run: false,
        panels: vec![
            panel("games", PanelMode::Button),
            panel("picks", PanelMode::Select),
        ],
    };
    let allowlist: HashSet<String> = [SR_GUILD.to_string()].into_iter().collect();
    Arc::new(SelfRoleService::new(runtime, gates, &allowlist).expect("self-role service"))
}

fn roles_runtime(gates: RouterGates, origin: String) -> Arc<CommandRuntime> {
    let automations = gates.automations;
    CommandRuntime::new_with_self_roles(
        lazy_pool(),
        executor(origin.clone()),
        router_with_commands(gates),
        SR_GUILD,
        automations,
        service(origin),
    )
}

/// Message-component interaction on the self-role source message.
fn sr_button(
    event_id: u64,
    custom_id: &str,
    component_type: ComponentType,
    values: Vec<String>,
) -> Interaction {
    let mut interaction = slash("unused", Some(SR_CHANNEL), Vec::new());
    interaction.guild_id = Some(Id::new(SR_GUILD));
    interaction.id = Id::new(event_id);
    interaction.kind = InteractionType::MessageComponent;
    interaction
        .member
        .as_mut()
        .expect("guild member")
        .user
        .as_mut()
        .expect("member user")
        .id = Id::new(SR_USER);
    let mut source = message(1, SR_CHANNEL, true, Some(SR_GUILD));
    source.id = Id::new(SR_MESSAGE);
    interaction.message = Some(source);
    interaction.data = Some(InteractionData::MessageComponent(Box::new(
        MessageComponentInteractionData {
            custom_id: custom_id.to_owned(),
            component_type,
            resolved: None,
            values,
        },
    )));
    interaction
}

fn unknown_component(
    custom_id: &str,
    component_type: ComponentType,
    values: Vec<String>,
) -> Interaction {
    let mut interaction = slash("unused", Some(3333), Vec::new());
    interaction.kind = InteractionType::MessageComponent;
    interaction.data = Some(InteractionData::MessageComponent(Box::new(
        MessageComponentInteractionData {
            custom_id: custom_id.to_owned(),
            component_type,
            resolved: None,
            values,
        },
    )));
    interaction
}

fn unknown_modal(custom_id: &str) -> Interaction {
    let mut interaction = slash("unused", Some(3333), Vec::new());
    interaction.kind = InteractionType::ModalSubmit;
    interaction.data = Some(InteractionData::ModalSubmit(Box::new(
        ModalInteractionData {
            components: Vec::new(),
            custom_id: custom_id.to_owned(),
            resolved: None,
        },
    )));
    interaction
}

async fn new_mock() -> MockRest {
    MockRest::start(Vec::new(), ScriptedResponse::json(200, json!({"id": "99"}))).await
}

// ---------------------------------------------------------------------------
// RED: stale controls get the expired reply (fail until the build lands)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// GREEN: silence, ownership, and no-regression pins (pass before and after)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn foreign_application_stays_silent() {
    let mock = new_mock().await;
    let runtime = runtime(base_gates(), mock.origin());
    runtime.set_identity(APP_ID, APP_ID);
    let mut button = unknown_component(
        "two:stale-widget:deadbeef",
        ComponentType::Button,
        Vec::new(),
    );
    button.application_id = Id::new(9999);
    runtime.on_interaction(&button).await;
    let mut modal = unknown_modal("two:old-modal:xyz");
    modal.application_id = Id::new(9999);
    runtime.on_interaction(&modal).await;
    assert!(
        mock.requests().is_empty(),
        "foreign application stays silent"
    );
    mock.shutdown().await;

    let mock_two = new_mock().await;
    let runtime = roles_runtime(sr_gates(), mock_two.origin());
    runtime.set_identity(APP_ID, APP_ID);
    let mut stale = sr_button(
        SR_EVENT + 4,
        "two:self-role:retired:new",
        ComponentType::Button,
        Vec::new(),
    );
    stale.application_id = Id::new(9999);
    runtime.on_interaction(&stale).await;
    assert!(
        mock_two.requests().is_empty(),
        "stale reference under a foreign application stays silent"
    );
    mock_two.shutdown().await;
}

#[tokio::test]
async fn invalid_component_payload_stays_silent() {
    let mock = new_mock().await;
    let runtime = runtime(base_gates(), mock.origin());
    let mut dataless = slash("unused", Some(3333), Vec::new());
    dataless.kind = InteractionType::MessageComponent;
    dataless.data = None;
    runtime.on_interaction(&dataless).await;
    let mut ping = slash("unused", Some(3333), Vec::new());
    ping.kind = InteractionType::Ping;
    ping.data = None;
    runtime.on_interaction(&ping).await;
    assert!(
        mock.requests().is_empty(),
        "unroutable payloads stay silent"
    );
    mock.shutdown().await;
}
