#![cfg(test)]

use super::*;
use crate::command_runtime_tests::{message, slash};
use crate::discord_test_common::{MockRest, ScriptedResponse};
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use twilight_model::{
    application::interaction::message_component::MessageComponentInteractionData, id::Id,
};
use two_bot_core::self_roles::{self_role_custom_id, SelfRoleOption};
use two_bot_core::settings::{live_channel, SettingRow, SettingsSnapshot};

pub(crate) const GUILD: u64 = 100_000_000_000_000_001;
const USER: u64 = 100_000_000_000_000_002;
const BOT: u64 = 100_000_000_000_000_003;
const CHANNEL: u64 = 100_000_000_000_000_007;
const MESSAGE: u64 = 100_000_000_000_000_008;

pub(crate) fn component(panel: &SelfRolePanel, event_id: u64, values: Vec<String>) -> Interaction {
    let mut interaction = slash("unused", Some(panel.channel_id.parse().unwrap()), vec![]);
    interaction.guild_id = Some(Id::new(GUILD));
    interaction.id = Id::new(event_id);
    interaction.kind = InteractionType::MessageComponent;
    interaction
        .member
        .as_mut()
        .unwrap()
        .user
        .as_mut()
        .unwrap()
        .id = Id::new(USER);
    let mut source = message(1, panel.channel_id.parse().unwrap(), true, Some(GUILD));
    source.id = Id::new(panel.message_id.parse().unwrap());
    interaction.message = Some(source);
    interaction.data = Some(InteractionData::MessageComponent(Box::new(
        MessageComponentInteractionData {
            custom_id: self_role_custom_id(
                &panel.id,
                (panel.mode == PanelMode::Button).then_some("new"),
            ),
            component_type: if panel.mode == PanelMode::Button {
                ComponentType::Button
            } else {
                ComponentType::TextSelectMenu
            },
            resolved: None,
            values,
        },
    )));
    interaction
}

pub(crate) fn reaction() -> GatewayReaction {
    GatewayReaction {
        burst: false,
        burst_colors: vec![],
        channel_id: Id::new(CHANNEL),
        emoji: EmojiReactionType::Unicode { name: "b".into() },
        guild_id: Some(Id::new(GUILD)),
        member: None,
        message_author_id: None,
        message_id: Id::new(MESSAGE),
        user_id: Id::new(USER),
    }
}

/// Lazy agent-testdb pool: these fixtures never perform database I/O.
fn lazy_store() -> SelfRoleStore {
    let options = PgConnectOptions::new()
        .host("agent-testdb")
        .port(5432)
        .username("agent_test")
        .password("")
        .database("agent_test");
    SelfRoleStore::new(PgPoolOptions::new().connect_lazy_with(options))
}

fn runtime() -> SelfRoleRuntime {
    SelfRoleRuntime {
        store: lazy_store(),
        executor: ActionExecutor::with_proxy(
            "fixture-token".into(),
            Some("http://127.0.0.1:9".into()),
        )
        .unwrap(),
        guild_id: GUILD.to_string(),
        bot_id: BOT.to_string(),
    }
}

fn gates(mode: PanelMode) -> SelfRoleGates {
    SelfRoleGates {
        dry_run: false,
        panels: vec![SelfRolePanel {
            id: "games".into(),
            channel_id: CHANNEL.to_string(),
            message_id: MESSAGE.to_string(),
            mode,
            exclusive: true,
            color: false,
            options: vec![SelfRoleOption {
                key: "new".into(),
                label: "New".into(),
                role_id: "100000000000000004".into(),
                permissions: "0".into(),
                emoji: Some("b".into()),
                description: None,
            }],
        }],
    }
}

fn service(mode: PanelMode) -> SelfRoleService {
    SelfRoleService::new(
        runtime(),
        gates(mode),
        &[GUILD.to_string()].into_iter().collect(),
    )
    .unwrap()
}

