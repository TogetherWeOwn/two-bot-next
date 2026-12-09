//! Protected acceptance tests: bound ticket component admission before
//! spawning and acknowledge overload.
//!
//! PROTECTED FILE: the paired Builder implements the production bound without
//! editing this file. The only wiring outside it is the
//! `#[cfg(test)] mod ticket_component_admission_acceptance_tests;` line in
//! `main.rs`. Return necessary corrections to the Test Author; never edit.
//!
//! Contract under test (all through the real `CommandRuntime::dispatch`
//! gateway path, `TicketRuntime` + `MockRest` doubles, no database):
//!
//! - Admission is finite, non-waiting and happens before a ticket component
//!   task is spawned: with every admitted defer held pending, a burst above
//!   the bound starts at most [`MAX_TICKET_COMPONENT_IN_FLIGHT`] ticket
//!   executions. Rejected interactions are refused synchronously (dispatch
//!   returns `false`), never queued: after the held defers settle, no
//!   rejected interaction starts, defers, edits or mutates.
//! - Per-member fairness holds before spawning: one member holds at most
//!   [`MAX_TICKET_COMPONENT_PER_MEMBER`] in-flight ticket executions, so a
//!   single-member burst cannot fill the runtime. Another member at available
//!   capacity is still admitted.
//! - An otherwise valid component refused for overload gets exactly one
//!   ephemeral, actionable busy/retry acknowledgement (type 4, ephemeral,
//!   names being busy and retrying) on bounded response capacity. No ticket
//!   row, Discord effect beyond that one callback, duplicate callback or
//!   recovery promise is produced for work never admitted.
//! - Admission is held until the handler actually settles and released on
//!   success, failure, cancellation and shutdown, so later work can run. A
//!   different member can still make progress while one member is held.
//! - Ticket authorization, guild fencing, durable close/recovery semantics and
//!   existing button deadlines are preserved. Human-facing normal
//!   confirmations keep their shape; only overload is explained honestly.
//! - Overload exposes bounded machine-identifiable evidence with no
//!   member/token labels, documented with code and next action where on-call
//!   agents look (`docs/tickets.md`). The evidence substring
//!   [`TICKET_COMPONENT_EVIDENCE_SUBSTRING`] appears in the global metrics
//!   render after refusals, and [`TICKET_COMPONENT_SATURATION_CODE`] plus a
//!   next action appear in the ticket runbook.
//!
//! The Builder may pick any global bound in `1..=MAX_TICKET_COMPONENT_IN_FLIGHT`,
//! any per-member bound in `1..=MAX_TICKET_COMPONENT_PER_MEMBER`, and any busy
//! capacity in `1..=MAX_TICKET_COMPONENT_BUSY_IN_FLIGHT`, and must document
//! the chosen bounds and overload behavior in production code and
//! `docs/tickets.md`. Total concurrent reply calls stay within
//! [`MAX_TICKET_COMPONENT_TOTAL_REPLY_IN_FLIGHT`].
//!
//! Bounds mirror the shared router: the interaction lane is 16, the busy lane
//! is 8, per-member fairness is 3. Ticket work is at least as heavy, so the
//! ceilings match rather than exceed.
//!
//! Offline only: lazy pools never connect, `MockRest` doubles Discord. No
//! staging/production database, no live Discord, no migration, no deploy.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use twilight_model::application::interaction::Interaction;
use two_bot_core::tickets::{TicketAction, TICKET_CLAIM_ID, TICKET_CLOSE_ID, TICKET_OPEN_ID};

use crate::command_runtime::CommandRuntime;
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use crate::ticket_runtime::{TicketConfig, TicketRuntime};

fn ticket_config() -> TicketConfig {
    TicketConfig {
        guild_id: "100".into(),
        category_id: "200".into(),
        panel_channel_id: "700".into(),
        staff_role_id: "300".into(),
        cooldown_seconds: two_bot_core::tickets::COOLDOWN_SECONDS,
    }
}

fn lazy_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool")
}

fn button(
    action: TicketAction,
    actor: u64,
    interaction_id: u64,
    token: &str,
    roles: Vec<&str>,
    permissions: u64,
) -> Interaction {
    let custom_id = match action {
        TicketAction::Open => TICKET_OPEN_ID,
        TicketAction::Claim => TICKET_CLAIM_ID,
        TicketAction::Close => TICKET_CLOSE_ID,
    };
    serde_json::from_value(json!({
        "application_id": "400",
        "attachment_size_limit": 10485760,
        "authorizing_integration_owners": {"0": "100"},
        "id": interaction_id.to_string(),
        "token": token,
        "type": 3,
        "version": 1,
        "guild_id": "100",
        "channel": {"id": "600", "type": 0, "name": "ticket-member", "permissions": "0"},
        "data": {"custom_id": custom_id, "component_type": 2},
        "member": {
            "roles": roles,
            "permissions": permissions.to_string(),
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": actor.to_string(), "username": "Member", "discriminator": "0", "avatar": null}
        }
    }))
    .expect("wire-format ticket interaction")
}

