//! Real binary acceptance against the existing scripted Discord REST double.

#[allow(dead_code)]
#[path = "../../discord/tests/common/mod.rs"]
mod common;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use std::time::Duration;
use twilight_model::guild::Permissions;

const TOKEN: &str = "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.preflight-fixture-not-a-credential";
const GUILD: u64 = 1545644954272137297;
const BOT: u64 = 1469137636663758888;
const BOT_ROLE: u64 = 4444;
const TARGET_ROLE: u64 = 5555;
const CHANNEL: u64 = 6666;

fn user() -> Value {
    json!({"id": BOT.to_string(), "username": TOKEN, "discriminator": "0001", "bot": true, "mfa_enabled": false})
}

fn role(id: u64, permissions: Permissions, position: u64, managed: bool) -> Value {
    json!({
        "id": id.to_string(), "name": TOKEN, "color": 0, "colors": {"primary_color": 0},
        "hoist": false, "position": position, "managed": managed, "mentionable": false,
        "permissions": permissions.bits().to_string(), "flags": 0
    })
}

fn permissions() -> Permissions {
    Permissions::MANAGE_GUILD
        | Permissions::VIEW_CHANNEL
        | Permissions::CREATE_INVITE
        | Permissions::MANAGE_ROLES
        | Permissions::MANAGE_EVENTS
        | Permissions::SEND_MESSAGES
        | Permissions::EMBED_LINKS
        | Permissions::MANAGE_MESSAGES
}

fn script(
    base: Permissions,
    flags: u64,
    target_position: u64,
    managed: bool,
    channel: Value,
) -> Vec<ScriptedResponse> {
    script_channels(base, flags, target_position, managed, vec![channel])
}

/// `GET /gateway/bot` body: the session-start budget Discord enforces as a
/// hard daily limit. `remaining` drives the PASS/WARN/FAIL cutover gate.
fn gateway(remaining: u32) -> Value {
    json!({"url": "wss://gateway.discord.gg", "shards": 1,
        "session_start_limit": {"total": 1000, "remaining": remaining,
            "reset_after": 84_686_789, "max_concurrency": 1}})
}

fn script_channels(
    base: Permissions,
    flags: u64,
    target_position: u64,
    managed: bool,
    channels: Vec<Value>,
) -> Vec<ScriptedResponse> {
    script_channels_gateway(
        base,
        flags,
        target_position,
        managed,
        gateway(998),
        channels,
    )
}

fn script_channels_gateway(
    base: Permissions,
    flags: u64,
    target_position: u64,
    managed: bool,
    gateway_body: Value,
    channels: Vec<Value>,
) -> Vec<ScriptedResponse> {
    let mut bodies = vec![
        user(),
        json!({"id": BOT.to_string(), "name": TOKEN, "description": "", "bot_public": true,
            "bot_require_code_grant": false, "verify_key": "fixture", "flags": flags}),
        gateway_body,
        json!({"user": user(), "roles": [BOT_ROLE.to_string()], "deaf": false, "mute": false, "flags": 0}),
        json!([
            role(GUILD, Permissions::empty(), 0, false),
            role(BOT_ROLE, base, 10, true),
            role(TARGET_ROLE, Permissions::empty(), target_position, managed)
        ]),
        json!([]),
    ];
    bodies.extend(channels);
    bodies
        .into_iter()
        .map(|body| ScriptedResponse::json(200, body))
        .collect()
}

fn channel() -> Value {
    json!({"id": CHANNEL.to_string(), "guild_id": GUILD.to_string(), "name": TOKEN, "type": 0, "permission_overwrites": []})
}

const CATEGORY: u64 = 7777;

/// Ticket category destination: a GuildCategory (type 4) in the target guild.
fn category_channel() -> Value {
    json!({"id": CATEGORY.to_string(), "guild_id": GUILD.to_string(), "name": TOKEN, "type": 4, "permission_overwrites": []})
}

/// The same category slot served as a text channel: must fail as a mismatch.
fn category_channel_as_text() -> Value {
    json!({"id": CATEGORY.to_string(), "guild_id": GUILD.to_string(), "name": TOKEN, "type": 0, "permission_overwrites": []})
}

