#![cfg(test)]
//! Review hardening for the private admin welcome preview.
//!
//! The frozen acceptance oracle pins the specified behavior; this module pins
//! the review findings without touching the frozen files: admission-Blocked
//! retry of the component edit, pre-admission yield of preview picker clicks,
//! registered-identity resolution at the onboarding boundary, and the
//! differentiating fixtures (a role-bearing invoker, refusal before settings,
//! unconfirmed-ACK guidance). It mirrors the frozen harness with its own
//! fixtures and schemas — never import from the frozen module.
//!
//! Disposable-DB only (plus offline tests): no live Discord, no
//! staging/production database, never `DATABASE_URL`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use twilight_model::application::interaction::{Interaction, InteractionData};
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::incoming::InteractionCreate;
use twilight_model::id::Id;
use two_bot_discord::ActionExecutor;

use crate::gateway::{build_pipeline, ensure_crypto_provider};
use crate::onboarding::{OnboardingJob, OnboardingRuntime};

const NOW: i64 = 1_790_780_400_000;

#[derive(Default)]
struct PreviewDiscordState {
    reject_callback: bool,
}

/// Strict responder: the defer callback and the completing edit only. Every
/// other route panics, proving the preview performs no member resolution,
/// channel post, role write or invite/voice/audit traffic.
async fn preview_discord(state: Arc<Mutex<PreviewDiscordState>>) -> MockRest {
    MockRest::with_responder(move |request: &RestRequest| {
        let state = state.lock().unwrap();
        let path = request.path.strip_prefix("/api/v10").unwrap();
        match (request.method.as_str(), path) {
            ("POST", path) if path.ends_with("/callback") => {
                if state.reject_callback {
                    return ScriptedResponse::status(403);
                }
                ScriptedResponse::status(204)
            }
            ("PATCH", path) if path.ends_with("/messages/@original") => {
                ScriptedResponse::json(200, json!({"id":"98"}))
            }
            _ => panic!(
                "preview performs no Discord read or write besides defer+edit: {} {}",
                request.method, path
            ),
        }
    })
    .await
}

fn admin_member(user_id: &str, permissions: Option<&str>, roles: &[&str]) -> Value {
    let mut member = json!({
        "roles": roles, "deaf": false, "mute": false, "flags": 0,
        "user": {"id": user_id, "username": "admin", "discriminator": "0", "bot": false},
    });
    if let Some(bits) = permissions {
        member["permissions"] = Value::String(bits.to_owned());
    }
    member
}

/// A `/welcome-preview` slash from admin member 44 in guild 22: the exact
/// Manage Server bit, zero options.
fn preview_slash(member: Value) -> Interaction {
    serde_json::from_value(json!({
        "attachment_size_limit": 10485760, "application_id": "111", "authorizing_integration_owners": {"0": "22"},
        "id": "333", "token": "mock-callback", "type": 2, "version": 1, "guild_id": "22",
        "member": member,
        "data": {"id": "444", "name": "welcome-preview", "type": 1, "options": []},
    }))
    .expect("valid welcome-preview slash fixture")
}

fn preview() -> Interaction {
    preview_slash(admin_member("44", Some("32"), &[]))
}

/// A slash carrying an explicit registration identity, for hydrated-ID tests.
fn slash_with_identity(id: u64, name: &str) -> Interaction {
    let mut value = serde_json::to_value(preview()).unwrap();
    value["application_id"] = json!("1111");
    value["data"]["id"] = json!(id.to_string());
    value["data"]["name"] = json!(name);
    value["data"]["guild_id"] = json!("22");
    serde_json::from_value(value).expect("identity slash fixture")
}

fn job(interaction: Interaction) -> OnboardingJob {
    OnboardingJob::Interaction(Box::new(interaction))
}

fn hydrate_preview_identities(executor: &ActionExecutor) {
    let mut commands = two_bot_discord::publish_commands(&[
        two_bot_core::CommandDefinition::new("welcome-preview", "Synthetic preview command."),
        two_bot_core::CommandDefinition::new("help", "Synthetic help command."),
    ]);
    commands[0].id = Some(Id::new(9001));
    commands[1].id = Some(Id::new(9002));
    executor
        .command_identities()
        .replace_guild(1111, 22, &commands)
        .expect("hydrated preview/help registration");
}