#[tokio::test]
async fn admission_terminal_rejection_never_reports_unresolved() {
    let service = service(PanelMode::Select);
    let panel = &gates(PanelMode::Select).panels[0];
    for code in ["unsafe_live_roles", "disallowed_role_permission", "unknown"] {
        let result = service
            .handle_admission(Ok(Admission::Rejected(code)), panel, "fixture-event")
            .await;
        assert_eq!(result, SelfRoleResult::Rejected, "code={code}");
        for color in [false, true] {
            let reply = result.reply(color);
            assert_eq!(reply, "This role selection could not be applied. Try again later, or contact a server admin to check this panel.");
            assert!(!reply.contains("unresolved"));
        }
    }
}

#[tokio::test]
async fn admission_unavailable_evidence_never_reports_terminal_rejection() {
    let service = service(PanelMode::Select);
    let panel = &gates(PanelMode::Select).panels[0];
    for error in [
        RuntimeError::InvalidSnapshot,
        RuntimeError::Store(StoreErrorKind::Database),
        RuntimeError::Store(StoreErrorKind::Timeout),
    ] {
        let result = service
            .handle_admission(Err(error), panel, "fixture-event")
            .await;
        assert_eq!(result, SelfRoleResult::Pending);
        for color in [false, true] {
            let reply = result.reply(color);
            assert_eq!(reply, "This role selection is unresolved; no successful change has been confirmed. Please wait a moment and try again; if it keeps failing, contact a server admin.");
            assert!(!reply.contains("could not be applied"));
        }
    }
}

/// A valid stored catalogue with a distinct panel id, proving the live row
/// wins over (rather than merges into) the boot catalogue.
fn live_catalogue() -> serde_json::Value {
    json!([{
        "id": "live-games",
        "channelId": "111111111111111111",
        "messageId": "555555555555555555",
        "mode": "button",
        "options": [{
            "key": "chess",
            "label": "Chess",
            "roleId": "222222222222222222",
            "permissions": "0"
        }]
    }])
}

#[test]
fn live_panels_resolve_store_first_with_boot_fallback() {
    let boot = gates(PanelMode::Button).panels;
    assert_eq!(boot.len(), 1);
    assert_eq!(boot[0].id, "games");
    let guild = GUILD.to_string();
    // No snapshot (poller parked or pre-first-poll) reads boot.
    assert_eq!(live_panels_with(&guild, &boot, None), boot);
    let (mut writer, live) = live_channel();
    assert_eq!(live_panels_with(&guild, &boot, Some(&live)), boot);
    // Every publish moves the revision: the channel only republishes on
    // moved marks, so a repeated revision would read back stale.
    let mut revision = 0;
    let mut publish = |rows: Vec<SettingRow>| {
        revision += 1;
        writer.publish(&SettingsSnapshot { revision, rows })
    };
    let row = |guild: &str, value: serde_json::Value| SettingRow {
        guild_id: guild.to_owned(),
        key: PANELS_KEY.to_owned(),
        value,
        version: 1,
    };
    // A stored catalogue wins over the boot one.
    publish(vec![row(&guild, live_catalogue())]);
    let resolved = live_panels_with(&guild, &boot, Some(&live));
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].id, "live-games");
    // A stored empty array resolves to no panels (live disable).
    publish(vec![row(&guild, json!([]))]);
    assert!(live_panels_with(&guild, &boot, Some(&live)).is_empty());
    // Unparsable rows fall back to boot: a bypassed write guard must not
    // blank live pickers.
    for stored in [json!("not-json"), json!({"panels": []}), json!(7)] {
        publish(vec![row(&guild, stored.clone())]);
        assert_eq!(
            live_panels_with(&guild, &boot, Some(&live)),
            boot,
            "{stored} must fall back to boot"
        );
    }
    // Another guild's row never leaks across.
    publish(vec![row("other-guild", live_catalogue())]);
    assert_eq!(live_panels_with(&guild, &boot, Some(&live)), boot);
    // Deleting the row hands the catalogue back to boot.
    publish(vec![]);
    assert_eq!(live_panels_with(&guild, &boot, Some(&live)), boot);
}

#[tokio::test]
async fn recover_panels_empty_sweeps_nothing() {
    let service = service(PanelMode::Button);
    assert_eq!(service.recover_panels(&[]).await.unwrap(), 0);
}