async fn cli(mock: &MockRest, args: &[&str], vars: &[(&str, &str)]) -> std::process::Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_two-bot"));
    command
        .env_clear()
        .arg("preflight")
        .args(args)
        .env("DISCORD_TOKEN", TOKEN)
        .env("GUILD_ID", GUILD.to_string())
        .env("TWO_ONBOARDING_MODE", "session")
        .env("DISCORD_STAFF_ALERT_CHANNEL_ID", CHANNEL.to_string())
        .env("DISCORD_PREFLIGHT_API_BASE", mock.origin())
        .env("DATABASE_URL", "postgresql://must-not-be-used.invalid/bot")
        .kill_on_drop(true);
    for (key, value) in vars {
        if *key == "__REMOVE_DISCORD_TOKEN__" {
            command.env_remove("DISCORD_TOKEN");
        } else {
            command.env(key, value);
        }
    }
    let output = tokio::time::timeout(Duration::from_secs(15), command.output())
        .await
        .expect("preflight bounded")
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stdout).contains(TOKEN));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
    assert!(mock
        .requests()
        .iter()
        .all(|request| request.method == "GET" && request.body.is_empty()));
    output
}

async fn mock(script: Vec<ScriptedResponse>) -> MockRest {
    MockRest::start(
        script,
        ScriptedResponse::json(404, json!({"message": "unexpected request", "code": 10003})),
    )
    .await
}

fn ticket_triple(staff: &str) -> Vec<(&str, &str)> {
    vec![
        ("DISCORD_TICKET_CATEGORY_ID", "7777"),
        ("DISCORD_TICKET_STAFF_ROLE_ID", staff),
        ("DISCORD_TICKET_PANEL_CHANNEL_ID", "6666"),
    ]
}

#[tokio::test]
async fn refused_activation_requests_no_privileged_message_content_intent() {
    let mock = mock(script(permissions(), 1 << 14, 1, false, channel())).await;
    let output = cli(
        &mock,
        &["--json"],
        &[
            ("DISCORD_TOKEN", "preflight-fixture-not-a-credential"),
            ("TWO_AUTOMOD", "1"),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(0));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["check"] == "Message Content intent")
        .expect("message content check present");
    assert_eq!(check["status"], "PASS");
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("runtime requested=false"),
        "{}",
        check["detail"]
    );
    mock.shutdown().await;
}

/// TOG-11802: the ticket staff role reuses the hierarchy gate (missing,
/// managed, @everyone, or not strictly below the bot fails closed), and the
/// ticket category slot requires GuildCategory. Static guidance only; the
/// report must never echo the fake token.
#[tokio::test]
async fn ticket_staff_role_and_category_fail_closed() {
    let pass_mock = mock(script_channels(
        permissions(),
        (1 << 15) | (1 << 18),
        1,
        false,
        vec![channel(), category_channel()],
    ))
    .await;
    let output = cli(&pass_mock, &["--json"], &ticket_triple("5555")).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    pass_mock.shutdown().await;

    for (staff, position, managed) in [
        ("7777", 1, false),
        ("5555", 1, true),
        ("2222", 0, false),
        ("5555", 11, false),
    ] {
        let mock = mock(script_channels(
            permissions(),
            (1 << 15) | (1 << 18),
            position,
            managed,
            vec![channel(), category_channel()],
        ))
        .await;
        let output = cli(&mock, &["--json"], &ticket_triple(staff)).await;
        assert_eq!(
            output.status.code(),
            Some(1),
            "{staff}/{position}/{managed}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            report["checks"].as_array().unwrap().iter().any(|check| check["check"]
                == format!("role {staff}")
                && check["status"] == "FAIL"),
            "{staff}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        mock.shutdown().await;
    }

    let mismatch_mock = mock(script_channels(
        permissions(),
        (1 << 15) | (1 << 18),
        1,
        false,
        vec![channel(), category_channel_as_text()],
    ))
    .await;
    let output = cli(&mismatch_mock, &["--json"], &ticket_triple("5555")).await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["check"] == format!("channel {CATEGORY}") && check["status"] == "FAIL"));
    mismatch_mock.shutdown().await;

    let partial_mock = mock(script(
        permissions(),
        (1 << 15) | (1 << 18),
        1,
        false,
        channel(),
    ))
    .await;
    let output = cli(
        &partial_mock,
        &["--json"],
        &[("DISCORD_TICKET_STAFF_ROLE_ID", "5555")],
    )
    .await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|check| check["check"] == "ticket configuration" && check["status"] == "FAIL"));
    partial_mock.shutdown().await;
}

