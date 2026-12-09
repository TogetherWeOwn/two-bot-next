#![cfg(feature = "db")]

//! Protected acceptance: inspect a saved response without running it.
//!
//! Boundary contract: `/command-inspect name:<name>` defaults to `summary`;
//! `view:template` and `view:preview` are separate private responses. Optional
//! `arguments` is a UTF-16-bounded (500-unit) sample of ordinary invocation
//! arguments. The five-variable language renders the sample as the preview
//! `{args}` input, dry-run only: slash and prefix runs substitute solely
//! captured invocation text, and no path rescans substituted output.
//!
//! Visible view headings are `Summary /name`, `Saved template /name`, and
//! `Preview /name`. The body is plain, markdown-escaped untrusted text; headings
//! and correction examples are trusted UI. A full view that cannot fit with its
//! heading must explicitly refuse or mark truncation, never silently clip.
//!
//! These call the actual Twilight interaction -> CustomCommandRuntime -> router
//! -> ActionExecutor boundary. Only Discord HTTP is doubled, on loopback. The
//! concrete runtime accepts PgPool, not a store trait, so real disposable-store
//! fixtures replace a fake lookup; full-row snapshots catch writes and timestamp
//! changes. No source changes, skip, new renderer, or test-only runtime adapter.

use crate::common;

use std::sync::Arc;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use twilight_model::{application::interaction::Interaction, channel::Message, id::Id};
use two_bot_core::{
    custom_command_store as store,
    custom_commands::{AutomationMessageAcceptance, StoredCommand},
    InteractionRouter, RouterGates,
};
use two_bot_discord::{
    custom_commands::{CustomCommandError, CustomCommandRuntime, TextCommandOutcome},
    ActionExecutor,
};
use two_bot_testsupport::TestDatabase;

#[path = "support/custom_command_trigger_eligibility.rs"]
mod trigger_eligibility;

const MANAGEMENT: &str = "command-inspect";
const TOKEN: &str = "inspect-acceptance-fixture";

#[path = "support/custom_command_draft_acceptance.rs"]
mod draft_acceptance;

fn gates(enabled: bool) -> RouterGates {
    RouterGates {
        configured_guild: Some(2222),
        automations: enabled,
        moderation: false,
        voice: false,
        voice_assistant: false,
        scorecard: false,
        announcements: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

fn runtime(pool: sqlx::PgPool, mock: &MockRest, enabled: bool) -> CustomCommandRuntime {
    let mut router = InteractionRouter::new(gates(enabled));
    CustomCommandRuntime::register(&mut router);
    CustomCommandRuntime::new(
        pool,
        Arc::new(router),
        ActionExecutor::with_proxy(TOKEN.to_owned(), Some(mock.origin()))
            .expect("loopback executor"),
        1111,
    )
}

fn interaction(id: u64, permissions: u64, options: Vec<Value>) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "token": TOKEN, "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "2222", "channel": {"id": "4444", "type": 0, "name": "commands"},
        "authorizing_integration_owners": {"0": "2222"}, "entitlements": [],
        "member": {
            "permissions": permissions.to_string(), "roles": [], "joined_at": null,
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null}
        },
        "data": {"id": "5555", "name": MANAGEMENT, "type": 1, "options": options}
    }))
    .expect("valid Twilight fixture")
}

fn option(name: &str, value: &str) -> Value {
    json!({"name": name, "type": 3, "value": value})
}

fn inspect(id: u64, name: &str, view: Option<&str>, arguments: Option<&str>) -> Interaction {
    let mut options = vec![option("name", name)];
    if let Some(view) = view {
        options.push(option("view", view));
    }
    if let Some(arguments) = arguments {
        options.push(option("arguments", arguments));
    }
    interaction(id, 32, options)
}

fn prefix(id: u64) -> Message {
    serde_json::from_value(json!({
        "id": id.to_string(), "guild_id": "2222", "channel_id": "4444", "type": 0,
        "author": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null},
        "content": "!faq one two", "timestamp": "2026-10-23T00:00:00.000000+00:00",
        "edited_timestamp": null, "tts": false, "mention_everyone": false,
        "mentions": [], "mention_roles": [], "attachments": [], "embeds": [], "pinned": false
    }))
    .expect("valid prefix fixture")
}