#[tokio::test]
async fn recovery_job_has_bounded_cadence_jitter_and_owned_service() {
    let service = Arc::new(service(PanelMode::Button));
    let job = service.recovery_job();
    assert_eq!(job.name, RECOVERY_JOB_NAME);
    assert_eq!(job.cadence, Duration::from_secs(30));
    assert_eq!(job.timeout, Duration::from_secs(25));
    assert!(job.startup_jitter <= Duration::from_secs(5));
    assert_eq!(Arc::strong_count(&service), 2);
    drop(job);
    assert_eq!(Arc::strong_count(&service), 1);
}

#[test]
fn recovery_error_class_keeps_each_store_kind_distinct() {
    use two_bot_discord::executor::self_roles::SelfRoleRestError;

    assert_eq!(
        recovery_error_class(RuntimeError::Store(StoreErrorKind::Timeout)),
        ErrorClass::Timeout
    );
    assert_eq!(
        recovery_error_class(RuntimeError::Store(StoreErrorKind::Database)),
        ErrorClass::Database
    );
    // A zero-row receipt completion answered successfully, so it must not
    // report as a database failure. State mismatches share the
    // configuration class without becoming `Stale`.
    assert_eq!(
        recovery_error_class(RuntimeError::Store(StoreErrorKind::UnmatchedReceipt)),
        ErrorClass::Configuration
    );
    assert_eq!(
        recovery_error_class(RuntimeError::Rest(SelfRoleRestError::RateLimited)),
        ErrorClass::Rest
    );
    assert_eq!(
        recovery_error_class(RuntimeError::Stale),
        ErrorClass::Configuration
    );
}

#[tokio::test]
async fn empty_or_denied_catalogue_never_registers_a_surface() {
    let allowlist = [GUILD.to_string()].into_iter().collect();
    assert!(SelfRoleService::new(
        runtime(),
        SelfRoleGates {
            panels: vec![],
            dry_run: false
        },
        &allowlist
    )
    .is_none());
    assert!(SelfRoleService::new(runtime(), gates(PanelMode::Button), &HashSet::new()).is_none());
}

#[tokio::test]
async fn invalid_catalogue_parks_service_at_boot() {
    // A catalogue the strict parser refuses (21 reactions exceeds Discord's
    // 20-reaction bound) must park `from_env` before any REST or store use.
    let key = "TWO_SELF_ROLE_PANELS";
    let prior = std::env::var(key).ok();
    let options = (0..21)
        .map(|i| {
            format!(
                "{{\"key\":\"k{i:02}\",\"label\":\"Chess\",\"roleId\":\"10000000000000{:04}\",\"permissions\":\"0\",\"emoji\":\"e{i:02}\"}}",
                100 + i,
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    std::env::set_var(
        key,
        format!(
            "[{{\"id\":\"react\",\"channelId\":\"{CHANNEL}\",\"messageId\":\"{MESSAGE}\",\"mode\":\"reaction\",\"options\":[{options}]}}]"
        ),
    );
    let options = PgConnectOptions::new()
        .host("agent-testdb")
        .port(5432)
        .username("agent_test")
        .password("")
        .database("agent_test");
    let pool = PgPoolOptions::new().connect_lazy_with(options);
    let parked = SelfRoleService::from_env(pool, "fixture-token", GUILD).await;
    assert!(parked.is_none());
    match prior {
        Some(value) => std::env::set_var(key, value),
        None => std::env::remove_var(key),
    }
}

#[test]
fn boot_allowlist_is_only_the_pinned_staging_guild() {
    let allowlist = staging_allowlist();
    assert_eq!(allowlist.len(), 1);
    assert!(allowlist.contains(TWO_STAGING_GUILD_ID));
    assert!(!allowlist.contains(two_bot_core::TWO_GUILD_ID));
}

#[tokio::test]
async fn boot_checks_catalogue_and_staging_guild_before_one_identity_read() {
    let mock = MockRest::start(
        vec![],
        ScriptedResponse::json(200, json!({"id": BOT.to_string(), "bot": true})),
    )
    .await;
    let executor =
        || ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin())).unwrap();
    let allowlist: HashSet<String> = [GUILD.to_string()].into_iter().collect();
    let empty = SelfRoleGates {
        panels: vec![],
        dry_run: false,
    };
    assert!(
        SelfRoleService::boot(empty, lazy_store(), executor(), GUILD, &allowlist, None)
            .await
            .is_none()
    );
    let denied = GUILD + 1;
    assert!(SelfRoleService::boot(
        gates(PanelMode::Button),
        lazy_store(),
        executor(),
        denied,
        &allowlist,
        None,
    )
    .await
    .is_none());
    assert!(mock.requests().is_empty());

    let service = SelfRoleService::boot(
        gates(PanelMode::Button),
        lazy_store(),
        executor(),
        GUILD,
        &allowlist,
        None,
    )
    .await
    .expect("approved staging catalogue");
    assert_eq!(service.runtime.guild_id, GUILD.to_string());
    assert_eq!(service.runtime.bot_id, BOT.to_string());
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/api/v10/users/@me");
}

#[tokio::test]
async fn boot_parks_without_a_verified_bot_identity() {
    for response in [
        ScriptedResponse::status(500),
        ScriptedResponse::json(200, json!({"id": BOT.to_string(), "bot": false})),
    ] {
        let mock = MockRest::start(vec![], response).await;
        let executor =
            ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin())).unwrap();
        let allowlist = [GUILD.to_string()].into_iter().collect();
        assert!(SelfRoleService::boot(
            gates(PanelMode::Select),
            lazy_store(),
            executor,
            GUILD,
            &allowlist,
            None,
        )
        .await
        .is_none());
        assert_eq!(mock.requests().len(), 1);
    }
}

