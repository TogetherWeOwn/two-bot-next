//! Acceptance: the interaction router routes every parity and Next-only row
//! to its registered handler (stub) or the refusal path, components route by
//! prefix, and publish sends the complete merged set once.
//!
//! Two layers, mirroring `funnel_replay.rs`:
//!
//! 1. `route_*` — in-memory twilight `Interaction`s through
//!    [`route_interaction`]: all 47 builtins, gates-off refusals, permission
//!    refusals, custom rows, unknown names/ids, modal submits, and the
//!    refusal-response wire shape.
//! 2. `publish_*` — the router's complete set through the real
//!    `twilight_http` bulk-set endpoint against the mock Discord double in
//!    `common`: one request, all 44 names, guild-only, permission bits as
//!    decimal strings. The REST executor ([TOG-10076]) owns the production
//!    call; this proves the payload it will send.
//!
//! Dev-only: never ships in the release binary.

// The shared double also serves the gateway half (S2's test); this target
// only drives its HTTP side, so the gateway members read as unused here.
#[allow(dead_code)]
mod common;

use common::APP_ID;
use twilight_model::{
    application::{
        command::CommandType,
        interaction::InteractionType,
        interaction::{
            application_command::{CommandData, CommandDataOption},
            message_component::MessageComponentInteractionData,
            modal::ModalInteractionData,
            Interaction, InteractionData,
        },
    },
    channel::message::component::ComponentType,
    gateway::payload::incoming::InteractionCreate,
    guild::{MemberFlags, Permissions},
    id::{AnonymizableId, Id},
    oauth::ApplicationIntegrationMap,
    user::User,
};
use two_bot_core::{
    ComponentHandler, ComponentOutcome, HandlerId, InteractionRouter, RouterGates, SlashOutcome,
    GAME_SELECT_ID, LFG_PREFIX, MANAGE_SERVER_REQUIRED, SELF_ROLE_PREFIX, SESSION_SELECT_ID,
    TICKET_CLAIM_ID, TICKET_CLOSE_ID, TICKET_OPEN_ID,
};
use two_bot_discord::{response_for_slash, route_interaction, RoutedInteraction};

const GUILD_ID: u64 = 1545644954272137297;
const PREFLIGHT_APP_ID: u64 = 1469137636663758888;

fn all_on() -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD_ID),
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

fn user(id: u64, bot: bool) -> User {
    User {
        accent_color: None,
        avatar: None,
        avatar_decoration: None,
        avatar_decoration_data: None,
        banner: None,
        bot,
        discriminator: 0,
        email: None,
        flags: None,
        global_name: None,
        id: Id::new(id),
        locale: None,
        mfa_enabled: None,
        name: "member".to_owned(),
        premium_type: None,
        primary_guild: None,
        public_flags: None,
        system: None,
        verified: None,
    }
}

#[allow(deprecated)]
fn slash(name: &str, permissions: Option<u64>) -> Interaction {
    Interaction {
        app_permissions: None,
        application_id: Id::new(APP_ID),
        attachment_size_limit: 10_485_760,
        authorizing_integration_owners: ApplicationIntegrationMap {
            guild: Some(AnonymizableId::Id(Id::new(GUILD_ID))),
            user: None,
        },
        channel: None,
        channel_id: None,
        context: None,
        data: Some(InteractionData::ApplicationCommand(Box::new(CommandData {
            guild_id: None,
            id: Id::new(1),
            name: name.to_owned(),
            kind: CommandType::ChatInput,
            options: Vec::<CommandDataOption>::new(),
            resolved: None,
            target_id: None,
        }))),
        entitlements: Vec::new(),
        guild: None,
        guild_id: Some(Id::new(GUILD_ID)),
        guild_locale: None,
        id: Id::new(7),
        kind: InteractionType::ApplicationCommand,
        locale: None,
        member: Some(twilight_model::guild::PartialMember {
            avatar: None,
            avatar_decoration_data: None,
            banner: None,
            communication_disabled_until: None,
            deaf: false,
            flags: MemberFlags::empty(),
            joined_at: None,
            mute: false,
            nick: None,
            permissions: permissions.map(Permissions::from_bits_truncate),
            premium_since: None,
            roles: Vec::new(),
            user: None,
        }),
        message: None,
        token: "routing-test-token".to_owned(),
        user: Some(user(99, false)),
    }
}

