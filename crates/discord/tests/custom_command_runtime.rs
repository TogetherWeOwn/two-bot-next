#![cfg(feature = "db")]

//! Routed management + dynamic slash proof. REST is loopback-only; DB is
//! agent-testdb or an explicitly opted-in credential-free CI service.

#[allow(dead_code)]
mod common;

#[path = "support/invalid_saved_templates_acceptance.rs"]
mod invalid_saved_templates_acceptance;

use std::sync::Arc;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use twilight_model::{application::interaction::Interaction, channel::Message, id::Id};
use two_bot_core::{
    custom_command_store as store, custom_commands::AutomationMessageAcceptance, InteractionRouter,
    RouterGates,
};
use two_bot_discord::{
    custom_commands::{CustomCommandRuntime, TextCommandOutcome},
    ActionExecutor,
};

const MIGRATION: &str = include_str!("../../cutover/migrations/0130_custom_commands.sql");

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
        ActionExecutor::with_proxy("custom-command-fixture".to_owned(), Some(mock.origin()))
            .unwrap(),
        1111,
    )
}

fn slash(id: u64, name: &str, permissions: u64, options: &[(&str, &str)]) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "token": "custom-command-fixture", "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "2222", "channel": {"id": "4444", "type": 0, "name": "commands"},
        "authorizing_integration_owners": {"0": "2222"}, "entitlements": [],
        "member": {
            "permissions": permissions.to_string(), "roles": [], "joined_at": null,
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null}
        },
        "data": {"id": "5555", "name": name, "type": 1,
            "options": options.iter().map(|(name, value)| json!({"name": name, "type": 3, "value": value})).collect::<Vec<_>>()}
    })).expect("valid Twilight interaction fixture")
}

fn message(id: u64, content: &str) -> Message {
    serde_json::from_value(json!({
        "id": id.to_string(), "guild_id": "2222", "channel_id": "4444", "type": 0,
        "author": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null},
        "content": content, "timestamp": "2026-09-30T12:00:00.000000+00:00", "edited_timestamp": null,
        "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": false
    }))
    .expect("valid Twilight message fixture")
}

async fn expire_actor_window() {
    // Pause only between calls: a paused clock auto-advances during socket I/O.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    tokio::time::resume();
}

async fn seed_text_command(pool: &sqlx::PgPool, template: &str) {
    two_bot_core::custom_command_service::put(
        pool,
        true,
        "2222",
        "3333",
        &two_bot_core::custom_commands::PutCommandInput {
            name: "faq".to_owned(),
            description: "FAQ".to_owned(),
            template: template.to_owned(),
            text_trigger: Some("!faq".to_owned()),
        },
        "seed",
        &two_bot_core::now_iso(),
    )
    .await
    .unwrap();
}

fn test_options() -> PgConnectOptions {
    let ci_service = std::env::var("CI").as_deref() == Ok("true")
        && std::env::var("TWO_CUSTOM_COMMAND_TEST_CI").as_deref() == Ok("1");
    PgConnectOptions::new()
        .host(if ci_service {
            "127.0.0.1"
        } else {
            "agent-testdb"
        })
        .port(5432)
        .username("agent_test")
        .password("")
        .database("agent_test")
        .options([("statement_timeout", "5000ms")])
}

async fn test_pool() -> sqlx::PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                // The service commits its own transactions. Session-local tables
                // survive commits but disappear when this one-connection pool closes.
                sqlx::raw_sql(
                    "CREATE TEMP TABLE custom_command_scope (id INT); SET search_path = pg_temp;",
                )
                .execute(&mut *conn)
                .await?;
                sqlx::raw_sql(MIGRATION).execute(&mut *conn).await?;
                Ok(())
            })
        })
        .connect_with(test_options())
        .await
        .expect("authorized test DB")
}