const FIXTURE_PILOT: HomePilot = HomePilot {
    channel_id: "100000000000000007",
    message_id: "100000000000000008",
    role_id: "100000000000000004",
};

fn pilot_gates() -> SelfRoleGates {
    let mut gates = gates(PanelMode::Reaction);
    let panel = &mut gates.panels[0];
    panel.id = "community-announcements".into();
    panel.exclusive = false;
    panel.options[0].emoji = Some("🔔".into());
    gates
}

#[test]
fn home_catalogue_requires_exact_pilot_scope() {
    let allows = |gates: &SelfRoleGates, pins| {
        catalogue_allowed(TWO_GUILD_ID, &gates.panels, &staging_allowlist(), pins)
    };
    let gates = pilot_gates();
    assert!(allows(&gates, Some(&FIXTURE_PILOT)));
    assert!(!allows(&gates, None));

    let mismatches: [fn(&mut SelfRolePanel); 10] = [
        |panel| panel.id.push_str("-other"),
        |panel| panel.channel_id = "100000000000000009".into(),
        |panel| panel.message_id = "100000000000000009".into(),
        |panel| panel.mode = PanelMode::Button,
        |panel| panel.exclusive = true,
        |panel| panel.color = true,
        |panel| panel.options[0].role_id = "100000000000000009".into(),
        |panel| panel.options[0].permissions = "1024".into(),
        |panel| panel.options[0].emoji = Some("✅".into()),
        |panel| panel.options.push(panel.options[0].clone()),
    ];
    for change in mismatches {
        let mut wrong = gates.clone();
        change(&mut wrong.panels[0]);
        assert!(!allows(&wrong, Some(&FIXTURE_PILOT)), "{wrong:?}");
    }
    let everyone = HomePilot {
        role_id: TWO_GUILD_ID,
        ..FIXTURE_PILOT
    };
    let mut wrong = gates.clone();
    wrong.panels[0].options[0].role_id = TWO_GUILD_ID.into();
    assert!(!allows(&wrong, Some(&everyone)));
    let mut wrong = gates;
    wrong.panels.push(wrong.panels[0].clone());
    assert!(!allows(&wrong, Some(&FIXTURE_PILOT)));
}