#[allow(deprecated)]
fn component(custom_id: &str, values: Vec<String>) -> Interaction {
    Interaction {
        app_permissions: None,
        application_id: Id::new(APP_ID),
        attachment_size_limit: 10_485_760,
        authorizing_integration_owners: ApplicationIntegrationMap {
            guild: Some(AnonymizableId::Id(Id::new(GUILD_ID))),
            user: None,
        },
        channel: None,
        channel_id: None,
        context: None,
        data: Some(InteractionData::MessageComponent(Box::new(
            MessageComponentInteractionData {
                custom_id: custom_id.to_owned(),
                component_type: ComponentType::TextSelectMenu,
                resolved: None,
                values,
            },
        ))),
        entitlements: Vec::new(),
        guild: None,
        guild_id: Some(Id::new(GUILD_ID)),
        guild_locale: None,
        id: Id::new(8),
        kind: InteractionType::MessageComponent,
        locale: None,
        member: None,
        message: None,
        token: "routing-test-token".to_owned(),
        user: Some(user(99, false)),
    }
}

#[allow(deprecated)]
fn modal(custom_id: &str) -> Interaction {
    Interaction {
        app_permissions: None,
        application_id: Id::new(APP_ID),
        attachment_size_limit: 10_485_760,
        authorizing_integration_owners: ApplicationIntegrationMap {
            guild: Some(AnonymizableId::Id(Id::new(GUILD_ID))),
            user: None,
        },
        channel: None,
        channel_id: None,
        context: None,
        data: Some(InteractionData::ModalSubmit(Box::new(
            ModalInteractionData {
                components: Vec::new(),
                custom_id: custom_id.to_owned(),
                resolved: None,
            },
        ))),
        entitlements: Vec::new(),
        guild: None,
        guild_id: Some(Id::new(GUILD_ID)),
        guild_locale: None,
        id: Id::new(9),
        kind: InteractionType::ModalSubmit,
        locale: None,
        member: None,
        message: None,
        token: "routing-test-token".to_owned(),
        user: Some(user(99, false)),
    }
}

// The tracing callsite cache is shared even with thread-local subscribers.
// Serialize both denial-emitting tests so an unsubscribed thread cannot race
// the audit subscriber when the permission-denial callsite is first registered.
static PERMISSION_AUDIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Capture structured security events without a global subscriber or a store.
type PermissionAuditFields = std::collections::BTreeMap<String, String>;

#[derive(Clone, Default)]
struct PermissionAudit(std::sync::Arc<std::sync::Mutex<Vec<PermissionAuditFields>>>);

impl tracing::Subscriber for PermissionAudit {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        #[derive(Default)]
        struct Fields(std::collections::BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().to_owned(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().to_owned(), value.to_owned());
            }
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        fields
            .0
            .insert("target".to_owned(), event.metadata().target().to_owned());
        self.0.lock().unwrap().push(fields.0);
    }
}