/// Strict-parser self-role IDs (17-20 digit snowflakes). Small fixture IDs
/// like 5555/6666 fail `parse_self_role_panels`, so these carry the catalogue
/// while the shared CHANNEL/TARGET_ROLE fixtures keep the other suites intact.
const SELF_ROLE_CHANNEL: u64 = 10_000_000_000_000_007;
const SELF_ROLE_MESSAGE: u64 = 10_000_000_000_000_008;
const SELF_ROLE_ROLE: u64 = 10_000_000_000_000_004;

fn self_role_channel() -> Value {
    json!({"id": SELF_ROLE_CHANNEL.to_string(), "guild_id": GUILD.to_string(), "name": TOKEN, "type": 0, "permission_overwrites": []})
}

fn self_role_panels() -> String {
    json!([{
        "id": "games", "channelId": SELF_ROLE_CHANNEL.to_string(),
        "messageId": SELF_ROLE_MESSAGE.to_string(), "mode": "button",
        "options": [{
            "key": "chess", "label": "Chess",
            "roleId": SELF_ROLE_ROLE.to_string(), "permissions": "0",
        }],
    }])
    .to_string()
}

fn self_role_script(target_position: u64, managed: bool) -> Vec<ScriptedResponse> {
    let bodies = vec![
        user(),
        json!({"id": BOT.to_string(), "name": TOKEN, "description": "", "bot_public": true,
            "bot_require_code_grant": false, "verify_key": "fixture", "flags": 1 << 15}),
        gateway(998),
        json!({"user": user(), "roles": [BOT_ROLE.to_string()], "deaf": false, "mute": false, "flags": 0}),
        json!([
            role(GUILD, Permissions::empty(), 0, false),
            role(BOT_ROLE, permissions(), 10, true),
            role(
                SELF_ROLE_ROLE,
                Permissions::empty(),
                target_position,
                managed
            )
        ]),
        json!([]),
        self_role_channel(),
    ];
    bodies
        .into_iter()
        .map(|body| ScriptedResponse::json(200, body))
        .collect()
}

#[tokio::test]
async fn self_role_catalogue_collects_roles_and_panel_channels() {
    let panels = self_role_panels();
    let mock = mock(self_role_script(11, false)).await;
    let output = cli(&mock, &["--json"], &[("TWO_SELF_ROLE_PANELS", &panels)]).await;
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .any(
            |check| check["check"] == format!("role {SELF_ROLE_ROLE}") && check["status"] == "FAIL"
        ));
    mock.shutdown().await;
}