async fn discord() -> MockRest {
    MockRest::with_responder(|request| match request.method.as_str() {
        "POST" if request.path.ends_with("/callback") => ScriptedResponse::status(204),
        "PATCH" if request.path.ends_with("/messages/@original") => {
            ScriptedResponse::json(200, json!({"id": "9000"}))
        }
        "POST" if request.path.ends_with("/channels/4444/messages") => {
            ScriptedResponse::json(200, json!({"id": "9001"}))
        }
        _ => ScriptedResponse::status(403),
    })
    .await
}

struct Observed {
    result: Result<bool, CustomCommandError>,
    requests: Vec<RestRequest>,
    id: u64,
}

async fn observe(
    runtime: &CustomCommandRuntime,
    mock: &MockRest,
    input: &Interaction,
    server: Option<&str>,
) -> Observed {
    let start = mock.requests().len();
    let result = runtime.handle_interaction(input, server).await;
    Observed {
        result,
        requests: mock.requests()[start..].to_vec(),
        id: input.id.get(),
    }
}

fn no_mentions(body: &Value) {
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    for key in ["users", "roles"] {
        assert!(
            body["allowed_mentions"][key].is_null() || body["allowed_mentions"][key] == json!([]),
            "no explicit mention allowlist: {body}"
        );
    }
    assert_ne!(body["allowed_mentions"]["replied_user"], true);
}

fn private_content(observed: &Observed) -> String {
    assert!(
        matches!(observed.result, Ok(true)),
        "management dispatch must own /{MANAGEMENT}: {:?}",
        observed.result
    );
    let callback = format!("/interactions/{}/{TOKEN}/callback", observed.id);
    let edit = format!("/webhooks/1111/{TOKEN}/messages/@original");
    // A DM, follow-up, channel send, registry read/write or second callback is
    // not a private initial response. Check every request, not just the last.
    assert!(
        observed.requests.iter().all(|request| {
            (request.method == "POST" && request.path.ends_with(&callback))
                || (request.method == "PATCH" && request.path.ends_with(&edit))
        }),
        "unexpected execution/registration traffic: {:?}",
        observed.requests
    );
    let callbacks: Vec<_> = observed
        .requests
        .iter()
        .filter(|request| request.method == "POST")
        .collect();
    assert_eq!(callbacks.len(), 1, "one private acknowledgement");
    let response: Value = serde_json::from_slice(&callbacks[0].body).expect("callback JSON");
    assert_eq!(response["data"]["flags"].as_u64().unwrap_or(0) & 64, 64);
    no_mentions(&response["data"]);
    let body = if response["type"] == 5 {
        assert_eq!(observed.requests.len(), 2, "one defer and one completion");
        let completion = observed
            .requests
            .iter()
            .find(|request| request.method == "PATCH")
            .expect("deferred response must complete");
        let body: Value = serde_json::from_slice(&completion.body).expect("completion JSON");
        no_mentions(&body);
        body
    } else {
        assert_eq!(response["type"], 4);
        assert_eq!(observed.requests.len(), 1);
        response["data"].clone()
    };
    assert!(body["embeds"].is_null() || body["embeds"] == json!([]));
    assert!(body["attachments"].is_null() || body["attachments"] == json!([]));
    let content = body["content"].as_str().expect("content-only private view");
    assert!(!content.is_empty());
    assert!(
        content.encode_utf16().count() <= 2000,
        "Discord content limit"
    );
    content.to_owned()
}

fn view_body(content: &str, heading: &str) -> String {
    let (actual, body) = content.split_once('\n').expect("heading and separate body");
    assert_eq!(actual, heading, "trusted heading must not be template text");
    body.to_owned()
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create isolated migrated test DB")
}

async fn seed(pool: &sqlx::PgPool, guild: &str, name: &str, template: &str, enabled: bool) {
    store::put_command(
        pool,
        &StoredCommand {
            guild_id: guild.to_owned(),
            name: name.to_owned(),
            description: "Saved FAQ description".to_owned(),
            template: template.to_owned(),
            text_trigger: Some(format!("!{name}")),
            enabled,
        },
        "3333",
        "3333",
        "2026-10-01T00:00:00Z",
        "2026-10-02T00:00:00Z",
    )
    .await
    .expect("seed saved definition, including disabled/imported rows");
}