#[tokio::test]
async fn home_pilot_accepts_only_pinned_reactions_despite_live_catalogue() {
    let mock = MockRest::start(
        vec![],
        ScriptedResponse::json(200, json!({"id": BOT.to_string(), "bot": true})),
    )
    .await;
    let executor =
        || ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin())).unwrap();
    let guild_id = TWO_GUILD_ID.parse().unwrap();
    let staging = staging_allowlist();
    assert!(SelfRoleService::boot(
        pilot_gates(),
        lazy_store(),
        executor(),
        guild_id,
        &staging,
        None,
    )
    .await
    .is_none());
    assert!(mock.requests().is_empty());
    let service = SelfRoleService::boot(
        pilot_gates(),
        lazy_store(),
        executor(),
        guild_id,
        &staging,
        Some(&FIXTURE_PILOT),
    )
    .await
    .expect("pinned home catalogue");
    assert_eq!(mock.requests().len(), 1);

    let (mut writer, live) = live_channel();
    writer.publish(&SettingsSnapshot {
        revision: 1,
        rows: vec![SettingRow {
            guild_id: TWO_GUILD_ID.into(),
            key: PANELS_KEY.into(),
            value: live_catalogue(),
            version: 1,
        }],
    });
    service.set_live_settings(live);
    let mut event = reaction();
    event.guild_id = Some(Id::new(guild_id));
    event.emoji = EmojiReactionType::Unicode {
        name: "🔔".into()
    };
    for remove in [false, true] {
        let input = service
            .reaction_input(&event, remove)
            .expect("pinned reaction");
        assert_eq!(input.panel.options[0].role_id, FIXTURE_PILOT.role_id);
        assert!(
            matches!(input.request.selection, Selection::Reaction { remove: selected, .. } if selected == remove)
        );
    }
    let mismatches: [fn(&mut GatewayReaction); 5] = [
        |event| event.guild_id = Some(Id::new(GUILD)),
        |event| event.channel_id = Id::new(CHANNEL + 1),
        |event| event.message_id = Id::new(MESSAGE + 1),
        |event| event.emoji = EmojiReactionType::Unicode { name: "✅".into() },
        |event| event.user_id = Id::new(BOT),
    ];
    for change in mismatches {
        let mut wrong = event.clone();
        change(&mut wrong);
        assert!(service.reaction_input(&wrong, false).is_none());
        assert!(service.reaction_input(&wrong, true).is_none());
    }
    let mut input = service
        .reaction_input(&event, false)
        .expect("pinned reaction");
    input.panel.options[0].role_id = "222222222222222222".into();
    assert_eq!(service.handle(&input).await, SelfRoleResult::Ignored);
    assert_eq!(mock.requests().len(), 1);
}

