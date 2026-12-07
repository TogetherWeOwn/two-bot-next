#![cfg(feature = "db")]

//! Acceptance: a custom-command slash lookup outage gets one bounded,
//! fixed-text, ephemeral availability reply; gated inputs stay silent.
//!
//! Contract (slash surface only; prefix text triggers cannot be ephemeral and
//! keep their existing silent behavior):
//!
//! - In scope (configured guild, automations on, non-builtin, non-management
//!   slash) with a failed definition lookup — immediate SQL/pool error or a
//!   lookup pending past the 750 ms budget — the runtime answers the
//!   interaction exactly once with [`AVAILABILITY_REPLY`]: an immediate
//!   type-4 callback, ephemeral, mention-suppressed, generic fixed text. The
//!   call is owned (`Ok(true)`), so the gateway never falls through to a
//!   second handler. No cached or guessed definition executes: no defer, no
//!   PATCH edit, no registry PUT. The reply lands inside the existing
//!   receipt budget ([`RECEIPT_ADMISSION_BUDGET_MS`]), leaving margin below
//!   Discord's three-second acknowledgement deadline.
//! - Out of scope stays silent with no database or Discord I/O: foreign app
//!   or guild, missing guild, builtin names, non-slash payloads, and — even
//!   when the lookup itself fails — a disabled automations gate.
//! - Management permission refusals still precede any lookup.
//!
//! RED on baseline: the lookup error returns before any callback, so the
//! availability tests fail on the missing reply and the gated-outage test
//! fails on the error; the silence/permission controls already pass.

#[allow(dead_code)]
mod common;

use std::sync::Arc;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use twilight_model::{application::interaction::Interaction, id::Id};
use two_bot_core::{InteractionRouter, RouterGates};
use two_bot_discord::{custom_commands::CustomCommandRuntime, ActionExecutor};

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
        ActionExecutor::with_proxy("lookup-outage-fixture".to_owned(), Some(mock.origin()))
            .expect("mock executor"),
        1111,
    )
}

fn slash(id: u64, name: &str, permissions: u64) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "token": "lookup-outage-fixture", "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "2222", "channel": {"id": "4444", "type": 0, "name": "commands"},
        "authorizing_integration_owners": {"0": "2222"}, "entitlements": [],
        "member": {
            "permissions": permissions.to_string(), "roles": [], "joined_at": null,
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null}
        },
        "data": {"id": "5555", "name": name, "type": 1, "options": []}
    }))
    .expect("valid Twilight interaction fixture")
}

fn ping(id: u64) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "1111", "type": 1,
        "token": "lookup-outage-fixture", "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "2222",
        "authorizing_integration_owners": {"0": "2222"}, "entitlements": []
    }))
    .expect("valid Twilight ping fixture")
}

fn test_options() -> PgConnectOptions {
    PgConnectOptions::new()
        .host("agent-testdb")
        .port(5432)
        .username("agent_test")
        .password("")
        .database("agent_test")
        .options([("statement_timeout", "5000ms")])
}

/// A pool that fails every lookup immediately: lazy, then closed before use.
async fn closed_pool() -> sqlx::PgPool {
    let pool = PgPoolOptions::new().connect_lazy_with(test_options());
    pool.close().await;
    pool
}

#[tokio::test]
async fn foreign_and_gated_inputs_stay_silent_without_database_or_discord() {
    let pool = closed_pool().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(pool.clone(), &mock, true);
    // A missed fence fails on the closed pool instead of leaking I/O.
    let mut foreign_app = slash(310, "faq", 0);
    foreign_app.application_id = Id::new(9999);
    let mut foreign_guild = slash(311, "faq", 0);
    foreign_guild.guild_id = Some(Id::new(7777));
    let mut no_guild = slash(312, "faq", 0);
    no_guild.guild_id = None;
    for (label, interaction) in [
        ("foreign app", foreign_app),
        ("foreign guild", foreign_guild),
        ("missing guild", no_guild),
        ("builtin name", slash(313, "rank", 0)),
        ("non-slash payload", ping(314)),
    ] {
        match runtime.handle_interaction(&interaction, None).await {
            Ok(false) => {}
            other => panic!("{label} stays silent and unowned, got {other:?}"),
        }
    }
    assert!(
        mock.requests().is_empty(),
        "gated inputs send nothing and need no database"
    );
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn management_permission_refusals_precede_any_lookup() {
    let pool = closed_pool().await;
    for (enabled, permissions, expected) in [
        (true, 0, "Manage Server"),
        (false, 32, "Automations are disabled"),
    ] {
        let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
        let runtime = runtime(pool.clone(), &mock, enabled);
        match runtime
            .handle_interaction(&slash(330, "command-list", permissions), None)
            .await
        {
            Ok(true) => {}
            other => panic!("permission refusal is owned, got {other:?}"),
        }
        let requests = mock.requests();
        assert_eq!(requests.len(), 1, "{expected}");
        let body: Value = serde_json::from_slice(&requests[0].body).expect("refusal body");
        assert_eq!(body["type"], 4);
        assert_eq!(body["data"]["flags"], 64);
        assert!(
            body["data"]["content"]
                .as_str()
                .expect("refusal content")
                .contains(expected),
            "{expected}"
        );
        mock.shutdown().await;
    }
    pool.close().await;
}