async fn definitions(pool: &sqlx::PgPool) -> Vec<Value> {
    sqlx::query_scalar("SELECT to_jsonb(c) FROM automation_commands c ORDER BY guild_id, name")
        .fetch_all(pool)
        .await
        .expect("snapshot ALL definition fields, including creator/timestamps")
}

async fn execution_facts(pool: &sqlx::PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(a) FROM automation_audit_log a WHERE action IN ('command.run', 'command.text_attempt') ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("read execution claims and results")
}

#[tokio::test]
async fn inspect_live_permission_and_automation_refusals_precede_lookup() {
    let pool = PgPoolOptions::new().connect_lazy_with(
        PgConnectOptions::new()
            .host("agent-testdb")
            .username("agent_test")
            .password(""),
    );
    pool.close().await;
    // A missed early gate sees a closed pool, never a real DB connection.
    for (enabled, permissions, expected) in [
        (true, 0, "Manage Server"),
        (true, 8, "Manage Server"),
        (false, 32, "Automations are disabled"),
    ] {
        let mock = discord().await;
        let runtime = runtime(pool.clone(), &mock, enabled);
        let observed = observe(
            &runtime,
            &mock,
            &interaction(
                100,
                permissions,
                vec![option("name", "faq"), option("view", "preview")],
            ),
            Some("TWO"),
        )
        .await;
        mock.shutdown().await;
        let content = private_content(&observed);
        assert!(
            content.contains(expected),
            "truthful early refusal: {content}"
        );
        assert!(!content.contains("temporarily unavailable"));
    }
}

#[tokio::test]
async fn inspect_foreign_guild_dm_and_wrong_application_are_unowned_and_silent() {
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new().host("agent-testdb"));
    pool.close().await;
    let mock = discord().await;
    let runtime = runtime(pool, &mock, true);
    for scope in ["guild", "dm", "application"] {
        let mut input = inspect(110, "faq", Some("preview"), None);
        match scope {
            "guild" => input.guild_id = Some(Id::new(7777)),
            "dm" => input.guild_id = None,
            "application" => input.application_id = Id::new(9999),
            _ => unreachable!(),
        }
        assert!(matches!(
            runtime.handle_interaction(&input, Some("TWO")).await,
            Ok(false)
        ));
    }
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

// Removing the draft-only view guard must not turn a saved-only view into a
// successful draft preview, even though both view names pass option parsing.
async fn draft_saved_only_view_refuses_without_sql_or_effects(view: &str) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind SQL-access tripwire");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_millis(100))
        .connect_lazy_with(
            PgConnectOptions::new()
                .host("127.0.0.1")
                .port(listener.local_addr().expect("tripwire address").port())
                .username("preview_fixture")
                .database("preview_fixture")
                .ssl_mode(sqlx::postgres::PgSslMode::Disable),
        );
    let mock = discord().await;
    let runtime = runtime(pool.clone(), &mock, true);
    let observed = observe(
        &runtime,
        &mock,
        &interaction(
            490,
            32,
            vec![option("draft", "Hello"), option("view", view)],
        ),
        Some("TWO"),
    )
    .await;
    let publication = runtime.published_commands();
    pool.close().await;
    mock.shutdown().await;
    let listener = listener.into_std().expect("nonblocking SQL tripwire");
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "draft {view} refusal attempted storage access"
    );
    assert!(publication.is_none(), "refusal never republishes commands");
    let content = private_content(&observed);
    assert_eq!(
        content,
        "Invalid draft view: only preview is available for unsaved text. Use /command-inspect draft:Hello view:preview",
        "draft {view} must reach the saved-only view refusal"
    );
    assert!(!content.contains("Draft preview"));
    for request in &observed.requests {
        let wire: Value = serde_json::from_slice(&request.body).expect("private response JSON");
        let data = if request.method == "POST" {
            &wire["data"]
        } else {
            &wire
        };
        assert!(
            data["components"].is_null() || data["components"] == json!([]),
            "refusal must not expose mutation controls"
        );
    }
}