fn open_for(member: u64, index: u64) -> Interaction {
    button(
        TicketAction::Open,
        member,
        100_000 + index,
        &format!("ticket-busy-{member}-{index}"),
        vec![],
        0,
    )
}

fn claim_by(member: u64, index: u64, roles: Vec<&str>, permissions: u64) -> Interaction {
    button(
        TicketAction::Claim,
        member,
        200_000 + index,
        &format!("ticket-claim-{member}-{index}"),
        roles,
        permissions,
    )
}

fn runtime_with_tickets(mock: &MockRest) -> Arc<CommandRuntime> {
    let pool = lazy_pool();
    let executor = two_bot_discord::ActionExecutor::with_proxy(
        "ticket-test-token".into(),
        Some(mock.origin()),
    )
    .expect("mock executor");
    let tickets = Arc::new(
        TicketRuntime::new(
            pool.clone(),
            executor.clone(),
            ticket_config(),
            std::collections::HashMap::new(),
        )
        .expect("ticket runtime"),
    );
    tickets.set_bot_id(400);
    CommandRuntime::with_tickets(pool, executor, tickets)
}

fn callback_type(request: &RestRequest) -> Option<u64> {
    serde_json::from_slice::<Value>(&request.body)
        .ok()
        .and_then(|body| body.get("type")?.as_u64())
}

fn is_callback(request: &RestRequest) -> bool {
    request.method == "POST" && request.path.ends_with("/callback")
}

fn callback_content(request: &RestRequest) -> String {
    serde_json::from_slice::<Value>(&request.body)
        .ok()
        .and_then(|body| {
            body.get("data")?
                .get("content")?
                .as_str()
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

async fn settle_requests(mock: &MockRest) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut stable = 0;
    let mut last = mock.requests().len();
    while stable < 20 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "mock requests never settled: {}",
            mock.requests().len()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
        let now = mock.requests().len();
        if now == last {
            stable += 1;
        } else {
            stable = 0;
            last = now;
        }
    }
}

#[tokio::test]
async fn ticket_component_preserves_authorization_and_routing() {
    let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
    let runtime = runtime_with_tickets(&mock);
    let _guard = runtime.dispatch_guard();

    // Unauthorized claim: staff-only text, immediate type-4, no defer, no
    // edit, no other effect. Green before and after the bound lands.
    runtime.on_interaction(&claim_by(501, 1, vec![], 0)).await;
    // Foreign guild stays silent through the router fence.
    let mut foreign = open_for(502, 2);
    foreign.guild_id = Some(twilight_model::id::Id::new(999));
    runtime.on_interaction(&foreign).await;
    // Single valid open defers ephemerally exactly once. The lazy pool fails
    // the later store step, so the completion edit carries the existing error
    // text; the defer shape is what this control pins.
    runtime.on_interaction(&open_for(500, 3)).await;

    settle_requests(&mock).await;
    let requests = mock.requests();
    let callbacks: Vec<_> = requests.iter().filter(|r| is_callback(r)).collect();
    assert_eq!(
        callbacks.len(),
        2,
        "unauthorized claim (immediate) + valid open (defer); foreign guild silent"
    );
    let unauthorized = requests
        .iter()
        .find(|r| r.path.contains("/ticket-claim-501-1"))
        .expect("unauthorized callback");
    assert_eq!(callback_type(unauthorized), Some(4));
    let content = callback_content(unauthorized);
    assert_eq!(
        content,
        two_bot_core::tickets::TicketError::StaffOnly.to_string(),
        "domain refusals keep their existing member-visible text"
    );
    let defer = requests
        .iter()
        .find(|r| r.path.contains("/ticket-busy-500-3"))
        .expect("valid open defer");
    assert_eq!(callback_type(defer), Some(5));
    let body: Value = serde_json::from_slice(&defer.body).expect("defer JSON");
    assert_eq!(body["data"]["flags"], 64, "defer stays ephemeral");
    assert!(
        requests
            .iter()
            .all(|r| !r.path.contains("ticket-busy-502-2")),
        "foreign-guild router fence stays silent"
    );
    mock.shutdown().await;
}
