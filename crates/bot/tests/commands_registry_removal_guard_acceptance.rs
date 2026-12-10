//! Acceptance: a mutating CLI registry replacement must refuse to silently
//! remove remote commands that are in neither the complete known builtin
//! namespace nor the desired set. Loopback fixtures only; no real Discord,
//! database, or gateway. Environment inheritance is disabled, mirroring the
//! existing `commands_cli` binary tests.
//!
//! Contract summary (the implementation must satisfy this file unchanged):
//! - `commands publish --apply` refuses (exit 1, exactly one GET, zero PUT)
//!   when the registry snapshot it just read contains an unrecognized
//!   `type/name` identity absent from the desired set.
//! - `--json` (the opt-in agent mode used by sibling CLIs) prints one JSON
//!   document on stdout: `ok`, `current_hash`, `desired_hash` (64-hex),
//!   `removals` entries `{id, type, name, removal_class}` with
//!   `removal_class` of `known_builtin` or `unrecognized`, and on refusal an
//!   `error` object `{code: "unrecognized_command_removal", next_action}`.
//! - `diff` and publish-without-`--apply` stay read-only (exit 0 on drift)
//!   and name unrecognized removals as unrecognized in both output modes.
//! - Known-but-currently-desired-out builtins (feature-gated off, including
//!   the voice set) are still removable by an ordinary `--apply`.
//! - Failed/malformed reads never become an empty registry or a PUT, and
//!   error output never echoes the token or a remote error body.
//! - There is no allow-delete / force bypass flag.

use std::{
    collections::{BTreeSet, VecDeque},
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
};
use two_bot_core::commands::core_commands;
use two_bot_core::feature_commands::{
    announcement_commands, automation_commands, scorecard_attendance_command,
};
use two_bot_core::moderation::moderation_commands;
use two_bot_core::voice_rooms::voice_commands;
use two_bot_discord::publish_commands;

const APP_ID: u64 = 1111;
const GUILD_ID: u64 = 2222;
const TOKEN: &str = "removal-guard-synthetic-token";
const UNRECOGNIZED: &str = "zz-unrecognized-custom";
const REMOTE_ERROR_SENTINEL: &str = "REMOTE-ERROR-BODY-SENTINEL-must-not-leak";

/// One scripted loopback response, served in order; requests past the end
/// of the script get the mock's default response.
struct ScriptedResponse {
    status: u16,
    body: Vec<u8>,
}

impl ScriptedResponse {
    fn status(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
        }
    }

    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: serde_json::to_vec(&body).expect("serialize fixture"),
        }
    }
}

#[derive(Debug, Clone)]
struct RestRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// Minimal loopback REST double: records every request and answers from the
/// script. Self-contained so this file needs no shared-helper module.
struct MockRest {
    origin: String,
    recorded: Arc<Mutex<Vec<RestRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockRest {
    async fn start(script: Vec<ScriptedResponse>, default: ScriptedResponse) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let origin = format!("http://{}", listener.local_addr().expect("mock addr"));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(script)));
        let default = Arc::new(default);
        let handle = {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let recorded = Arc::clone(&recorded);
                    let queue = Arc::clone(&queue);
                    let default = Arc::clone(&default);
                    tokio::spawn(async move {
                        let mut buf: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 8192];
                        // Read until the header block is complete.
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                            match socket.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        };
                        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                        let mut lines = headers.split("\r\n");
                        let request_line = lines.next().unwrap_or_default();
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_owned();
                        let path = parts.next().unwrap_or_default().to_owned();
                        let content_length = lines
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        while buf.len() < header_end + content_length {
                            match socket.read(&mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body = buf[header_end..].to_vec();
                        recorded
                            .lock()
                            .expect("recorded")
                            .push(RestRequest { method, path, body });
                        let (status, response_body) = {
                            let next = queue.lock().expect("queue").pop_front();
                            match next {
                                Some(scripted) => (scripted.status, scripted.body),
                                None => (default.status, default.body.clone()),
                            }
                        };
                        let reason = match status {
                            200 => "OK",
                            403 => "Forbidden",
                            _ => "Status",
                        };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            response_body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.write_all(&response_body).await;
                        let _ = socket.shutdown().await;
                    });
                }
            })
        };
        Self {
            origin,
            recorded,
            handle,
        }
    }

    fn origin(&self) -> String {
        self.origin.clone()
    }

    fn requests(&self) -> Vec<RestRequest> {
        self.recorded.lock().expect("recorded").clone()
    }

    async fn shutdown(self) {
        self.handle.abort();
    }
}