#[tokio::test]
async fn draft_summary_view_refuses_without_sql_or_effects() {
    draft_saved_only_view_refuses_without_sql_or_effects("summary").await;
}

#[tokio::test]
async fn inspect_forged_names_views_and_arguments_refuse_before_any_lookup() {
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new().host("agent-testdb"));
    pool.close().await;
    let mock = discord().await;
    let runtime = runtime(pool, &mock, true);
    let mut cases: Vec<(&str, Vec<Value>)> = vec![
        ("name", vec![]),
        ("name", vec![json!({"name":"name", "type":4, "value":7})]),
        ("name", vec![option("name", "faq"), option("name", "other")]),
        (
            "view",
            vec![option("name", "faq"), option("view", "execute")],
        ),
        (
            "view",
            vec![
                option("name", "faq"),
                json!({"name":"view", "type":4, "value":1}),
            ],
        ),
        (
            "view",
            vec![
                option("name", "faq"),
                option("view", "preview"),
                option("view", "template"),
            ],
        ),
        (
            "arguments",
            vec![
                option("name", "faq"),
                option("view", "preview"),
                json!({"name":"arguments", "type":4, "value":7}),
            ],
        ),
        (
            "arguments",
            vec![
                option("name", "faq"),
                option("arguments", "one"),
                option("arguments", "two"),
            ],
        ),
        (
            "arguments",
            vec![
                option("name", "faq"),
                option("arguments", &"😀".repeat(251)),
            ],
        ),
        (
            "arguments",
            vec![option("name", "faq"), option("arguments", &"a".repeat(501))],
        ),
    ];
    for name in [
        "",
        " bad",
        "bad name",
        "f/aq",
        "@everyone",
        "../faq",
        "世界",
        "command-inspect",
    ] {
        cases.push(("name", vec![option("name", name)]));
    }
    cases.push(("name", vec![option("name", &"a".repeat(33))]));
    let mut observations = Vec::new();
    for (index, (field, options)) in cases.into_iter().enumerate() {
        let input = interaction(200 + index as u64, 32, options);
        observations.push((field, observe(&runtime, &mock, &input, Some("TWO")).await));
    }
    mock.shutdown().await;
    for (field, observed) in observations {
        let content = private_content(&observed);
        assert!(
            content.to_lowercase().contains(field),
            "identify invalid {field}: {content}"
        );
        assert!(
            content.contains("/command-inspect"),
            "usable correction example: {content}"
        );
        assert!(
            !content.contains("temporarily unavailable"),
            "validate before store access"
        );
        assert!(
            !content.contains("Preview /faq\n"),
            "never treat malformed input as a preview"
        );
    }
}

#[tokio::test]
async fn inspect_summary_template_and_preview_are_separate_read_only_views() {
    let db = database().await;
    seed(
        db.pool(),
        "2222",
        "faq",
        "Hi {user} ({username}) in {server} {channel}",
        true,
    )
    .await;
    seed(
        db.pool(),
        "7777",
        "faq",
        "FOREIGN TEMPLATE MUST NEVER LEAK",
        true,
    )
    .await;
    let before = definitions(db.pool()).await;
    let mock = discord().await;
    let runtime = runtime(db.pool().clone(), &mock, true);
    let mut observations = Vec::new();
    for (id, view) in [
        (300, None),
        (301, Some("summary")),
        (302, Some("template")),
        (303, Some("preview")),
    ] {
        observations.push(
            observe(
                &runtime,
                &mock,
                &inspect(id, "FAQ", view, None),
                Some("TWO"),
            )
            .await,
        );
    }
    let after = definitions(db.pool()).await;
    let facts = execution_facts(db.pool()).await;
    let publication = runtime.published_commands();
    mock.shutdown().await;
    db.close()
        .await
        .expect("fixture teardown before assertions");
    assert_eq!(
        after, before,
        "no definition, state, creator or timestamp mutation"
    );
    assert!(
        facts.is_empty(),
        "no command.run or durable text attempt: {facts:?}"
    );
    assert!(
        publication.is_none(),
        "inspection never republishes the registry"
    );
    let content: Vec<_> = observations.iter().map(private_content).collect();
    assert_eq!(content[0], content[1], "summary is the default");
    let summary = view_body(&content[0], "Summary /faq");
    assert!(summary.contains("Saved FAQ description"));
    assert!(summary.to_lowercase().contains("enabled"));
    assert!(summary.contains("!faq"));
    assert!(summary.contains("/command-inspect name:faq view:template"));
    assert!(summary.contains("/command-inspect name:faq view:preview"));
    assert!(
        summary.contains("/command name:faq template:"),
        "usable correction example"
    );
    assert!(
        !summary.contains("Hi {user}"),
        "summary does not bundle a template body"
    );
    assert_eq!(
        view_body(&content[2], "Saved template /faq"),
        "Hi {user} ({username}) in {server} {channel}"
    );
    assert_eq!(
        view_body(&content[3], "Preview /faq"),
        "Hi <@3333> (tester) in TWO <#4444>"
    );
    assert!(content
        .iter()
        .all(|value| !value.contains("FOREIGN TEMPLATE")));
}

