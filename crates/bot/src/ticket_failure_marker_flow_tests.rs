//! Flow-level regression tests for the ticket failure markers.
//!
//! `on_ticket_interaction` records a failure before the generic retry reply
//! only for operational failures (storage, timeout, lane, REST, missing
//! evidence), never for domain refusals. The other ticket fixtures call the
//! handlers outside a flow, so a dropped or widened marker cannot fail them.
//! These tests run the real component path inside its interaction flow with
//! the production log subscriber and assert what a member and the log see:
//! the exact `Ref:` line on the wire and the `interaction_completed` outcome.

use super::*;
use crate::{
    command_runtime::CommandRuntime,
    discord_test_common::{MockRest, ScriptedResponse},
};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;

fn config() -> TicketConfig {
    TicketConfig {
        guild_id: "100".into(),
        category_id: "200".into(),
        panel_channel_id: "700".into(),
        staff_role_id: "300".into(),
        cooldown_seconds: COOLDOWN_SECONDS,
    }
}

fn commands(pool: PgPool, mock: &MockRest) -> Arc<CommandRuntime> {
    let executor =
        ActionExecutor::with_proxy("ticket-test-token".into(), Some(mock.origin())).unwrap();
    let tickets = Arc::new(
        TicketRuntime::new(
            pool.clone(),
            executor.clone(),
            config(),
            std::collections::HashMap::new(),
        )
        .unwrap(),
    );
    tickets.set_bot_id(400);
    CommandRuntime::with_tickets(pool, executor, tickets)
}

/// A staff claim in channel 600. With `user` absent the member carries no
/// actor, so `execute` fails with `InvalidEvidence` before any store access
/// while authorization (staff role 300) still passes.
fn claim(id: &str, user: bool) -> Interaction {
    let member_user = json!({"id":"501","username":"Staff","discriminator":"0","avatar":null});
    let mut member = json!({
        "roles":["300"], "permissions":"0", "deaf":false, "mute":false, "flags":0
    });
    if user {
        member["user"] = member_user;
    }
    serde_json::from_value(json!({
        "application_id":"400", "attachment_size_limit":10485760,
        "authorizing_integration_owners":{"0":"100"},
        "id":id, "token":"ticket-flow-token", "type":3, "version":1,
        "guild_id":"100",
        "channel":{"id":"600","type":0,"name":"ticket-member","permissions":"0"},
        "data":{"custom_id":TICKET_CLAIM_ID,"component_type":2},
        "member":member
    }))
    .expect("wire-format ticket claim")
}

/// Run `interaction` through its flow with the production subscriber and
/// return the final reply text plus the single `interaction_completed` line.
async fn run_in_flow(
    commands: &CommandRuntime,
    mock: &MockRest,
    interaction: &Interaction,
) -> (String, serde_json::Value) {
    let capture = crate::logging::Capture::default();
    let _default =
        tracing::subscriber::set_default(crate::logging::capture_subscriber(capture.clone()));
    two_bot_discord::flow::in_interaction_flow(interaction, commands.on_interaction(interaction))
        .await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "one defer and one reply edit");
    let body: serde_json::Value = serde_json::from_slice(&requests[1].body).expect("edit body");
    let completed: Vec<_> = capture
        .lines()
        .into_iter()
        .filter(|line| line["msg"] == "interaction_completed")
        .collect();
    assert_eq!(completed.len(), 1, "exactly one completion line");
    (
        body["content"].as_str().unwrap_or_default().to_owned(),
        completed[0].clone(),
    )
}

async fn mock() -> MockRest {
    MockRest::start(
        vec![
            ScriptedResponse::status(204),
            ScriptedResponse::json(200, json!({})),
        ],
        ScriptedResponse::status(500),
    )
    .await
}

/// Missing evidence is an operational failure answered with the generic retry
/// copy: the reply ends with the flow's exact `Ref:` and the flow fails.
#[tokio::test]
async fn ticket_evidence_failure_in_a_flow_shows_its_reference_and_fails_the_flow() {
    let mock = mock().await;
    // A closed pool proves `execute` fails before it touches the store (the
    // decorating lookup afterwards fails fast and is swallowed).
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool");
    pool.close().await;
    let commands = commands(pool, &mock);
    let interaction = claim("811", false);
    let reference = two_bot_core::reference::Reference::from_snowflake(811);

    let (reply, completed) = run_in_flow(&commands, &mock, &interaction).await;

    assert_eq!(
        reply,
        format!("{}\n-# Ref: {reference}", Failure::InvalidEvidence.reply())
    );
    assert_eq!(completed["outcome"], "failed");
    assert_eq!(completed["error_class"], "ticket_action");
    assert_eq!(completed["ref"], reference.to_string());
    mock.shutdown().await;
}

/// A domain refusal is the member's own state, not an outage: the reply keeps
/// its plain copy with no `Ref:` and the flow completes `ok`.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn ticket_domain_refusal_in_a_flow_carries_no_reference() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit test bootstrap URL");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated test database; no credential fallback");
    let mock = mock().await;
    let commands = commands(db.pool().clone(), &mock);
    // Channel 600 tracks no ticket, so the claim is refused as `NoTicket`.
    let interaction = claim("812", true);

    let (reply, completed) = run_in_flow(&commands, &mock, &interaction).await;

    assert_eq!(reply, Failure::NoTicket.reply());
    assert!(!reply.contains("Ref:"), "refusal must not cite a ref");
    assert_eq!(completed["outcome"], "ok");
    assert!(completed.get("error_class").is_none_or(|v| v.is_null()));
    mock.shutdown().await;
    db.close().await.expect("drop own disposable database");
}