fn bot(mock: &MockRest) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_two-bot"));
    command
        .env_clear()
        .env("DISCORD_API_BASE", mock.origin())
        .env("LISTEN_ADDR", "127.0.0.1:0")
        .env("DISCORD_TOKEN", TOKEN)
        .env("GUILD_ID", GUILD_ID.to_string())
        .env("DISCORD_APPLICATION_ID", APP_ID.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn run(mut command: Command) -> Output {
    let child = command.spawn().expect("start two-bot test binary");
    tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("two-bot must terminate; timeout kills the child")
        .expect("collect binary output")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("UTF-8 stdout")
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        stdout(output),
        String::from_utf8(output.stderr.clone()).expect("UTF-8 stderr")
    )
}

fn stdout_json(output: &Output) -> Value {
    let text = stdout(output);
    serde_json::from_str(text.trim())
        .unwrap_or_else(|error| panic!("--json stdout must be one JSON document ({error}): {text}"))
}

fn compiled_registry() -> Value {
    serde_json::to_value(publish_commands(&core_commands())).unwrap()
}

/// The complete known builtin slash namespace across every compiled catalog,
/// independent of feature gates. Derived from the same authoritative
/// definition sources the router publishes from, never a hand-written list.
fn complete_builtin_names() -> BTreeSet<String> {
    let scorecard = [scorecard_attendance_command()];
    core_commands()
        .iter()
        .chain(scorecard.iter())
        .chain(automation_commands().iter())
        .chain(announcement_commands().iter())
        .chain(moderation_commands().iter())
        .chain(voice_commands().iter())
        .map(|def| def.name.clone())
        .collect()
}

fn assert_unrecognized_fixture_is_really_unknown() {
    assert!(
        !complete_builtin_names().contains(UNRECOGNIZED),
        "fixture name must stay outside every builtin catalog"
    );
}

/// A known builtin that the default (all feature gates off) desired set does
/// not contain: removing it is the intentional-disable case.
fn known_disabled_name() -> String {
    let core: BTreeSet<String> = core_commands().iter().map(|d| d.name.clone()).collect();
    automation_commands()
        .iter()
        .map(|d| d.name.clone())
        .find(|name| !core.contains(name))
        .expect("an automation builtin outside the core set")
}

fn remote_command(id: u32, kind: u64, name: &str) -> Value {
    json!({
        "id": (8000 + id).to_string(),
        "type": kind,
        "name": name,
        "description": if kind == 1 { "Out-of-band command." } else { "" },
        "default_member_permissions": null,
        "version": "1",
    })
}

/// Simulate server-assigned metadata, defaults and reversed command ordering
/// (same normalization the baseline `commands_cli` tests rely on).
fn matching_registry() -> Value {
    let mut wire = compiled_registry();
    let commands = wire.as_array_mut().unwrap();
    for (index, command) in commands.iter_mut().enumerate() {
        let gated = command
            .get("default_member_permissions")
            .is_some_and(|value| !value.is_null());
        let object = command.as_object_mut().unwrap();
        object.insert("id".into(), json!((8000 + index).to_string()));
        object.insert("application_id".into(), json!(APP_ID.to_string()));
        object.insert("guild_id".into(), json!(GUILD_ID.to_string()));
        object.insert("version".into(), json!("9876"));
        object.insert("nsfw".into(), json!(false));
        if !gated {
            object.insert("default_member_permissions".into(), Value::Null);
        }
        object.insert("name_localizations".into(), json!({}));
        object.insert("description_localizations".into(), json!({}));
        object.entry("options").or_insert(json!([]));
        for option in command["options"].as_array_mut().unwrap() {
            let object = option.as_object_mut().unwrap();
            object.entry("required").or_insert(json!(false));
            object.insert("autocomplete".into(), json!(false));
            object.entry("choices").or_insert(json!([]));
            object.insert("name_localizations".into(), json!({}));
            object.insert("description_localizations".into(), json!({}));
        }
    }
    commands.reverse();
    wire
}

fn assert_all_gets(requests: &[RestRequest], expected: usize) {
    assert_eq!(requests.len(), expected, "request count: {requests:?}");
    for request in requests {
        assert_eq!(
            request.method, "GET",
            "no PUT may be sent, saw {} {}",
            request.method, request.path
        );
    }
}