#[tokio::test]
async fn inspect_missing_other_guild_only_and_deleted_definitions_are_truthful_misses() {
    let db = database().await;
    seed(db.pool(), "7777", "faq", "FOREIGN SECRET FIXTURE", true).await;
    let mock = discord().await;
    let runtime = runtime(db.pool().clone(), &mock, true);
    let mut observations = Vec::new();
    for (id, name) in [(340, "missing"), (341, "faq")] {
        observations.push(
            observe(
                &runtime,
                &mock,
                &inspect(id, name, Some("preview"), None),
                Some("TWO"),
            )
            .await,
        );
    }
    seed(
        db.pool(),
        "2222",
        "faq",
        "OLD DEFINITION MUST NOT BE CACHED",
        true,
    )
    .await;
    let exists = observe(
        &runtime,
        &mock,
        &inspect(342, "faq", Some("preview"), None),
        Some("TWO"),
    )
    .await;
    store::delete_command(db.pool(), "2222", "faq")
        .await
        .expect("fixture deletion");
    let before = definitions(db.pool()).await;
    observations.push(
        observe(
            &runtime,
            &mock,
            &inspect(343, "faq", Some("template"), None),
            Some("TWO"),
        )
        .await,
    );
    let after = definitions(db.pool()).await;
    let facts = execution_facts(db.pool()).await;
    mock.shutdown().await;
    db.close().await.expect("fixture teardown");
    assert_eq!(after, before);
    assert!(facts.is_empty());
    assert_eq!(
        view_body(&private_content(&exists), "Preview /faq"),
        "OLD DEFINITION MUST NOT BE CACHED"
    );
    for observed in observations {
        let content = private_content(&observed);
        let lower = content.to_lowercase();
        assert!(
            lower.contains("not found") || lower.contains("no command"),
            "truthful miss: {content}"
        );
        assert!(
            content.contains("/command-list"),
            "discover/correct the saved name"
        );
        assert!(!content.contains("FOREIGN") && !content.contains("OLD DEFINITION"));
        assert!(!content.contains("temporarily unavailable"));
    }
}

#[tokio::test]
async fn inspect_hostile_saved_member_and_argument_text_cannot_forge_trusted_ui() {
    let db = database().await;
    seed(
        db.pool(),
        "2222",
        "faq",
        "**FORGED** ``` @everyone <@&8888> [click](https://example.invalid) {username}",
        true,
    )
    .await;
    sqlx::query("UPDATE automation_commands SET description = '**FORGED** ``` @everyone' WHERE guild_id = '2222'")
        .execute(db.pool()).await.expect("fixture hostile description");
    let before = definitions(db.pool()).await;
    let mock = discord().await;
    let runtime = runtime(db.pool().clone(), &mock, true);
    let mut observations = Vec::new();
    for (index, view) in ["summary", "template", "preview"].into_iter().enumerate() {
        let mut input = inspect(
            390 + index as u64,
            "faq",
            Some(view),
            Some("**ARGUMENT** ``` @here <@9999> {user}"),
        );
        input.member.as_mut().unwrap().user.as_mut().unwrap().name = "**MEMBER** ```".to_owned();
        observations.push(observe(&runtime, &mock, &input, Some("TWO")).await);
    }
    let after = definitions(db.pool()).await;
    let facts = execution_facts(db.pool()).await;
    mock.shutdown().await;
    db.close().await.expect("fixture teardown");
    assert_eq!(after, before);
    assert!(facts.is_empty());
    let content: Vec<_> = observations.iter().map(private_content).collect();
    for value in &content {
        assert!(
            !value.contains("**FORGED**") && !value.contains("```"),
            "untrusted markdown escaped: {value}"
        );
        assert!(value.contains("\\*\\*FORGED\\*\\*"));
        assert!(!value.contains("[click](https://example.invalid)"));
        assert!(!value.contains("**ARGUMENT**"));
    }
    let preview = view_body(&content[2], "Preview /faq");
    assert!(preview.contains("\\*\\*MEMBER\\*\\* \\`\\`\\`"));
    assert!(
        preview.contains("@everyone"),
        "mention safety comes from explicit empty allowed_mentions"
    );
    assert!(preview.contains("<@&8888>"));
}