pub(crate) async fn home_pilot_admits_with_a_stale_settings_revision(
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mock = MockRest::start(
        vec![ScriptedResponse::json(
            200,
            json!({"id": BOT.to_string(), "bot": true}),
        )],
        ScriptedResponse::status(404),
    )
    .await;
    let executor = ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin()))?;
    let guild_id = TWO_GUILD_ID.parse()?;
    let service = SelfRoleService::boot(
        pilot_gates(),
        SelfRoleStore::new(pool.clone()),
        executor,
        guild_id,
        &staging_allowlist(),
        Some(&FIXTURE_PILOT),
    )
    .await
    .expect("pinned home catalogue");
    let (mut writer, live) = live_channel();
    writer.publish(&SettingsSnapshot {
        revision: 1,
        rows: vec![],
    });
    service.set_live_settings(live);
    sqlx::query("UPDATE guild_settings_revision SET revision = 2 WHERE singleton = TRUE")
        .execute(pool)
        .await?;

    let mut event = reaction();
    event.guild_id = Some(Id::new(guild_id));
    event.emoji = EmojiReactionType::Unicode {
        name: "🔔".into()
    };
    let input = service
        .reaction_input(&event, false)
        .expect("pinned reaction");
    // The audit must exist even though the settings cache is behind. The mock
    // refuses the source message read, so this fixture issues no role writes.
    assert_eq!(service.handle(&input).await, SelfRoleResult::Pending);
    let (stored_guild, stored_role): (String, String) =
        sqlx::query_as("SELECT guild_id, role_id FROM self_role_audit WHERE event_id = $1")
            .bind(&input.request.event_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(stored_guild, TWO_GUILD_ID);
    assert_eq!(stored_role, FIXTURE_PILOT.role_id);
    assert_eq!(mock.requests().len(), 2);
    assert_eq!(
        mock.requests()[1].path,
        format!("/api/v10/channels/{CHANNEL}/messages/{MESSAGE}")
    );
    mock.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn components_require_guild_member_source_and_matching_surface() {
    let service = service(PanelMode::Button);
    let good = component(&service.panels[0], 100_000_000_000_000_020, vec![]);
    assert!(service.component_input(&good).is_some());
    for fault in [
        "guild",
        "message",
        "channel",
        "member",
        "bot",
        "modal",
        "surface",
        "values",
        "custom_id",
    ] {
        let mut bad = good.clone();
        match fault {
            "guild" => bad.guild_id = Some(Id::new(GUILD + 1)),
            "message" => bad.message.as_mut().unwrap().id = Id::new(MESSAGE + 1),
            "channel" => bad.message.as_mut().unwrap().channel_id = Id::new(CHANNEL + 1),
            "member" => bad.member = None,
            "bot" => bad.member.as_mut().unwrap().user.as_mut().unwrap().bot = true,
            "modal" => bad.kind = InteractionType::ModalSubmit,
            other => {
                let Some(InteractionData::MessageComponent(data)) = &mut bad.data else {
                    unreachable!()
                };
                match other {
                    "surface" => data.component_type = ComponentType::TextSelectMenu,
                    "values" => data.values = vec!["new".into()],
                    "custom_id" => data.custom_id = "two:self-role:games:new:extra".into(),
                    _ => unreachable!(),
                }
            }
        }
        assert!(service.component_input(&bad).is_none(), "{fault}");
    }
}

#[tokio::test]
async fn selects_accept_empty_but_refuse_duplicate_unknown_or_excess_options() {
    let mut service = service(PanelMode::Select);
    let mut old = service.panels[0].options[0].clone();
    old.key = "old".into();
    old.role_id = "100000000000000009".into();
    service.panels[0].options.push(old);
    let id = 100_000_000_000_000_021;
    let empty = component(&service.panels[0], id, vec![]);
    assert!(service.component_input(&empty).is_some());
    assert!(service
        .component_input(&component(&service.panels[0], id, vec!["new".into()]))
        .is_some());
    for values in [
        vec!["new".into(), "new".into()],
        vec!["unknown".into()],
        vec!["new".into(), "old".into()],
    ] {
        assert!(service
            .component_input(&component(&service.panels[0], id, values))
            .is_none());
    }
}

#[tokio::test]
async fn reaction_partials_mint_unique_identity_before_work_and_match_deleted_custom_emoji() {
    let mut service = service(PanelMode::Reaction);
    let event = reaction();
    let first = service.reaction_input(&event, false).unwrap();
    let second = service.reaction_input(&event, true).unwrap();
    assert_ne!(first.request.event_id, second.request.event_id);
    assert_ne!(first.request.event_order, second.request.event_order);
    assert!(matches!(
        second.request.selection,
        Selection::Reaction { remove: true, .. }
    ));
    let mut bad = event.clone();
    bad.guild_id = None;
    assert!(service.reaction_input(&bad, false).is_none());
    bad = event.clone();
    bad.user_id = Id::new(BOT);
    assert!(service.reaction_input(&bad, false).is_none());
    service.panels[0].options[0].emoji = Some("<:chess:100000000000000010>".into());
    let mut custom = event;
    custom.emoji = EmojiReactionType::Custom {
        animated: false,
        id: Id::new(100_000_000_000_000_010),
        name: None,
    };
    assert!(service.reaction_input(&custom, false).is_some());
}

#[test]
fn every_result_reply_pins_its_exact_text_in_both_color_modes() {
    for color in [false, true] {
        assert_eq!(
            SelfRoleResult::Settled(SettledOutcome::Assigned).reply(color),
            "Role added.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Settled(SettledOutcome::Removed).reply(color),
            "Role removed.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Settled(SettledOutcome::Switched).reply(color),
            if color {
                "Color updated."
            } else {
                "Role updated."
            },
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Settled(SettledOutcome::AlreadyHeld).reply(color),
            "No role changes were needed.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Settled(SettledOutcome::AlreadyAbsent).reply(color),
            "No role changes were needed.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Settled(SettledOutcome::Rejected).reply(color),
            "I could not change that role. Staff have been notified in the logs.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::DryRun.reply(color),
            "Dry run recorded; no roles were changed.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Duplicate.reply(color),
            "This selection is already being handled or was handled earlier.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Ignored.reply(color),
            "This role selection could not be applied.",
            "color={color}"
        );
        assert_eq!(
            SelfRoleResult::Rejected.reply(color),
            "This role selection could not be applied. Try again later, or contact a server admin to check this panel.",
            "color={color}"
        );
        for refusal in [
            SafeRefusal::MissingManageRoles,
            SafeRefusal::MissingRole,
            SafeRefusal::RoleHierarchy,
        ] {
            assert_eq!(
                SelfRoleResult::Refused(refusal).reply(color),
                refusal.reply(),
                "color={color}"
            );
        }
        assert_eq!(
            SelfRoleResult::Pending.reply(color),
            "This role selection is unresolved; no successful change has been confirmed. Please wait a moment and try again; if it keeps failing, contact a server admin.",
            "color={color}"
        );
    }
}

/// Run one admission outcome in its component flow with the production log
/// layer and send its reply through the executor. Returns the reply content
/// on the wire and the `interaction_completed` line.
async fn flow_reply(
    event_id: u64,
    admission: Result<Admission, RuntimeError>,
) -> (String, serde_json::Value) {
    let service = service(PanelMode::Select);
    let panel = &gates(PanelMode::Select).panels[0];
    let mock = MockRest::start(
        vec![ScriptedResponse::json(200, json!({"id": "99"}))],
        ScriptedResponse::status(500),
    )
    .await;
    let executor = ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin())).unwrap();
    let interaction = component(panel, event_id, vec![]);
    let capture = crate::logging::Capture::default();
    let _default =
        tracing::subscriber::set_default(crate::logging::capture_subscriber(capture.clone()));
    two_bot_discord::flow::in_interaction_flow(&interaction, async {
        let result = service
            .handle_admission(admission, panel, "fixture-event")
            .await;
        let sent = executor
            .edit_interaction_response(
                interaction.application_id.get(),
                &interaction.token,
                result.reply(false),
            )
            .await;
        assert!(sent.is_ok());
    })
    .await;
    let requests = mock.requests();
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).expect("edit body");
    let completed = capture
        .lines()
        .into_iter()
        .find(|line| line["msg"] == "interaction_completed")
        .expect("completion line");
    mock.shutdown().await;
    (
        body["content"].as_str().unwrap_or_default().to_owned(),
        completed,
    )
}

/// A pending (unresolved) selection is a failure: its reply ends with the
/// flow's exact `Ref:`. Ignored and rejected selections are policy, no `Ref:`.
#[tokio::test]
async fn pending_selection_in_a_flow_shows_its_reference_and_policy_results_do_not() {
    let reference = two_bot_core::reference::Reference::from_snowflake(901);
    let (reply, completed) = flow_reply(901, Err(RuntimeError::InvalidSnapshot)).await;
    assert_eq!(
        reply,
        format!(
            "{}\n-# Ref: {reference}",
            SelfRoleResult::Pending.reply(false)
        )
    );
    assert_eq!(completed["outcome"], "failed");
    assert_eq!(completed["error_class"], "self_role_pending");
    assert_eq!(completed["ref"], reference.to_string());

    for (id, admission, expected) in [
        (902, Ok(Admission::Ignored), SelfRoleResult::Ignored),
        (
            903,
            Ok(Admission::Rejected("unknown")),
            SelfRoleResult::Rejected,
        ),
    ] {
        let (reply, completed) = flow_reply(id, admission).await;
        assert_eq!(reply, expected.reply(false));
        assert_eq!(completed["outcome"], "ok");
    }
}