#[tokio::test]
async fn apply_refuses_unrecognized_removal_with_zero_put() {
    assert_unrecognized_fixture_is_really_unknown();
    let mock = MockRest::start(
        vec![ScriptedResponse::json(
            200,
            json!([remote_command(1, 1, UNRECOGNIZED)]),
        )],
        ScriptedResponse::status(403),
    )
    .await;
    let mut command = bot(&mock);
    command.args(["commands", "publish", "--apply"]);
    let output = run(command).await;
    assert_eq!(output.status.code(), Some(1), "{}", combined(&output));
    let rendered = combined(&output);
    assert!(
        rendered.to_lowercase().contains("unrecognized"),
        "the refusal must name the cause: {rendered}"
    );
    assert!(
        rendered.contains(&format!("1/{UNRECOGNIZED}")),
        "the refusal must name the type/name identity: {rendered}"
    );
    assert!(!rendered.contains("Published full guild registry."));
    assert!(!rendered.contains(TOKEN));
    // One read of the snapshot the diff was computed from; no second,
    // disconnected preflight read and no PUT.
    assert_all_gets(&mock.requests(), 1);
    mock.shutdown().await;
}

#[tokio::test]
async fn failed_and_malformed_get_never_put_and_stay_redacted_in_json() {
    for response in [
        ScriptedResponse::json(
            403,
            json!({"message": REMOTE_ERROR_SENTINEL, "code": 50001}),
        ),
        ScriptedResponse {
            body: format!("broken JSON {REMOTE_ERROR_SENTINEL}").into_bytes(),
            ..ScriptedResponse::status(200)
        },
    ] {
        let mock = MockRest::start(vec![response], ScriptedResponse::status(403)).await;
        let mut command = bot(&mock);
        command.args(["commands", "publish", "--apply", "--json"]);
        let output = run(command).await;
        assert_eq!(output.status.code(), Some(1), "{}", combined(&output));
        let rendered = combined(&output);
        assert!(
            !rendered.contains(REMOTE_ERROR_SENTINEL),
            "leaked: {rendered}"
        );
        assert!(!rendered.contains(TOKEN), "leaked: {rendered}");
        assert!(!rendered.contains("Published full guild registry."));
        let value = stdout_json(&output);
        assert_eq!(value["ok"], json!(false), "{value}");
        let code = value["error"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("error.code must be a string in {value}"));
        assert!(!code.is_empty(), "a stable error code is required: {value}");
        assert_ne!(
            code, "unrecognized_command_removal",
            "an unreadable registry is not a classified removal: {value}"
        );
        let next_action = value["error"]["next_action"]
            .as_str()
            .unwrap_or_else(|| panic!("error.next_action must be a string in {value}"));
        assert!(!next_action.trim().is_empty(), "{value}");
        assert_all_gets(&mock.requests(), 1);
        mock.shutdown().await;
    }
}

// ---- Controls: behavior the baseline already has and the guard must keep. ----

#[tokio::test]
async fn control_known_disabled_builtin_removal_still_publishes() {
    let known = known_disabled_name();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!([remote_command(10, 1, &known)])),
            ScriptedResponse::json(200, matching_registry()),
        ],
        ScriptedResponse::status(403),
    )
    .await;
    let mut command = bot(&mock);
    command.args(["commands", "publish", "--apply"]);
    let output = run(command).await;
    assert!(output.status.success(), "{}", combined(&output));
    assert!(stdout(&output).contains("Published full guild registry."));
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "PUT");
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body, compiled_registry());
    mock.shutdown().await;
}

#[tokio::test]
async fn control_no_allow_delete_bypass_flag_exists() {
    for flag in ["--allow-delete", "--allow-unrecognized-removal", "--force"] {
        let mock = MockRest::start(vec![], ScriptedResponse::status(403)).await;
        let mut command = bot(&mock);
        command.args(["commands", "publish", "--apply", flag]);
        let output = run(command).await;
        assert_eq!(
            output.status.code(),
            Some(2),
            "{flag} must stay an unknown option: {}",
            combined(&output)
        );
        assert!(
            mock.requests().is_empty(),
            "{flag}: a rejected bypass flag must precede any REST"
        );
        mock.shutdown().await;
    }
}

#[tokio::test]
async fn control_live_guild_json_refusal_precedes_rest() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!([]))).await;
    let mut command = bot(&mock);
    command
        .env("GUILD_ID", two_bot_cutover::LIVE_GUILD_ID)
        .args(["commands", "publish", "--apply", "--json"]);
    let output = run(command).await;
    assert!(
        !output.status.success(),
        "the live guild must be refused: {}",
        combined(&output)
    );
    assert!(
        mock.requests().is_empty(),
        "the live-guild fence must precede token/REST use even in JSON mode"
    );
    mock.shutdown().await;
}