#[tokio::test]
async fn inspect_preview_does_not_spend_text_cooldown_or_claim_and_ordinary_prefix_still_runs() {
    let db = database().await;
    seed(db.pool(), "2222", "faq", "Hello {username}", true).await;
    let mock = discord().await;
    let runtime = runtime(db.pool().clone(), &mock, true);
    let clone = runtime.clone();
    let before = definitions(db.pool()).await;
    let first = observe(
        &runtime,
        &mock,
        &inspect(480, "faq", Some("preview"), Some("one two")),
        Some("TWO"),
    )
    .await;
    let second = observe(
        &clone,
        &mock,
        &inspect(481, "faq", Some("preview"), None),
        Some("TWO"),
    )
    .await;
    let preview_facts = execution_facts(db.pool()).await;
    let preview_definitions = definitions(db.pool()).await;
    let start = mock.requests().len();
    // No clock advance: a preview mistakenly admitted to the actor execution
    // window would turn this first real invocation into CoolingDown.
    let delivered = clone
        .handle_message(
            &prefix(482),
            AutomationMessageAcceptance::Unmatched,
            true,
            Some("TWO"),
        )
        .await;
    let replay = runtime
        .handle_message(
            &prefix(482),
            AutomationMessageAcceptance::Unmatched,
            true,
            Some("TWO"),
        )
        .await;
    let next = runtime
        .handle_message(
            &prefix(483),
            AutomationMessageAcceptance::Unmatched,
            true,
            Some("TWO"),
        )
        .await;
    let execution_requests = mock.requests()[start..].to_vec();
    let facts = execution_facts(db.pool()).await;
    mock.shutdown().await;
    db.close().await.expect("fixture teardown");
    assert_eq!(preview_definitions, before);
    assert!(
        preview_facts.is_empty(),
        "no run claim or result for either preview"
    );
    assert_eq!(
        view_body(&private_content(&first), "Preview /faq"),
        "Hello tester"
    );
    assert_eq!(
        view_body(&private_content(&second), "Preview /faq"),
        "Hello tester"
    );
    assert!(
        matches!(delivered, Ok(TextCommandOutcome::Delivered)),
        "{delivered:?}"
    );
    assert!(
        matches!(replay, Ok(TextCommandOutcome::AlreadyAttempted)),
        "{replay:?}"
    );
    assert!(
        matches!(next, Ok(TextCommandOutcome::CoolingDown)),
        "{next:?}"
    );
    assert_eq!(
        execution_requests.len(),
        1,
        "only the real first invocation sends"
    );
    assert_eq!(execution_requests[0].method, "POST");
    assert!(execution_requests[0]
        .path
        .ends_with("/channels/4444/messages"));
    let body: Value = serde_json::from_slice(&execution_requests[0].body).unwrap();
    assert_eq!(body["content"], "Hello tester");
    no_mentions(&body);
    assert_eq!(
        facts.len(),
        2,
        "only one text attempt and its one real command.run result"
    );
    assert!(facts
        .iter()
        .any(|fact| fact["action"] == "command.run" && fact["outcome"] == "ok"));
    assert!(facts
        .iter()
        .all(|fact| fact["id"] != "custom:run:480" && fact["id"] != "custom:run:481"));
}