fn bodies(mock: &MockRest) -> Vec<Value> {
    mock.requests()
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

/// A valid bulk-overwrite receipt: every element parses as a Discord command
/// and the array length must match the published set exactly, so callers pass
/// the live router count rather than hard-coding it.
fn registry_receipt(count: usize, first_id: u64) -> ScriptedResponse {
    ScriptedResponse::json(
        200,
        Value::Array(
            (0..count)
                .map(|i| {
                    json!({
                        "id": (first_id + i as u64).to_string(),
                        "application_id": "1111",
                        "version": "1",
                        "default_member_permissions": null,
                        "type": 1,
                        "name": format!("receipt-{i}"),
                        "description": "registry receipt",
                    })
                })
                .collect(),
        ),
    )
}

#[tokio::test]
async fn additional_guild_automation_registries_and_runs_are_isolated() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
    let database =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated fixture");
    let pool = database.pool();
    for (guild, name, template) in [
        ("2222", "faq", "First guild"),
        ("2222", "exclusive", "First guild only"),
        ("7777", "faq", "Second guild"),
    ] {
        two_bot_core::custom_command_service::put(
            pool,
            true,
            guild,
            "3333",
            &two_bot_core::custom_commands::PutCommandInput {
                name: name.to_owned(),
                description: template.to_owned(),
                template: template.to_owned(),
                text_trigger: None,
            },
            "seed",
            &two_bot_core::now_iso(),
        )
        .await
        .unwrap();
    }

    let management = [
        "command",
        "command-clone",
        "command-disable",
        "command-edit",
        "command-enable",
        "command-inspect",
        "command-list",
        "command-remove",
    ];
    let base = management.len();
    let response = || ScriptedResponse::json(200, json!({"id": "9001"}));
    let mock = MockRest::start(
        vec![
            registry_receipt(base + 2, 7100),
            registry_receipt(base + 1, 7200),
            ScriptedResponse::status(204),
            response(),
            ScriptedResponse::status(204),
            response(),
            ScriptedResponse::status(204),
            registry_receipt(base, 7300),
            response(),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let executor =
        ActionExecutor::with_proxy("custom-command-fixture".to_owned(), Some(mock.origin()))
            .unwrap();
    let first = CustomCommandRuntime::for_guild_automations(
        pool.clone(),
        executor.clone(),
        1111,
        Id::new(2222),
        false,
    );
    let second = CustomCommandRuntime::for_guild_automations(
        pool.clone(),
        executor,
        1111,
        Id::new(7777),
        false,
    );
    first.sync_registry().await.unwrap();
    second.sync_registry().await.unwrap();

    let in_second = |id, name, options: &[(&str, &str)]| {
        let mut interaction = slash(id, name, 32, options);
        interaction.guild_id = Some(Id::new(7777));
        interaction
    };
    let first_faq = slash(401, "faq", 0, &[]);
    let second_faq = in_second(402, "faq", &[]);
    assert!(!first.handle_interaction(&second_faq, None).await.unwrap());
    assert!(!second.handle_interaction(&first_faq, None).await.unwrap());
    assert!(!second
        .handle_interaction(&in_second(403, "exclusive", &[]), None)
        .await
        .unwrap());
    assert!(first
        .handle_interaction(&first_faq, Some("First"))
        .await
        .unwrap());
    assert!(second
        .handle_interaction(&second_faq, Some("Second"))
        .await
        .unwrap());
    assert!(second
        .handle_interaction(&in_second(404, "command-remove", &[("name", "faq")]), None)
        .await
        .unwrap());
    assert!(store::get_command(pool, "2222", "faq")
        .await
        .unwrap()
        .is_some());
    assert!(store::get_command(pool, "7777", "faq")
        .await
        .unwrap()
        .is_none());
    let replies = patch_contents(&mock);
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["content"], "First guild");
    assert_eq!(replies[1]["content"], "Second guild");
    assert_eq!(replies[2]["content"], "Removed /faq.");

    let writes: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|req| req.method == "PUT")
        .collect();
    assert_eq!(writes.len(), 3);
    assert!(writes[0]
        .path
        .ends_with("/applications/1111/guilds/2222/commands"));
    assert!(writes[1..].iter().all(|req| req
        .path
        .ends_with("/applications/1111/guilds/7777/commands")));
    for (write, expected) in writes.iter().zip([
        vec![("exclusive", "First guild only"), ("faq", "First guild")],
        vec![("faq", "Second guild")],
        vec![],
    ]) {
        let wire: Vec<Value> = serde_json::from_slice(&write.body).unwrap();
        let mut names: Vec<_> = wire
            .iter()
            .map(|def| def["name"].as_str().unwrap())
            .collect();
        let mut expected_names = management.to_vec();
        for (name, description) in expected {
            expected_names.push(name);
            assert!(wire
                .iter()
                .any(|def| def["name"] == name && def["description"] == description));
        }
        names.sort_unstable();
        expected_names.sort_unstable();
        assert_eq!(names, expected_names);
    }
    mock.shutdown().await;
    database.close().await.expect("verify teardown");
}

/// Serializes the two tests that touch the process-global refused series.
/// Exact delta asserts are only race-free while the sibling test (which also
/// drives refused prefix candidates through `handle_message`) cannot run.
static PREFIX_REFUSED_SERIES_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn refused_verdict_total() -> u64 {
    // Callers must hold `PREFIX_REFUSED_SERIES_GUARD`: the global counter is
    // monotonic but shared, so exact delta asserts are only safe serialized.
    two_bot_core::metrics::global()
        .render(None)
        .lines()
        .find(|line| {
            line.starts_with("two_bot_gateway_prefix_trigger_refused_total{reason=\"verdict\"} ")
        })
        .expect("refused series")
        .rsplit_once(' ')
        .expect("sample")
        .1
        .parse()
        .expect("count")
}