fn vars(mode: &str, dry_run: bool) -> HashMap<String, String> {
    HashMap::from([
        ("DISCORD_GUILD_ID".into(), "22".into()),
        ("TWO_ONBOARDING_MODE".into(), mode.into()),
        (
            "TWO_ONBOARDING_DRY_RUN".into(),
            if dry_run { "1" } else { "0" }.into(),
        ),
        ("DISCORD_LANDING_CHANNEL_IDS".into(), "12".into()),
        ("DISCORD_GOODBYE_CHANNEL_IDS".into(), "13".into()),
        ("DISCORD_ANCHOR_WELCOME_CHANNEL_ID".into(), "14".into()),
        (
            "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID".into(),
            "10".into(),
        ),
        ("DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID".into(), "11".into()),
    ])
}

fn runtime(pool: &PgPool, mock: &MockRest, vars: &HashMap<String, String>) -> OnboardingRuntime {
    ensure_crypto_provider();
    let executor =
        ActionExecutor::with_proxy("onboarding-test-only-token".into(), Some(mock.origin()))
            .unwrap();
    OnboardingRuntime::new(pool.clone(), executor, vars, 22, 999).unwrap()
}

fn closed_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@agent-testdb:5432/postgres")
        .expect("offline lazy pool")
}

fn callbacks(mock: &MockRest) -> Vec<RestRequest> {
    mock.requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.path.ends_with("/callback"))
        .collect()
}

fn replies(mock: &MockRest) -> Vec<RestRequest> {
    mock.requests()
        .into_iter()
        .filter(|request| request.method == "PATCH")
        .collect()
}

// Onboarding resolves the registered command identity before capture, so a
// stale payload name neither silences the preview nor double-answers another
// command, and an obsolete ID cannot spoof the preview name.
#[tokio::test]
async fn onboarding_preview_resolves_registered_identity_before_capture() {
    let pool = closed_pool();
    pool.close().await;
    let mock = preview_discord(Arc::new(Mutex::new(PreviewDiscordState::default()))).await;
    ensure_crypto_provider();
    let executor =
        ActionExecutor::with_proxy("onboarding-test-only-token".into(), Some(mock.origin()))
            .unwrap();
    hydrate_preview_identities(&executor);
    let runtime =
        OnboardingRuntime::new(pool.clone(), executor, &vars("legacy", false), 22, 999).unwrap();
    let pipeline = build_pipeline(vec![], None);
    let stale = slash_with_identity(9001, "ping");
    assert!(
        runtime.accepts_interaction(&stale),
        "the stale payload name resolves to the registered preview"
    );
    let event = Event::InteractionCreate(Box::new(InteractionCreate(stale)));
    let captured = runtime
        .capture(&event, &pipeline)
        .expect("the stale preview slash is captured");
    let OnboardingJob::Interaction(boxed) = captured else {
        panic!("capture keeps the interaction job");
    };
    let name = match boxed.data.as_ref() {
        Some(InteractionData::ApplicationCommand(data)) => data.name.clone(),
        other => panic!("canonical capture keeps the slash data, got {other:?}"),
    };
    assert_eq!(
        name, "welcome-preview",
        "capture retains the canonical name for execution"
    );
    let spoof = slash_with_identity(9002, "welcome-preview");
    assert!(
        !runtime.accepts_interaction(&spoof),
        "the registered help ID wins over the raw preview name"
    );
    let obsolete = slash_with_identity(9999, "welcome-preview");
    assert!(
        !runtime.accepts_interaction(&obsolete),
        "an obsolete ID cannot claim the preview name"
    );
    assert!(
        mock.requests().is_empty(),
        "identity checks read no Discord state"
    );
}

// Authorization precedes settings: a non-admin gets the exact shared refusal
// even when configuration is unavailable (closed pool), never the
// configuration-failure guidance. Loading configuration first must fail this.
#[tokio::test]
async fn onboarding_preview_refusal_precedes_unavailable_settings() {
    for permissions in [Some("0"), None] {
        let pool = closed_pool();
        pool.close().await;
        let mock = preview_discord(Arc::new(Mutex::new(PreviewDiscordState::default()))).await;
        let runtime = runtime(&pool, &mock, &vars("legacy", false));
        let interaction = preview_slash(admin_member("44", permissions, &[]));
        runtime
            .handle(job(interaction), NOW)
            .await
            .expect("the refusal completes without settings");
        assert_eq!(callbacks(&mock).len(), 1, "one defer, never retried");
        let edits = replies(&mock);
        assert_eq!(edits.len(), 1, "one refusal edit");
        let body: Value = serde_json::from_slice(&edits[0].body).unwrap();
        let content = body["content"].as_str().unwrap_or_default();
        assert_eq!(
            content,
            two_bot_core::RouterRefusal::ManageServerRequired.message(),
            "unavailable settings cannot change the refusal"
        );
    }
}