#[test]
fn overridden_discord_defaults_cannot_bypass_permissions_and_denials_are_audited() {
    use twilight_model::channel::message::MessageFlags;
    use two_bot_core::command_permissions::{CommandSurface, COMMAND_PERMISSIONS};

    let _permission_audit_guard = PERMISSION_AUDIT_LOCK.lock().unwrap();
    let mut router = InteractionRouter::new(all_on());
    router.enable_mod_preflight(PREFLIGHT_APP_ID);
    router.enable_home_stats(PREFLIGHT_APP_ID);
    let audit = PermissionAudit::default();
    let restricted: Vec<_> = COMMAND_PERMISSIONS
        .iter()
        .filter(|row| row.surface == CommandSurface::BuiltinSlash && row.required_permissions != 0)
        .collect();
    // 23 legacy restricted rows plus management-only command-inspect,
    // command-clone, command-disable, command-enable, command-edit, giveaway
    // and welcome-preview, plus purge-preview, channel-inspect, lockdown-preview,
    // automod-preview, lfg-edit, lfg-list, feed-inspect, game-mix, tempban-list
    // moderation-recent, mod-preflight, and stats. Discord defaults never replace any runtime
    // permission gate.
    assert_eq!(
        restricted.len(),
        44,
        "23 legacy restricted rows plus 21 Next-only management commands"
    );
    tracing::subscriber::with_default(audit.clone(), || {
        for row in &restricted {
            // These staff reads accept Administrator as an alternative, so the
            // hostile complement must lack both staff bits to remain denied.
            let missing_bits = if matches!(row.command, "game-mix" | "stats") {
                !(32 | 8)
            } else {
                !row.required_permissions
            };
            for permissions in [None, Some(0), Some(missing_bits)] {
                // Discord delivered a real ApplicationCommand despite the picker
                // defaults; bot permissions must not authorize the invoker.
                let mut interaction = slash(row.command, permissions);
                interaction.app_permissions = Some(Permissions::all());
                let RoutedInteraction::Slash { outcome, .. } =
                    route_interaction(&router, &interaction, Some(true))
                else {
                    panic!("expected slash refusal for {}", row.command);
                };
                let SlashOutcome::Refuse { refusal } = outcome else {
                    panic!(
                        "unauthorized invocation returned a handler for {}",
                        row.command
                    );
                };
                let response = response_for_slash(&outcome).expect("router owes a refusal reply");
                let data = response.data.unwrap();
                assert_eq!(data.flags, Some(MessageFlags::EPHEMERAL));
                assert_eq!(data.content, Some(refusal.message()));
            }
            let allowed = slash(row.command, Some(row.required_permissions));
            assert!(matches!(
                route_interaction(&router, &allowed, None),
                RoutedInteraction::Slash {
                    outcome: SlashOutcome::Handled { .. },
                    ..
                }
            ));
        }
    });
    let events = audit.0.lock().unwrap();
    assert_eq!(events.len(), restricted.len() * 3);
    for (row, events) in restricted.iter().zip(events.as_chunks::<3>().0) {
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event["message"], "command_permission_denied");
            assert_eq!(event["target"], "two_bot_core::command_permissions");
            assert_eq!(event["command"], row.command);
            assert_eq!(
                event["required_permissions"],
                row.required_permissions.to_string()
            );
            // IDs are decimal strings, never debug Some(..) (docs/logging.md).
            assert_eq!(event["guild_id"], GUILD_ID.to_string());
            // Exact metadata allowlist excludes tokens, options and user text.
            // A missing permission set leaves no key at all.
            let mut expected = vec![
                "command",
                "guild_id",
                "message",
                "required_permissions",
                "target",
            ];
            if index > 0 {
                expected.insert(0, "actor_permissions");
            }
            assert_eq!(
                event.keys().map(String::as_str).collect::<Vec<_>>(),
                expected
            );
            assert!(!format!("{event:?}").contains("routing-test-token"));
        }
        assert!(!events[0].contains_key("actor_permissions"));
        assert_eq!(events[1]["actor_permissions"], "0");
        // The slash helper builds member permissions via
        // Permissions::from_bits_truncate, so unknown high bits never reach
        // the audit path; pin the truncated decimal, not the raw !bits.
        let missing_bits = if matches!(row.command, "game-mix" | "stats") {
            !(32 | 8)
        } else {
            !row.required_permissions
        };
        assert_eq!(
            events[2]["actor_permissions"],
            Permissions::from_bits_truncate(missing_bits)
                .bits()
                .to_string()
        );
    }
}

