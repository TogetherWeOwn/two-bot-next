//! Protected real-dispatch companion: no test-only router or handler clone.
//! A closed pool forbids SQL. Loopback REST records every private/public effect.
#![cfg(test)]

use super::*;
use serde_json::Value;

fn preview_input() -> Interaction {
    slash(
        "schedule",
        Some(CHANNEL),
        vec![
            option(
                "body",
                CommandOptionValue::String("proposed practice".into()),
            ),
            option("in-minutes", CommandOptionValue::Integer(10)),
            option("preview", CommandOptionValue::Boolean(true)),
        ],
    )
}

async fn closed_preview_runtime(
    router_gates: RouterGates,
    activated: bool,
    origin: String,
) -> Arc<CommandRuntime> {
    crate::gateway::ensure_crypto_provider();
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
    pool.close().await;
    CommandRuntime::new(
        pool,
        executor_at(origin),
        router_with_commands(router_gates),
        GUILD,
        activated,
    )
}

#[tokio::test]
async fn control_preview_keeps_staff_feature_activation_and_guild_fences() {
    for denied in ["staff", "feature", "dm", "foreign-guild"] {
        let (mock, origin) = MockRest::start(Vec::new()).await;
        let runtime = closed_preview_runtime(
            gates(denied != "feature", false),
            denied != "feature",
            origin,
        )
        .await;
        let mut input = preview_input();
        match denied {
            "staff" => {
                input.member.as_mut().expect("member").permissions = Some(Permissions::empty())
            }
            "dm" => set_guild(&mut input, None),
            "foreign-guild" => set_guild(&mut input, Some(Id::new(9999))),
            _ => {}
        }
        runtime.on_interaction(&input).await;
        let requests = mock.requests();
        mock.shutdown().await;
        if denied == "foreign-guild" || denied == "dm" {
            assert!(requests.is_empty(), "guild fence stays silent for {denied}");
            continue;
        }
        assert_eq!(
            requests.len(),
            1,
            "{denied}: refusal before any deferred handler or public effect"
        );
        let reply: Value = serde_json::from_slice(&requests[0].body).expect("refusal");
        assert_eq!(reply["type"], 4);
        assert_eq!(reply["data"]["flags"], 64);
        let text = reply["data"]["content"].as_str().expect("refusal content");
        assert!(!text.contains("Preview — not scheduled"));
        if denied == "staff" {
            assert_eq!(text, MANAGE_SERVER_REQUIRED);
        }
        if denied == "feature" {
            assert_eq!(text, AUTOMATIONS_DISABLED_REPLY);
        }
    }
}