#[tokio::test]
async fn self_role_catalogue_rejects_boot_refused_bounds_before_rest() {
    let reaction_many = (0..21)
        .map(|i| {
            json!({
                "key": format!("k{i:02}"), "label": "Chess",
                "roleId": format!("10000000000000{:04}", 100 + i),
                "permissions": "0", "emoji": format!("e{i:02}"),
            })
        })
        .collect::<Vec<_>>();
    let too_many = json!([{
        "id": "react", "channelId": SELF_ROLE_CHANNEL.to_string(),
        "messageId": SELF_ROLE_MESSAGE.to_string(), "mode": "reaction",
        "options": reaction_many,
    }])
    .to_string();
    let oversized_id = json!([{
        "id": "p".repeat(60), "channelId": SELF_ROLE_CHANNEL.to_string(),
        "messageId": SELF_ROLE_MESSAGE.to_string(), "mode": "button",
        "options": [{
            "key": "k".repeat(26), "label": "Chess",
            "roleId": SELF_ROLE_ROLE.to_string(), "permissions": "0",
        }],
    }])
    .to_string();
    let oversized_label = json!([{
        "id": "games", "channelId": SELF_ROLE_CHANNEL.to_string(),
        "messageId": SELF_ROLE_MESSAGE.to_string(), "mode": "button",
        "options": [{
            "key": "chess", "label": "a".repeat(81),
            "roleId": SELF_ROLE_ROLE.to_string(), "permissions": "0",
        }],
    }])
    .to_string();
    for raw in [too_many, oversized_id, oversized_label] {
        let probe = mock(vec![]).await;
        let output = cli(&probe, &["--json"], &[("TWO_SELF_ROLE_PANELS", &raw)]).await;
        assert_eq!(
            output.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(probe.requests().is_empty());
        probe.shutdown().await;
    }
}

#[tokio::test]
async fn legacy_requires_an_explicit_reward_export_but_session_does_not() {
    for (args, expected) in [
        (vec!["--json"], 1),
        (vec!["--json", "--level-role-ids", ""], 0),
    ] {
        let mock = mock(script(permissions(), 1 << 15, 1, false, channel())).await;
        let output = cli(&mock, &args, &[("TWO_ONBOARDING_MODE", "legacy")]).await;
        assert_eq!(output.status.code(), Some(expected));
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn wrong_guild_wrong_type_embed_and_manage_message_denials_fail() {
    for variant in ["guild", "type", "embed", "manage"] {
        let mut body = channel();
        match variant {
            "guild" => body["guild_id"] = json!("9999"),
            "type" => body["type"] = json!(4),
            "embed" => {
                body["permission_overwrites"] = json!([{"id": GUILD.to_string(), "type": 0, "allow": "0", "deny": Permissions::EMBED_LINKS.bits().to_string()}])
            }
            "manage" => {
                body["permission_overwrites"] = json!([{"id": BOT.to_string(), "type": 1, "allow": "0", "deny": Permissions::MANAGE_MESSAGES.bits().to_string()}])
            }
            _ => unreachable!(),
        }
        let mock = mock(script(permissions(), (1 << 15) | (1 << 18), 1, false, body)).await;
        let output = cli(&mock, &["--json"], &[("TWO_AUTOMOD", "1")]).await;
        assert_eq!(output.status.code(), Some(1), "{variant}");
        mock.shutdown().await;
    }
}

fn guild_channel(id: u64, kind: u8, deny: Permissions) -> Value {
    json!({"id": id.to_string(), "guild_id": GUILD.to_string(), "name": TOKEN, "type": kind,
        "permission_overwrites": [{"id": BOT.to_string(), "type": 1, "allow": "0",
            "deny": deny.bits().to_string()}]})
}

#[tokio::test]
async fn automod_needs_message_history_where_it_can_delete() {
    let base = permissions() | Permissions::READ_MESSAGE_HISTORY | Permissions::CONNECT;
    let (none, history) = (Permissions::empty(), Permissions::READ_MESSAGE_HISTORY);
    let healthy = vec![
        channel(),
        guild_channel(7001, 0, none),
        guild_channel(7002, 2, none),
        guild_channel(7003, 4, history),
        guild_channel(7004, 0, history),
        guild_channel(7005, 0, history | Permissions::VIEW_CHANNEL),
        guild_channel(7006, 0, history | Permissions::MANAGE_MESSAGES),
    ];
    let broken = vec![
        guild_channel(7011, 0, history),
        guild_channel(7012, 2, Permissions::CONNECT),
        guild_channel(7013, 13, history | Permissions::CONNECT),
    ];
    let missing = [
        ("automod channel 7011", "READ_MESSAGE_HISTORY"),
        ("automod channel 7012", "CONNECT"),
        ("automod channel 7013", "READ_MESSAGE_HISTORY and CONNECT"),
    ];
    for (channels, checked, missing) in [
        (healthy.clone(), 3, &missing[..0]),
        ([healthy, broken].concat(), 6, &missing[..]),
    ] {
        let configured = vec![channel(), guild_channel(7004, 0, history)];
        let mut replies = script_channels(base, (1 << 15) | (1 << 18), 1, false, configured);
        replies.push(ScriptedResponse::json(200, json!(channels)));
        let mock = mock(replies).await;
        let automod = [
            ("TWO_AUTOMOD", "1"),
            ("TWO_AUTOMOD_EXEMPT_CHANNEL_IDS", "7004"),
        ];
        let output = cli(&mock, &["--json"], &automod).await;
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let checks = report["checks"].as_array().unwrap();
        let text = |check: &Value, key: &str| check[key].as_str().unwrap().to_owned();
        let failed: Vec<_> = checks
            .iter()
            .filter(|check| check["status"] == "FAIL")
            .map(|check| (text(check, "check"), text(check, "detail")))
            .collect();
        let expected = missing.iter().map(|(channel, names)| {
            let detail = format!("automod deletes nothing here without {names}");
            ((*channel).to_owned(), detail)
        });
        assert_eq!(failed, expected.collect::<Vec<_>>());
        assert_eq!(output.status.code(), Some(i32::from(!missing.is_empty())));
        let summary = format!(
            "message history checked in {checked} channels where the bot can delete messages"
        );
        assert!(checks
            .iter()
            .any(|check| check["check"] == "automod channels" && check["detail"] == *summary));
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn rejected_token_stops_and_does_not_echo_response_or_try_a_fallback() {
    let mock = mock(vec![ScriptedResponse::json(
        401,
        json!({"message": TOKEN, "code": 0}),
    )])
    .await;
    let output = cli(
        &mock,
        &["--json"],
        &[("DISCORD_BOT_TOKEN", "unused-fixture-token")],
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("HTTP 401"));
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
}

#[tokio::test]
async fn denied_application_and_channel_reads_are_failures_not_successful_skips() {
    for (index, status) in [(1, 403), (6, 404)] {
        let mut responses = script(permissions(), 1 << 15, 1, false, channel());
        responses[index] = ScriptedResponse::json(status, json!({"message": TOKEN, "code": 0}));
        let mock = mock(responses).await;
        let output = cli(&mock, &["--json"], &[]).await;
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(mock.requests().len(), index + 1);
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn present_empty_primary_never_selects_the_alias() {
    let mock = mock(vec![]).await;
    let output = cli(
        &mock,
        &["--json"],
        &[
            ("DISCORD_TOKEN", ""),
            ("DISCORD_BOT_TOKEN", "usable-fixture-token"),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ready"], false);
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

#[tokio::test]
async fn invalid_configuration_and_nonloopback_seams_fail_before_rest() {
    for vars in [
        vec![("DISCORD_TOKEN", "")],
        vec![("GUILD_ID", "0")],
        vec![("DISCORD_STAFF_ALERT_CHANNEL_ID", "secret-not-an-id")],
        vec![("TWO_SELF_ROLE_PANELS", "not-json")],
        vec![("DISCORD_PREFLIGHT_API_BASE", "https://example.com")],
        vec![("DISCORD_PREFLIGHT_API_BASE", "http://192.0.2.1:80")],
    ] {
        let mock = mock(vec![]).await;
        let output = cli(&mock, &["--json"], &vars).await;
        assert_eq!(output.status.code(), Some(2));
        assert!(mock.requests().is_empty());
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn live_checks_without_admission_authority_refuse_before_rest() {
    let mock = mock(vec![]).await;
    let output = cli(&mock, &["--json"], &[("DISCORD_PREFLIGHT_API_BASE", "")]).await;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stdout).contains("TWO_DATABASE_URL"));
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

#[tokio::test]
async fn help_and_invalid_arguments_need_no_credentials_or_network() {
    let mock = mock(vec![]).await;
    let output = cli(&mock, &["--help"], &[("DISCORD_TOKEN", "")]).await;
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("two-bot preflight"));
    let output = cli(&mock, &["--unknown", "--json"], &[]).await;
    assert_eq!(output.status.code(), Some(2));
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

#[tokio::test]
async fn intent_preflight_refuses_a_mismatched_live_application() {
    use two_bot_core::backup::guild_config::LIVE_GUILD_ID;
    let api = mock(script(permissions(), 1 << 15, 1, false, channel())).await;
    let output = cli(
        &api,
        &["--json"],
        &[
            ("GUILD_ID", LIVE_GUILD_ID),
            ("TWO_DISCORD_INTENT_PREFLIGHT", "1"),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("live application identity or flags unavailable"));
    assert_eq!(api.requests().len(), 2);
    assert_eq!(api.requests()[1].path, "/api/v10/applications/@me");
    api.shutdown().await;
}