fn slash_outcome(router: &InteractionRouter, name: &str) -> SlashOutcome {
    let interaction = slash(name, Some(u64::MAX));
    match route_interaction(router, &interaction, None) {
        RoutedInteraction::Slash { outcome, .. } => outcome,
        other => panic!("{name} must route as slash, got {other:?}"),
    }
}

#[test]
fn custom_rows_and_unknown_names_get_explicit_outcomes() {
    let router = InteractionRouter::new(all_on());
    let custom = slash("faq", Some(0));
    // Enabled row: everyone, no permission gate.
    assert_eq!(
        route_interaction(&router, &custom, Some(true)),
        RoutedInteraction::Slash {
            name: "faq".to_owned(),
            outcome: SlashOutcome::Handled {
                handler: HandlerId::AutomationCustom
            },
        }
    );
    // Disabled/missing rows and unknown names get the uniform private reply.
    for row in [Some(false), None] {
        assert_eq!(
            route_interaction(&router, &custom, row),
            RoutedInteraction::Slash {
                name: "faq".to_owned(),
                outcome: SlashOutcome::Unknown,
            }
        );
    }
    for name in ["rota-acknowledge", "definitely-not-a-command"] {
        assert_eq!(slash_outcome(&router, name), SlashOutcome::Unknown);
    }
}

#[test]
fn component_ids_and_prefixes_route() {
    let router = InteractionRouter::new(all_on());
    for (id, handler) in [
        (GAME_SELECT_ID, ComponentHandler::GamePicker),
        (SESSION_SELECT_ID, ComponentHandler::SessionPicker),
        (TICKET_OPEN_ID, ComponentHandler::Tickets),
        (TICKET_CLAIM_ID, ComponentHandler::Tickets),
        (TICKET_CLOSE_ID, ComponentHandler::Tickets),
    ] {
        let interaction = component(id, vec!["valorant".to_owned()]);
        assert_eq!(
            route_interaction(&router, &interaction, None),
            RoutedInteraction::Component {
                custom_id: id.to_owned(),
                values: vec!["valorant".to_owned()],
                outcome: ComponentOutcome::Handled { handler },
            },
            "{id} routes",
        );
    }
    for id in [
        &format!("{LFG_PREFIX}abc123"),
        &format!("{SELF_ROLE_PREFIX}games"),
        &format!("{SELF_ROLE_PREFIX}games:valorant"),
    ] {
        let RoutedInteraction::Component { outcome, .. } =
            route_interaction(&router, &component(id, Vec::new()), None)
        else {
            panic!("{id} must route as a component");
        };
        assert!(
            matches!(outcome, ComponentOutcome::Handled { .. }),
            "{id} routes by prefix",
        );
    }
    // Unknown ids reply; disabled surfaces remain fenced.
    assert!(matches!(
        route_interaction(&router, &component("two:unknown:thing", Vec::new()), None),
        RoutedInteraction::Component {
            outcome: ComponentOutcome::Unknown,
            ..
        }
    ));
    let off = InteractionRouter::new(RouterGates {
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
        announcements: false,
        ..all_on()
    });
    for id in [
        GAME_SELECT_ID,
        SESSION_SELECT_ID,
        TICKET_OPEN_ID,
        &format!("{LFG_PREFIX}x"),
        &format!("{SELF_ROLE_PREFIX}p"),
    ] {
        assert!(
            matches!(
                route_interaction(&off, &component(id, Vec::new()), None),
                RoutedInteraction::Component {
                    outcome: ComponentOutcome::Ignore,
                    ..
                }
            ),
            "{id} ignored while disabled",
        );
    }
}

#[test]
fn interaction_create_event_carries_routable_data() {
    // The gateway delivers interactions boxed in the event; the payload
    // survives the trip with name + guild intact.
    let interaction = slash("rank", Some(0));
    let event = twilight_model::gateway::event::Event::InteractionCreate(Box::new(
        InteractionCreate(interaction),
    ));
    let twilight_model::gateway::event::Event::InteractionCreate(boxed) = event else {
        panic!("event wraps the interaction");
    };
    let router = InteractionRouter::new(all_on());
    assert_eq!(
        route_interaction(&router, &boxed, None),
        RoutedInteraction::Slash {
            name: "rank".to_owned(),
            outcome: SlashOutcome::Handled {
                handler: HandlerId::Rank
            },
        }
    );
}

