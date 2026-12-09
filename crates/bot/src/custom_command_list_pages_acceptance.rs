//! Protected acceptance: real gateway dispatch -> option decoder -> store ->
//! renderer -> loopback REST. Only a disposable test database is used. These
//! tests run in the existing unit/binary CI lane, without new ignored targets.

#![cfg(test)]

use super::*;
use std::collections::HashMap;
use two_bot_testsupport::TestDatabase;

#[allow(dead_code)]
async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit disposable test bootstrap");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database; no application credential fallback")
}

async fn dispatch(pool: PgPool, interaction: Interaction, automations: bool) -> Vec<RestRequest> {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = CommandRuntime::new(
        pool,
        executor_at(origin),
        router_with_commands(gates(automations, false)),
        GUILD,
        automations,
    );
    let guard = runtime.dispatch_guard();
    runtime.initialize_custom_commands_for_test(
        crate::gateway_commands::GatewayCommandConfig::from_map_for_activation(
            GUILD,
            &HashMap::from([(
                "TWO_AUTOMATIONS".to_owned(),
                if automations { "1" } else { "0" }.to_owned(),
            )]),
            false,
        )
        .expect("test gateway configuration"),
    );
    assert!(
        runtime.dispatch(&interaction_event(interaction)),
        "gateway admits request"
    );
    wait_for(
        || (0..6).all(|lane| runtime.lane_in_flight(lane) == 0),
        "command-list gateway work settles",
    )
    .await;
    let requests = mock.requests();
    drop(guard);
    drop(runtime);
    mock.shutdown().await;
    requests
}

fn interaction(options: Vec<CommandDataOption>) -> Interaction {
    slash("command-list", Some(CHANNEL), options)
}

fn page(value: i64) -> Vec<CommandDataOption> {
    vec![option("page", CommandOptionValue::Integer(value))]
}

fn reply(requests: &[RestRequest]) -> String {
    let callbacks: Vec<_> = requests
        .iter()
        .filter(|r| r.path.ends_with("/callback"))
        .collect();
    assert_eq!(
        callbacks.len(),
        1,
        "one initial acknowledgement: {requests:?}"
    );
    assert_eq!(callbacks[0].method, "POST");
    let initial: serde_json::Value =
        serde_json::from_slice(&callbacks[0].body).expect("callback JSON");
    assert_eq!(
        initial["data"]["flags"], 64,
        "all list results are ephemeral"
    );
    let body = if initial["type"] == 5 {
        assert_eq!(
            requests.len(),
            2,
            "defer + completion, no mutation or second reply"
        );
        assert!(requests[0].path.ends_with("/callback"), "defer comes first");
        assert_eq!(requests[1].method, "PATCH");
        assert!(requests[1].path.ends_with("/messages/@original"));
        serde_json::from_slice::<serde_json::Value>(&requests[1].body).expect("completion JSON")
    } else {
        assert_eq!(initial["type"], 4);
        assert_eq!(requests.len(), 1, "immediate refusal is the only response");
        initial["data"].clone()
    };
    assert_eq!(body["allowed_mentions"]["parse"], serde_json::json!([]));
    let content = body["content"].as_str().expect("human-readable list reply");
    assert!(
        content.encode_utf16().count() <= 2000,
        "entire response budget"
    );
    assert!(
        !content.contains("@everyone"),
        "templates are not list rows"
    );
    content.to_owned()
}

#[tokio::test]
async fn custom_list_acceptance_gateway_keeps_authorization_and_scope_before_store() {
    for (automations, permissions, expected) in [
        (true, Permissions::empty(), MANAGE_SERVER_REQUIRED),
        (false, Permissions::MANAGE_GUILD, AUTOMATIONS_DISABLED_REPLY),
    ] {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("never-used pool; refusal precedes storage");
        let denied = from_member(interaction(page(0)), 88, permissions);
        let result = dispatch(pool, denied, automations).await;
        assert_eq!(
            reply(&result),
            expected,
            "page validation cannot bypass authorization"
        );
    }
    for wrong_application in [false, true] {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .expect("never-used pool");
        let mut foreign = interaction(page(2));
        if wrong_application {
            foreign.application_id = Id::new(9999);
        } else {
            foreign.guild_id = Some(Id::new(9999));
        }
        assert!(
            dispatch(pool, foreign, true).await.is_empty(),
            "foreign scope stays silent"
        );
    }
}