#[tokio::test]
async fn rejected_prefix_inputs_never_access_database_or_discord() {
    use AutomationMessageAcceptance::*;
    let _series_guard = PREFIX_REFUSED_SERIES_GUARD.lock().await;
    let pool = PgPoolOptions::new().connect_lazy_with(test_options());
    // A missed early gate fails immediately instead of trying a live connection.
    pool.close().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(pool.clone(), &mock, true);
    for acceptance in [Matched, Unavailable, CaptureOnly] {
        assert_eq!(
            runtime
                .handle_message(&message(50, "!faq"), acceptance, true, None)
                .await
                .unwrap(),
            TextCommandOutcome::Refused
        );
    }
    for content in ["hello !faq", " !faq", "!", "! faq", "!RaNk ignored"] {
        assert_eq!(
            runtime
                .handle_message(&message(50, content), Unmatched, true, None)
                .await
                .unwrap(),
            TextCommandOutcome::Ignored
        );
    }
    for scope in ["bot", "webhook", "foreign", "dm"] {
        let mut input = message(50, "!faq");
        match scope {
            "bot" => input.author.bot = true,
            "webhook" => input.webhook_id = Some(Id::new(6666)),
            "foreign" => input.guild_id = Some(Id::new(7777)),
            "dm" => input.guild_id = None,
            _ => unreachable!(),
        }
        assert_eq!(
            runtime
                .handle_message(&input, Unmatched, true, None)
                .await
                .unwrap(),
            TextCommandOutcome::Ignored,
            "{scope}"
        );
    }
    assert_eq!(
        runtime
            .handle_message(&message(50, "!faq"), Unmatched, false, None)
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    let disabled = self::runtime(pool, &mock, false);
    assert_eq!(
        disabled
            .handle_message(&message(50, "!faq"), AutomodDisabled, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

#[tokio::test]
async fn verdict_refusal_counts_separately_from_unmatched() {
    use AutomationMessageAcceptance::*;
    let _series_guard = PREFIX_REFUSED_SERIES_GUARD.lock().await;
    let pool = PgPoolOptions::new().connect_lazy_with(test_options());
    pool.close().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(pool.clone(), &mock, true);
    // A verdict refusal of a prefix candidate returns a distinct outcome and
    // bumps the refused counter; unmatched content stays `Ignored` with no
    // increment.
    let before = refused_verdict_total();
    assert_eq!(
        runtime
            .handle_message(&message(70, "!faq"), Matched, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Refused
    );
    assert_eq!(refused_verdict_total(), before + 1);
    assert_eq!(
        runtime
            .handle_message(&message(71, "hello"), Unmatched, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    assert_eq!(refused_verdict_total(), before + 1);
    // Scope mismatches and disabled-gate silence stay `Ignored` and never
    // count as verdict refusals.
    let mut webhook = message(72, "!faq");
    webhook.webhook_id = Some(Id::new(6666));
    assert_eq!(
        runtime
            .handle_message(&webhook, Unmatched, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    assert_eq!(refused_verdict_total(), before + 1);
    // A verdict refusal still returns `Refused` for non-candidates, but only
    // prefix candidates increment the series: non-prefix content, webhook
    // prefixes and out-of-scope guild prefixes stay uncounted.
    assert_eq!(
        runtime
            .handle_message(&message(73, "hello world"), Matched, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Refused
    );
    assert_eq!(refused_verdict_total(), before + 1);
    let mut refused_webhook = message(74, "!faq");
    refused_webhook.webhook_id = Some(Id::new(6666));
    assert_eq!(
        runtime
            .handle_message(&refused_webhook, CaptureOnly, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Refused
    );
    assert_eq!(refused_verdict_total(), before + 1);
    let mut foreign = message(75, "!faq");
    foreign.guild_id = Some(Id::new(7777));
    assert_eq!(
        runtime
            .handle_message(&foreign, Unavailable, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Refused
    );
    assert_eq!(refused_verdict_total(), before + 1);
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn explicitly_accepted_prefixes_render_audit_and_suppress_mentions() {
    use AutomationMessageAcceptance::*;
    let pool = test_pool().await;
    seed_text_command(&pool, "Hi {user} {username} in {server} {channel}").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime(pool.clone(), &mock, true);
    for (id, acceptance) in [(51, AutomodDisabled), (52, Unmatched), (53, Exempt)] {
        expire_actor_window().await;
        assert_eq!(
            runtime
                .handle_message(
                    &message(id, "!FaQ ignored arguments"),
                    acceptance,
                    true,
                    Some("Test guild")
                )
                .await
                .unwrap(),
            TextCommandOutcome::Delivered
        );
    }
    expire_actor_window().await;
    assert_eq!(
        runtime
            .handle_message(
                &message(54, "!unknown"),
                Unmatched,
                true,
                Some("Test guild")
            )
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    expire_actor_window().await;
    sqlx::query("UPDATE automation_commands SET enabled = FALSE WHERE name = 'faq'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        runtime
            .handle_message(&message(55, "!faq"), Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    let calls = bodies(&mock);
    assert_eq!(calls.len(), 3);
    for (index, body) in calls.iter().enumerate() {
        assert_eq!(body["content"], "Hi <@3333> tester in Test guild <#4444>");
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
        assert_eq!(body["enforce_nonce"], true);
        assert_eq!(body["nonce"], 51 + index as u64);
    }
    let facts: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, outcome FROM automation_audit_log WHERE id LIKE 'custom:text:%' ORDER BY id",
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(facts.len(), 6);
    assert_eq!(
        facts
            .iter()
            .filter(|(action, outcome)| action == "command.run" && outcome == "ok")
            .count(),
        3
    );
    assert_eq!(
        facts
            .iter()
            .filter(|(action, outcome)| action == "command.text_attempt" && outcome == "unknown")
            .count(),
        3
    );
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn prefix_attempt_survives_concurrency_restart_and_unknown_outcomes() {
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "hello").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let first = runtime(pool.clone(), &mock, true);
    let second = runtime(pool.clone(), &mock, true);
    let input = message(60, "!faq");
    let (a, b) = tokio::join!(
        first.handle_message(&input, Unmatched, true, Some("Test guild")),
        second.handle_message(&input, Unmatched, true, Some("Test guild")),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    assert!(outcomes.contains(&TextCommandOutcome::Delivered));
    assert!(outcomes.contains(&TextCommandOutcome::AlreadyAttempted));
    let restarted = runtime(pool.clone(), &mock, true);
    assert_eq!(
        restarted
            .handle_message(&input, Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::AlreadyAttempted
    );
    // Crash/cancellation after committing the attempt, before recording a result.
    expire_actor_window().await;
    assert!(
        store::claim_text_attempt(&pool, "2222", "3333", "faq", 61, &two_bot_core::now_iso())
            .await
            .unwrap()
    );
    assert_eq!(
        restarted
            .handle_message(&message(61, "!faq"), Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::AlreadyAttempted
    );
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn prefix_delivery_and_render_failures_are_audited_without_retry() {
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "{server}").await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(403)).await;
    let runtime = runtime(pool.clone(), &mock, true);
    let oversized = "x".repeat(2001);
    for (id, server, reason) in [
        (62, Some("Test guild"), "delivery_failed"),
        (63, None, "context_unavailable"),
        (64, Some(oversized.as_str()), "render_failed"),
    ] {
        expire_actor_window().await;
        assert!(runtime
            .handle_message(&message(id, "!faq"), Unmatched, true, server)
            .await
            .is_err());
        assert_eq!(
            runtime
                .handle_message(&message(id, "!faq"), Unmatched, true, Some("Test guild"))
                .await
                .unwrap(),
            TextCommandOutcome::AlreadyAttempted
        );
        let fact: (String, String) =
            sqlx::query_as("SELECT outcome, reason FROM automation_audit_log WHERE id = $1")
                .bind(format!("custom:text:result:{id}"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(fact, ("failed".to_owned(), reason.to_owned()));
    }
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn prefix_uncertain_delivery_remains_unresolved_and_never_reposts() {
    use two_bot_discord::custom_commands::CustomCommandError;
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "hello").await;
    for (id, response) in [
        (67, ScriptedResponse::status(500)),
        (68, ScriptedResponse::rate_limited(0.01, "0.01")),
        // The server receives the POST, but its response arrives after the
        // shared executor's five-second deadline. Acceptance is unknown.
        (
            69,
            ScriptedResponse::json(200, json!({"id": "9000"}))
                .delayed(std::time::Duration::from_secs(6)),
        ),
    ] {
        let mock = MockRest::start(vec![], response).await;
        let runtime = runtime(pool.clone(), &mock, true);
        assert!(matches!(
            runtime
                .handle_message(&message(id, "!faq"), Unmatched, true, Some("Test guild"))
                .await,
            Err(CustomCommandError::DeliveryUnknown)
        ));
        assert_eq!(
            runtime
                .handle_message(&message(id, "!faq"), Unmatched, true, Some("Test guild"))
                .await
                .unwrap(),
            TextCommandOutcome::AlreadyAttempted
        );
        let result: Option<String> =
            sqlx::query_scalar("SELECT outcome FROM automation_audit_log WHERE id = $1")
                .bind(format!("custom:text:result:{id}"))
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert!(
            result.is_none(),
            "uncertain delivery must not be resolved as failed"
        );
        let attempt: String =
            sqlx::query_scalar("SELECT outcome FROM automation_audit_log WHERE id = $1")
                .bind(format!("custom:text:attempt:{id}"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempt, "unknown");
        assert_eq!(mock.requests().len(), 1);
        mock.shutdown().await;
    }
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn prefix_storage_failure_never_permits_an_untracked_or_repeated_post() {
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "hello").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime(pool.clone(), &mock, true);
    sqlx::query("ALTER TABLE automation_audit_log ADD CONSTRAINT refuse_attempt CHECK (action <> 'command.text_attempt')")
        .execute(&pool).await.unwrap();
    assert!(runtime
        .handle_message(&message(65, "!faq"), Unmatched, true, Some("Test guild"))
        .await
        .is_err());
    assert!(mock.requests().is_empty());
    sqlx::query("ALTER TABLE automation_audit_log DROP CONSTRAINT refuse_attempt")
        .execute(&pool)
        .await
        .unwrap();
    expire_actor_window().await;
    sqlx::query("ALTER TABLE automation_audit_log ADD CONSTRAINT refuse_result CHECK (action <> 'command.run')")
        .execute(&pool).await.unwrap();
    assert!(runtime
        .handle_message(&message(66, "!faq"), Unmatched, true, Some("Test guild"))
        .await
        .is_err());
    // Discord accepted, but result persistence failed. The committed attempt
    // still prevents another send, even with an entirely new runtime instance.
    let restarted = self::runtime(pool.clone(), &mock, true);
    assert_eq!(
        restarted
            .handle_message(&message(66, "!faq"), Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::AlreadyAttempted
    );
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn permissions_and_disabled_management_refuse_before_database_access() {
    let pool = PgPoolOptions::new().connect_lazy_with(test_options());
    for (enabled, permissions, expected) in [
        (true, 0, "Manage Server"),
        (false, 32, "Automations are disabled"),
    ] {
        let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
        let runtime = runtime(pool.clone(), &mock, enabled);
        assert!(runtime
            .handle_interaction(&slash(10, "command-list", permissions, &[]), None)
            .await
            .unwrap());
        let calls = bodies(&mock);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["type"], 4);
        assert_eq!(calls[0]["data"]["flags"], 64);
        assert!(calls[0]["data"]["content"]
            .as_str()
            .unwrap()
            .contains(expected));
        // Another feature's builtin is never answered here.
        assert!(!runtime
            .handle_interaction(&slash(11, "rank", 32, &[]), None)
            .await
            .unwrap());
        assert_eq!(mock.requests().len(), 1);
        mock.shutdown().await;
    }
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn management_republishes_whole_registry_and_dynamic_execution_audits_delivery() {
    let pool = test_pool().await;
    // Registry receipts must be length-exact: the executor rejects an
    // overwrite whose receipt count differs from the published set. The probe
    // router shares the test gates, so the counts track future builtins.
    let probe = InteractionRouter::new(gates(true));
    let base = probe.publish_set(&[]).expect("base registry size").len();
    let mock = MockRest::start(
        vec![
            registry_receipt(base, 4400),                       // sync_registry PUT
            ScriptedResponse::status(204),                      // #20 defer
            registry_receipt(base + 1, 4500),                   // create PUT
            ScriptedResponse::json(200, json!({"id": "9001"})), // #20 complete
            ScriptedResponse::status(204),                      // #21 defer
            ScriptedResponse::json(200, json!({"id": "9001"})), // #21 complete
            ScriptedResponse::status(204),                      // #22 defer
            ScriptedResponse::json(200, json!({"id": "9001"})), // #22 complete
            ScriptedResponse::status(204),                      // #23 defer
            registry_receipt(base, 4600),                       // remove PUT
            ScriptedResponse::json(200, json!({"id": "9001"})), // #23 complete
            ScriptedResponse::status(204),                      // #24 defer
            ScriptedResponse::json(200, json!({"id": "9001"})), // #24 complete
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    let observer = runtime.clone();
    assert!(observer.published_commands().is_none());
    runtime.sync_registry().await.unwrap();
    let initial = observer.published_commands().expect("confirmed READY set");
    assert_eq!(initial.len(), base);
    assert!(!initial.iter().any(|command| command.name == "faq"));
    let options = [
        ("name", "faq"),
        ("template", "Hi {user} {username} in {server} {channel}"),
        ("text-trigger", "!FAQ"),
    ];
    assert!(runtime
        .handle_interaction(&slash(20, "command", 32, &options), Some("Test guild"))
        .await
        .unwrap());
    let row = store::get_command(&pool, "2222", "faq")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.text_trigger.as_deref(), Some("!faq"));
    let added = observer.published_commands().expect("confirmed addition");
    assert_eq!(added.len(), base + 1);
    assert!(added.iter().any(|command| command.name == "faq"));
    assert!(
        !initial.iter().any(|command| command.name == "faq"),
        "old readers keep an immutable snapshot"
    );
    assert!(runtime
        .handle_interaction(&slash(21, "faq", 0, &[]), Some("Test guild"))
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(&slash(22, "command-list", 32, &[]), None)
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(&slash(23, "command-remove", 32, &[("name", "faq")]), None)
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(&slash(24, "command-remove", 32, &[("name", "faq")]), None)
        .await
        .unwrap());
    let removed = observer.published_commands().expect("confirmed removal");
    assert_eq!(removed.len(), base);
    assert!(!removed.iter().any(|command| command.name == "faq"));
    assert!(added.iter().any(|command| command.name == "faq"));
    let requests = mock.requests();
    let published = requests
        .iter()
        .filter(|request| request.method == "PUT")
        .map(|request| serde_json::from_slice::<Vec<Value>>(&request.body).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        published.len(),
        3,
        "READY, addition, deletion; absent delete does not republish"
    );
    for set in &published {
        assert!(set.iter().any(|command| command["name"] == "rank"));
        assert!(set.iter().any(|command| command["name"] == "command"));
    }
    assert!(!published[0].iter().any(|command| command["name"] == "faq"));
    assert!(published[1].iter().any(|command| command["name"] == "faq"));
    assert!(!published[2].iter().any(|command| command["name"] == "faq"));
    let edits = requests
        .iter()
        .filter(|request| request.method == "PATCH")
        .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
        .collect::<Vec<_>>();
    assert!(edits
        .iter()
        .any(|body| body["content"] == "Hi <@3333> tester in Test guild <#4444>"));
    for body in edits {
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    }
    let audit: Vec<(String, String)> =
        sqlx::query_as("SELECT action, outcome FROM automation_audit_log ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(audit.len(), 4);
    assert!(audit.contains(&("command.run".to_owned(), "ok".to_owned())));
    assert!(audit.contains(&("command.delete".to_owned(), "absent".to_owned())));
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn collision_and_audit_failure_do_not_mutate_and_publish_failure_is_honest() {
    let pool = test_pool().await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime(pool.clone(), &mock, true);
    runtime
        .handle_interaction(
            &slash(
                30,
                "command",
                32,
                &[("name", "rank"), ("template", "shadow")],
            ),
            None,
        )
        .await
        .unwrap();
    assert!(store::get_command(&pool, "2222", "rank")
        .await
        .unwrap()
        .is_none());
    assert!(!mock
        .requests()
        .iter()
        .any(|request| request.method == "PUT"));
    // Reuse the same audit ID to force a transactional audit failure after write.
    assert!(runtime
        .handle_interaction(
            &slash(
                30,
                "command",
                32,
                &[("name", "faq"), ("template", "never committed")]
            ),
            None
        )
        .await
        .is_err());
    assert!(store::get_command(&pool, "2222", "faq")
        .await
        .unwrap()
        .is_none());
    mock.shutdown().await;

    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),                      // defer
            ScriptedResponse::status(403),                      // registry publish (no retry)
            ScriptedResponse::json(200, json!({"id": "9000"})), // honest partial-result edit
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = self::runtime(pool.clone(), &mock, true);
    runtime
        .handle_interaction(
            &slash(31, "command", 32, &[("name", "faq"), ("template", "saved")]),
            None,
        )
        .await
        .unwrap();
    assert!(store::get_command(&pool, "2222", "faq")
        .await
        .unwrap()
        .is_some());
    assert!(bodies(&mock)[2]["content"]
        .as_str()
        .unwrap()
        .contains("Registry publication failed"));
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn confirmed_discovery_snapshot_survives_committed_refresh_failures() {
    let pool = test_pool().await;
    let base = InteractionRouter::new(gates(true))
        .publish_set(&[])
        .unwrap()
        .len();
    let mock = MockRest::start(
        vec![
            registry_receipt(base, 6100),
            ScriptedResponse::status(204),
            registry_receipt(base + 1, 6200),
            ScriptedResponse::json(200, json!({"id": "9001"})),
            ScriptedResponse::status(204),
            ScriptedResponse::status(403),
            ScriptedResponse::json(200, json!({"id": "9001"})),
            ScriptedResponse::status(204),
            ScriptedResponse::status(403),
            ScriptedResponse::json(200, json!({"id": "9001"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    runtime.sync_registry().await.unwrap();
    runtime
        .handle_interaction(
            &slash(
                101,
                "command",
                32,
                &[("name", "alpha"), ("template", "Alpha")],
            ),
            None,
        )
        .await
        .unwrap();
    let confirmed = runtime.published_commands().unwrap();
    assert!(confirmed.iter().any(|command| command.name == "alpha"));
    runtime
        .handle_interaction(
            &slash(
                102,
                "command",
                32,
                &[("name", "beta"), ("template", "Beta")],
            ),
            None,
        )
        .await
        .unwrap();
    assert!(store::get_command(&pool, "2222", "beta")
        .await
        .unwrap()
        .is_some());
    let after_failed_add = runtime.published_commands().unwrap();
    assert!(std::sync::Arc::ptr_eq(&confirmed, &after_failed_add));
    assert!(!after_failed_add
        .iter()
        .any(|command| command.name == "beta"));
    runtime
        .handle_interaction(
            &slash(103, "command-remove", 32, &[("name", "alpha")]),
            None,
        )
        .await
        .unwrap();
    assert!(store::get_command(&pool, "2222", "alpha")
        .await
        .unwrap()
        .is_none());
    let after_failed_remove = runtime.published_commands().unwrap();
    assert!(std::sync::Arc::ptr_eq(&confirmed, &after_failed_remove));
    assert!(after_failed_remove
        .iter()
        .any(|command| command.name == "alpha"));
    assert_eq!(mock.requests().len(), 10, "no hidden reads or retry PUTs");
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn disabled_and_unknown_dynamic_rows_and_failed_delivery() {
    let pool = test_pool().await;
    let input = two_bot_core::custom_commands::PutCommandInput {
        name: "faq".to_owned(),
        description: "FAQ".to_owned(),
        template: "hello".to_owned(),
        text_trigger: None,
    };
    two_bot_core::custom_command_service::put(
        &pool,
        true,
        "2222",
        "3333",
        &input,
        "seed",
        &two_bot_core::now_iso(),
    )
    .await
    .unwrap();
    let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
    let runtime = runtime(pool.clone(), &mock, false);
    assert!(runtime
        .handle_interaction(&slash(40, "faq", 0, &[]), None)
        .await
        .unwrap());
    assert_eq!(
        bodies(&mock)[0]["data"]["content"],
        "Automations are disabled on this server. Ask a server admin to enable them in the bot configuration — this is a host setting, not a Discord role."
    );
    assert!(!runtime
        .handle_interaction(&slash(41, "unknown", 0, &[]), None)
        .await
        .unwrap());
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;

    let mock = MockRest::start(
        vec![ScriptedResponse::status(204), ScriptedResponse::status(403)],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = self::runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(&slash(42, "faq", 0, &[]), Some("Test guild"))
        .await
        .is_err());
    let fact: (String, String) = sqlx::query_as(
        "SELECT outcome, reason FROM automation_audit_log WHERE id = 'custom:run:42'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(fact, ("failed".to_owned(), "delivery_failed".to_owned()));
    assert_eq!(
        mock.requests().len(),
        2,
        "ambiguous delivery is not retried"
    );
    mock.shutdown().await;
    pool.close().await;
}

fn patch_contents(mock: &MockRest) -> Vec<Value> {
    mock.requests()
        .iter()
        .filter(|request| request.method == "PATCH")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

#[tokio::test]
async fn manage_missing_options_reply_exact_copy() {
    let pool = PgPoolOptions::new().connect_lazy_with(test_options());
    // A missed early gate fails immediately instead of trying a live connection.
    pool.close().await;
    for (id, name, expected) in [
        (110u64, "command", "A command name is required."),
        (111u64, "command-remove", "A command name is required."),
        (112u64, "command", "A template is required."),
    ] {
        let options: &[(&str, &str)] = if id == 112 { &[("name", "faq")] } else { &[] };
        let mock = MockRest::start(
            vec![
                ScriptedResponse::status(204),
                ScriptedResponse::json(200, json!({"id": "9000"})),
            ],
            ScriptedResponse::status(500),
        )
        .await;
        let runtime = runtime(pool.clone(), &mock, true);
        assert!(
            runtime
                .handle_interaction(&slash(id, name, 32, options), None)
                .await
                .unwrap(),
            "{expected}"
        );
        let requests = mock.requests();
        assert_eq!(requests.len(), 2, "{expected}");
        assert!(
            requests.iter().all(|request| request.method != "PUT"),
            "missing options must not republish: {expected}"
        );
        let patches = patch_contents(&mock);
        assert_eq!(patches.len(), 1, "{expected}");
        assert_eq!(patches[0]["content"], expected);
        assert_eq!(patches[0]["allowed_mentions"]["parse"], json!([]));
        mock.shutdown().await;
    }
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn manage_save_remove_absent_replies_are_pinned() {
    let pool = test_pool().await;
    let base = InteractionRouter::new(gates(true))
        .publish_set(&[])
        .expect("base registry size")
        .len();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),                      // #120 defer
            registry_receipt(base + 1, 7100),                   // create PUT
            ScriptedResponse::json(200, json!({"id": "9001"})), // #120 complete
            ScriptedResponse::status(204),                      // #121 defer
            registry_receipt(base, 7200),                       // remove PUT
            ScriptedResponse::json(200, json!({"id": "9001"})), // #121 complete
            ScriptedResponse::status(204),                      // #122 defer
            ScriptedResponse::json(200, json!({"id": "9001"})), // #122 complete
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(
            &slash(
                120,
                "command",
                32,
                &[("name", "faq"), ("template", "saved")]
            ),
            None
        )
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(&slash(121, "command-remove", 32, &[("name", "faq")]), None)
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(&slash(122, "command-remove", 32, &[("name", "faq")]), None)
        .await
        .unwrap());
    let requests = mock.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method == "PUT")
            .count(),
        2,
        "absent delete does not republish"
    );
    let patches = patch_contents(&mock);
    assert_eq!(patches.len(), 3);
    assert_eq!(patches[0]["content"], "Saved /faq.");
    assert_eq!(patches[1]["content"], "Removed /faq.");
    assert_eq!(patches[2]["content"], "No command /faq found.");
    for body in &patches {
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    }
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn manage_registry_publish_failure_suffix_is_pinned() {
    const SUFFIX: &str = "Registry publication failed; the command picker is not yet synchronized. Synchronization is pending and will resync automatically on the next publication; no further action is needed.";
    let pool = test_pool().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),                      // defer
            ScriptedResponse::status(403),                      // registry publish (no retry)
            ScriptedResponse::json(200, json!({"id": "9000"})), // honest partial-result edit
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    runtime
        .handle_interaction(
            &slash(
                130,
                "command",
                32,
                &[("name", "faq"), ("template", "saved")],
            ),
            None,
        )
        .await
        .unwrap();
    assert!(
        store::get_command(&pool, "2222", "faq")
            .await
            .unwrap()
            .is_some(),
        "the write commits despite the publish failure"
    );
    let patches = patch_contents(&mock);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0]["content"], format!("Saved /faq. {SUFFIX}"),);
    assert_eq!(mock.requests().len(), 3, "no hidden reads or retry PUTs");
    mock.shutdown().await;

    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            ScriptedResponse::status(403),
            ScriptedResponse::json(200, json!({"id": "9000"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = self::runtime(pool.clone(), &mock, true);
    runtime
        .handle_interaction(&slash(131, "command-remove", 32, &[("name", "faq")]), None)
        .await
        .unwrap();
    assert!(
        store::get_command(&pool, "2222", "faq")
            .await
            .unwrap()
            .is_none(),
        "the delete commits despite the publish failure"
    );
    let patches = patch_contents(&mock);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0]["content"], format!("Removed /faq. {SUFFIX}"),);
    assert_eq!(mock.requests().len(), 3, "no hidden reads or retry PUTs");
    mock.shutdown().await;
    pool.close().await;
}

// ---- display pins ----

#[test]
fn custom_command_error_display_strings_are_pinned() {
    use two_bot_discord::custom_commands::CustomCommandError;
    assert_eq!(
        CustomCommandError::Storage.to_string(),
        "Custom-command storage failed."
    );
    assert_eq!(
        CustomCommandError::Delivery.to_string(),
        "Custom-command Discord delivery failed."
    );
    assert_eq!(
        CustomCommandError::DeliveryUnknown.to_string(),
        "Custom-command Discord delivery outcome is unknown."
    );
    assert_eq!(
        CustomCommandError::Publication.to_string(),
        "Custom-command registry publication failed; the saved definition is unchanged."
    );
    assert_eq!(
        CustomCommandError::Context.to_string(),
        "Custom-command context is unavailable."
    );
    assert_eq!(
        CustomCommandError::Render.to_string(),
        "Custom-command template could not be rendered."
    );
}

// Acceptance: a refused slash defer leaves a failed `command.run` row.
//
// `docs/custom-commands.md` handoff item 5 requires rendering inside the
// delivery/audit outcome path so a REST failure leaves a failed
// `command.run` fact. A defer refused before any Discord-side mutation
// (scripted 4xx) is such a failure; an ambiguous defer failure (uncertain
// wire outcome) must stay unaudited so a later retry cannot double-record.

type RunAuditRow = (
    String,
    Option<String>,
    String,
    Option<String>,
    String,
    Option<String>,
);

async fn run_audit_row(pool: &sqlx::PgPool, interaction_id: u64) -> Option<RunAuditRow> {
    sqlx::query_as(
        "SELECT guild_id, actor_id, action, target_key, outcome, reason \
         FROM automation_audit_log WHERE id = $1",
    )
    .bind(format!("custom:run:{interaction_id}"))
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn command_run_row_count(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM automation_audit_log WHERE action = 'command.run'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn refused_slash_defer_leaves_failed_command_run_row() {
    let pool = test_pool().await;
    seed_text_command(&pool, "audit marker xyzzy {user}").await;
    // The first (and only) REST call is the interaction defer; Discord
    // refuses it with a definitive 4xx before any reply or edit can exist.
    let mock = MockRest::start(
        vec![ScriptedResponse::status(403)],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(&slash(140, "faq", 0, &[]), Some("Test guild"))
        .await
        .is_err());
    assert_eq!(mock.requests().len(), 1, "only the refused defer is sent");
    mock.shutdown().await;

    let row = run_audit_row(&pool, 140)
        .await
        .expect("a refused defer leaves a failed command.run row");
    assert_eq!(
        row,
        (
            "2222".to_owned(),
            Some("3333".to_owned()),
            "command.run".to_owned(),
            Some("faq".to_owned()),
            "failed".to_owned(),
            Some("delivery_failed".to_owned()),
        )
    );
    assert_eq!(command_run_row_count(&pool).await, 1);
    // No template or rendered message content may reach any audit column.
    let joined = [
        "custom:run:140",
        row.0.as_str(),
        row.1.as_deref().unwrap_or_default(),
        row.2.as_str(),
        row.3.as_deref().unwrap_or_default(),
        row.4.as_str(),
        row.5.as_deref().unwrap_or_default(),
    ]
    .join(" ");
    assert!(
        !joined.contains("xyzzy"),
        "audit row stores no template/message content: {joined}"
    );
    assert!(
        !joined.contains("<@"),
        "audit row stores no rendered mention: {joined}"
    );
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn ambiguous_slash_defer_leaves_no_command_run_row() {
    let pool = test_pool().await;
    seed_text_command(&pool, "audit marker xyzzy {user}").await;
    for (id, response) in [
        (141, ScriptedResponse::status(500)),
        // The defer may have landed, but its response arrives after the
        // shared executor's five-second deadline. Acceptance is unknown.
        (
            142,
            ScriptedResponse::status(204).delayed(std::time::Duration::from_secs(6)),
        ),
    ] {
        let mock = MockRest::start(vec![response], ScriptedResponse::status(500)).await;
        let runtime = runtime(pool.clone(), &mock, true);
        assert!(runtime
            .handle_interaction(&slash(id, "faq", 0, &[]), Some("Test guild"))
            .await
            .is_err());
        assert_eq!(
            mock.requests().len(),
            1,
            "the uncertain defer is not retried"
        );
        mock.shutdown().await;
        assert!(
            run_audit_row(&pool, id).await.is_none(),
            "an ambiguous defer must not append a definitive command.run row"
        );
    }
    assert_eq!(command_run_row_count(&pool).await, 0);

    // Because the ambiguous attempt stayed unaudited, a later retry of the
    // same interaction records exactly one row: its own success.
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            ScriptedResponse::json(200, json!({"id": "9000"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = self::runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(&slash(141, "faq", 0, &[]), Some("Test guild"))
        .await
        .unwrap());
    mock.shutdown().await;
    let row = run_audit_row(&pool, 141)
        .await
        .expect("the retry records its success");
    assert_eq!(row.4, "ok");
    assert_eq!(command_run_row_count(&pool).await, 1, "no double-record");
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn successful_slash_run_audit_row_is_unchanged() {
    let pool = test_pool().await;
    seed_text_command(&pool, "audit marker xyzzy {user}").await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),                      // defer
            ScriptedResponse::json(200, json!({"id": "9000"})), // edit
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(&slash(143, "faq", 0, &[]), Some("Test guild"))
        .await
        .unwrap());
    assert_eq!(mock.requests().len(), 2, "defer plus edit, nothing else");
    let patches = patch_contents(&mock);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0]["content"], "audit marker xyzzy <@3333>");
    assert_eq!(patches[0]["allowed_mentions"]["parse"], json!([]));
    mock.shutdown().await;

    let row = run_audit_row(&pool, 143)
        .await
        .expect("the success path audits its run");
    assert_eq!(
        row,
        (
            "2222".to_owned(),
            Some("3333".to_owned()),
            "command.run".to_owned(),
            Some("faq".to_owned()),
            "ok".to_owned(),
            None,
        )
    );
    assert_eq!(command_run_row_count(&pool).await, 1);
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn slash_empty_args_only_template_refuses_as_render_failed() {
    // ARG-20 (slash): an `{args}`-only template with no arguments renders no
    // message text, so the run takes the existing unavailable completion and
    // `render_failed` fact — never an empty edit or `delivery_failed`.
    let pool = test_pool().await;
    seed_text_command(&pool, "{args}").await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),                      // defer
            ScriptedResponse::json(200, json!({"id": "9000"})), // edit
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(&slash(154, "faq", 0, &[]), Some("Test guild"))
        .await
        .unwrap());
    assert_eq!(mock.requests().len(), 2, "defer plus edit, nothing else");
    let patches = patch_contents(&mock);
    assert_eq!(patches.len(), 1);
    assert_eq!(
        patches[0]["content"],
        "Custom-command context or template is unavailable."
    );
    assert_eq!(patches[0]["allowed_mentions"]["parse"], json!([]));
    mock.shutdown().await;

    let row = run_audit_row(&pool, 154)
        .await
        .expect("the refused run audits its render failure");
    assert_eq!(
        row,
        (
            "2222".to_owned(),
            Some("3333".to_owned()),
            "command.run".to_owned(),
            Some("faq".to_owned()),
            "failed".to_owned(),
            Some("render_failed".to_owned()),
        )
    );
    assert_eq!(command_run_row_count(&pool).await, 1);
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn prefix_empty_args_only_template_refuses_as_render_failed() {
    // ARG-20 (prefix): an `{args}`-only template with no remainder (or only
    // whitespace) renders no message text, so the claimed attempt resolves
    // as `render_failed` with no POST — never `delivery_failed`.
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "{args}").await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(pool.clone(), &mock, true);
    for id in [162u64, 163] {
        expire_actor_window().await;
        let content = if id == 162 { "!faq" } else { "!faq   " };
        assert!(matches!(
            runtime
                .handle_message(&message(id, content), Unmatched, true, Some("Test guild"))
                .await,
            Err(two_bot_discord::custom_commands::CustomCommandError::Render)
        ));
        let failed: (String, String, Option<String>) = sqlx::query_as(
            "SELECT action, outcome, reason FROM automation_audit_log WHERE id = $1",
        )
        .bind(format!("custom:text:result:{id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            failed,
            (
                "command.run".to_owned(),
                "failed".to_owned(),
                Some("render_failed".to_owned())
            )
        );
    }
    assert_eq!(mock.requests().len(), 0, "refusals send nothing");
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn slash_args_option_substitutes_literally_and_audits_ok() {
    // ARG-01/02/04: a known enabled row renders the validated `arguments`
    // option through `{args}`; templates without it stay byte-identical.
    let pool = test_pool().await;
    seed_text_command(&pool, "Says {args}").await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),                      // defer
            ScriptedResponse::json(200, json!({"id": "9000"})), // edit
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(
            &slash(150, "faq", 0, &[("arguments", "hello  world")]),
            Some("Test guild")
        )
        .await
        .unwrap());
    assert_eq!(mock.requests().len(), 2, "defer plus edit, nothing else");
    let patches = patch_contents(&mock);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0]["content"], "Says hello  world");
    assert_eq!(patches[0]["allowed_mentions"]["parse"], json!([]));
    mock.shutdown().await;

    let row = run_audit_row(&pool, 150)
        .await
        .expect("the args run audits its delivery");
    assert_eq!(
        row,
        (
            "2222".to_owned(),
            Some("3333".to_owned()),
            "command.run".to_owned(),
            Some("faq".to_owned()),
            "ok".to_owned(),
            None,
        )
    );
    assert_eq!(command_run_row_count(&pool).await, 1);
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn slash_args_validation_refuses_before_defer_with_no_audit() {
    // ARG-03/05/19: malformed or over-long `arguments` on a known enabled
    // row refuses with one direct ephemeral correction — no defer, no audit —
    // while unknown rows stay silent even with malformed arguments.
    let pool = test_pool().await;
    seed_text_command(&pool, "Says {args}").await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204), // malformed correction
            ScriptedResponse::status(204), // overflow correction
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(
            &slash(151, "faq", 0, &[("arguments", "a"), ("arguments", "b")]),
            Some("Test guild")
        )
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(
            &slash(152, "faq", 0, &[("arguments", &"x".repeat(501))]),
            Some("Test guild")
        )
        .await
        .unwrap());
    assert_eq!(
        mock.requests().len(),
        2,
        "two direct corrections, no defer and no edit"
    );
    for (request, expected) in mock.requests().iter().zip([
        "Invalid arguments: expected a single text value. Example: /quote arguments:hello",
        "Arguments must be at most 500 UTF-16 units. Shorten them and retry.",
    ]) {
        assert!(request.path.ends_with("/callback"), "direct answer");
        let body: Value = serde_json::from_slice(&request.body).expect("callback JSON");
        assert_eq!(body["type"], 4, "immediate channel message, not a defer");
        assert_eq!(body["data"]["content"], expected);
        assert_eq!(body["data"]["flags"], 64, "ephemeral correction");
        assert_eq!(body["data"]["allowed_mentions"]["parse"], json!([]));
    }
    // Unknown rows never read arguments: malformed input on a miss stays
    // silent with no correction and no audit row.
    assert!(!runtime
        .handle_interaction(
            &slash(153, "nope", 0, &[("arguments", "a"), ("arguments", "b")]),
            Some("Test guild")
        )
        .await
        .unwrap());
    assert_eq!(mock.requests().len(), 2, "the miss sends nothing");
    mock.shutdown().await;

    assert!(run_audit_row(&pool, 151).await.is_none());
    assert!(run_audit_row(&pool, 152).await.is_none());
    assert_eq!(command_run_row_count(&pool).await, 0);
    pool.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or the credential-free CI Postgres service"]
async fn prefix_remainder_substitutes_and_overflow_audits_without_send() {
    // ARG-11/12: the remainder after the trigger token renders through
    // `{args}`; an over-long remainder audits one failed `args_too_long`
    // result against the claimed attempt and sends nothing.
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "Says {args}").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime(pool.clone(), &mock, true);
    expire_actor_window().await;
    assert_eq!(
        runtime
            .handle_message(
                &message(160, "!faq  hello  world "),
                Unmatched,
                true,
                Some("Test guild")
            )
            .await
            .unwrap(),
        TextCommandOutcome::Delivered
    );
    let calls = bodies(&mock);
    assert_eq!(calls.len(), 1, "one channel POST");
    assert_eq!(calls[0]["content"], "Says hello  world ");
    assert_eq!(calls[0]["allowed_mentions"]["parse"], json!([]));
    expire_actor_window().await;
    let overflow = message(161, &format!("!faq {}", "x".repeat(501)));
    assert!(matches!(
        runtime
            .handle_message(&overflow, Unmatched, true, Some("Test guild"))
            .await,
        Err(two_bot_discord::custom_commands::CustomCommandError::Render)
    ));
    assert_eq!(mock.requests().len(), 1, "overflow sends nothing");
    mock.shutdown().await;

    let failed: (String, String, Option<String>) = sqlx::query_as(
        "SELECT action, outcome, reason FROM automation_audit_log WHERE id = 'custom:text:result:161'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        failed,
        (
            "command.run".to_owned(),
            "failed".to_owned(),
            Some("args_too_long".to_owned())
        )
    );
    pool.close().await;
}