#[tokio::test]
async fn unknown_ids_names_and_refusals_reply_without_invoking_a_handler() {
    use common::{MockRest, ScriptedResponse};
    use two_bot_core::router::replies::{
        InteractionReply, EXPIRED_COMPONENT_REPLY, UNKNOWN_COMMAND_REPLY,
    };
    use two_bot_discord::{
        dispatch_interaction, ActionExecutor, DispatchOptions, InteractionReplyTransport,
    };
    let mock = MockRest::start(Vec::new(), ScriptedResponse::status(204)).await;
    let executor =
        ActionExecutor::with_proxy("reply-test-token".into(), Some(mock.origin())).unwrap();
    let router = InteractionRouter::new(all_on());
    for interaction in [
        slash("missing", Some(0)),
        component("two:unknown", Vec::new()),
        modal("two:unknown"),
        slash("command", Some(0)),
    ] {
        let transport = InteractionReplyTransport::new(&executor, &interaction);
        assert!(dispatch_interaction(
            &router,
            &interaction,
            &transport,
            DispatchOptions::default(),
            |_, _| async {
                panic!("unknown/refused interactions must not execute a handler");
                #[allow(unreachable_code)]
                Ok::<InteractionReply, &str>(InteractionReply::new("wrong", false))
            }
        )
        .await
        .unwrap());
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    for (i, request) in requests.iter().enumerate() {
        assert_eq!(request.method, "POST");
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["type"], 4);
        assert_eq!(body["data"]["flags"], 64);
        // Unknown slash names get the re-pick wording; stale
        // components/modals get the expired-control wording.
        let expected = match i {
            0 => UNKNOWN_COMMAND_REPLY,
            1 | 2 => EXPIRED_COMPONENT_REPLY,
            _ => MANAGE_SERVER_REQUIRED,
        };
        assert_eq!(body["data"]["content"], expected);
    }
    let mut foreign = component("two:unknown", Vec::new());
    foreign.guild_id = Some(Id::new(9999));
    let transport = InteractionReplyTransport::new(&executor, &foreign);
    assert!(!dispatch_interaction(
        &router,
        &foreign,
        &transport,
        DispatchOptions::default(),
        |_, _| async {
            panic!("foreign guild must not execute a handler");
            #[allow(unreachable_code)]
            Ok::<InteractionReply, &str>(InteractionReply::new("wrong", false))
        }
    )
    .await
    .unwrap());
    assert_eq!(mock.requests().len(), 4);
    mock.shutdown().await;
}

#[tokio::test]
async fn followup_requires_a_valid_message_identity_without_retrying() {
    use common::{MockRest, ScriptedResponse};
    use two_bot_core::router::replies::ReplyOperation;
    use two_bot_discord::ActionExecutor;
    for response in [
        ScriptedResponse::status(204),
        ScriptedResponse::json(200, serde_json::json!({"id": "0"})),
        ScriptedResponse::json(200, serde_json::json!({"id": "not-a-snowflake"})),
    ] {
        let mock = MockRest::start(Vec::new(), response).await;
        let executor =
            ActionExecutor::with_proxy("reply-test-token".into(), Some(mock.origin())).unwrap();
        let result = executor
            .execute_reply_operation(
                1111,
                7,
                "routing-test-token",
                ReplyOperation::Followup(two_bot_core::router::replies::InteractionReply::new(
                    "private", true,
                )),
            )
            .await;
        assert!(result.is_err(), "must not invent a followup edit target");
        assert_eq!(
            mock.requests().len(),
            1,
            "uncertain creation is not retried"
        );
        mock.shutdown().await;
    }
}
