//! Protected real shared-command acceptance. REST is loopback; the closed pool
//! makes any new help store dependency fail rather than silently use a database.
#![cfg(test)]

use super::*;
use two_bot_core::CustomCommand;

async fn closed_runtime(
    router_gates: RouterGates,
    origin: String,
    custom: Vec<CustomCommand>,
) -> Arc<CommandRuntime> {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
        .expect("lazy pool never connects");
    pool.close().await;
    let executor =
        ActionExecutor::with_proxy("test-token".into(), Some(origin)).expect("loopback executor");
    let leveling = two_bot_discord::LevelingRuntime::new(
        pool.clone(),
        Arc::new(executor.clone()),
        GUILD,
        two_bot_core::OnboardingGates {
            mode: two_bot_core::OnboardingMode::Legacy,
            dry_run: false,
        },
    );
    let runtime = CommandRuntime::build(
        pool,
        executor,
        router_with_commands(router_gates),
        None,
        leveling,
        GUILD,
        Some(custom),
        None,
        None,
    );
    runtime.set_identity(1111, 1111);
    runtime
}

fn invocation(selector: Option<&str>) -> Interaction {
    let options = selector
        .map(|name| vec![option("command", CommandOptionValue::String(name.into()))])
        .unwrap_or_default();
    let mut interaction = slash("help", Some(CHANNEL), options);
    interaction.member.as_mut().expect("member").permissions = Some(Permissions::empty());
    interaction
}

fn utf16(text: &str) -> usize {
    text.encode_utf16().count()
}

fn message_text(data: &serde_json::Value) -> String {
    let mut sections = vec![];
    if let Some(content) = data["content"].as_str() {
        sections.push(content.to_owned());
    }
    if let Some(embeds) = data["embeds"].as_array() {
        assert!(embeds.len() <= 10);
        let mut units = 0;
        for embed in embeds {
            for (key, bound) in [("title", 256), ("description", 4096)] {
                if let Some(text) = embed[key].as_str() {
                    assert!(utf16(text) <= bound, "embed {key} limit");
                    units += utf16(text);
                    sections.push(text.to_owned());
                }
            }
            if let Some(fields) = embed["fields"].as_array() {
                assert!(fields.len() <= 25);
                for field in fields {
                    for (key, bound) in [("name", 256), ("value", 1024)] {
                        let text = field[key].as_str().expect("field text");
                        assert!(utf16(text) <= bound);
                        units += utf16(text);
                        sections.push(text.into());
                    }
                }
            }
            for (key, field, bound) in [("footer", "text", 2048), ("author", "name", 256)] {
                if let Some(text) = embed[key][field].as_str() {
                    assert!(utf16(text) <= bound);
                    units += utf16(text);
                    sections.push(text.into());
                }
            }
            for key in ["url", "image", "thumbnail", "video", "provider"] {
                assert!(
                    embed.get(key).is_none() || embed[key].is_null(),
                    "help must not activate untrusted external media/links"
                );
            }
        }
        assert!(units <= 6000, "aggregate embed text limit");
    }
    assert!(utf16(data["content"].as_str().unwrap_or("")) <= 2000);
    sections.join("\n")
}

async fn answer(runtime: &Arc<CommandRuntime>, mock: &MockRest, input: Interaction) -> String {
    let before = mock.requests().len();
    tokio::time::timeout(Duration::from_millis(750), runtime.on_interaction(&input))
        .await
        .expect("help cannot wait on a store or remote discovery");
    let requests = mock.requests();
    assert_eq!(requests.len(), before + 1, "only the initial help callback: no GET, republish, execution, audit REST, edit or followup");
    let callback = &requests[before];
    assert_eq!(callback.method, "POST");
    assert!(callback.path.ends_with("/callback"));
    let reply: serde_json::Value = serde_json::from_slice(&callback.body).expect("reply JSON");
    assert_eq!(
        reply["type"], 4,
        "immediate complete acknowledgement, never defer"
    );
    assert_eq!(reply["data"]["flags"], 64, "private help");
    assert_eq!(
        reply["data"]["allowed_mentions"]["parse"],
        serde_json::json!([])
    );
    for key in ["users", "roles"] {
        assert!(reply["data"]["allowed_mentions"][key]
            .as_array()
            .is_none_or(Vec::is_empty));
    }
    message_text(&reply["data"])
}

fn contains(text: &str, tokens: &[&str]) {
    for token in tokens {
        assert!(
            text.to_lowercase().contains(&token.to_lowercase()),
            "missing {token:?}: {text}"
        );
    }
}

async fn published(
    router_gates: RouterGates,
    custom: Vec<CustomCommand>,
) -> (MockRest, Arc<CommandRuntime>) {
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = closed_runtime(router_gates, origin, custom).await;
    runtime
        .publish_registry_checked(Some(1111))
        .await
        .expect("confirmed fixture publication");
    assert!(runtime.published_commands().is_some());
    (mock, runtime)
}

#[tokio::test]
async fn hostile_custom_description_is_inert_and_all_mentions_are_suppressed() {
    let hostile =
        "FAQ @everyone <@123> <@&456> <#789> [click](https://invalid.example/x) **bold** `code`";
    let (mock, runtime) = published(
        gates(true, false),
        vec![CustomCommand {
            name: "faq".into(),
            description: hostile.into(),
            enabled: true,
        }],
    )
    .await;
    let text = answer(&runtime, &mock, invocation(Some("faq"))).await;
    contains(&text, &["FAQ", "bold", "code"]);
    for raw in [
        "<@123>",
        "<@&456>",
        "<#789>",
        "[click](https://invalid.example/x)",
        "**bold**",
        "`code`",
    ] {
        assert!(
            !text.contains(raw),
            "inert custom description, not active markup: {text}"
        );
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn control_wrong_guild_or_dm_cannot_discover_details() {
    let (mock, runtime) = published(gates(false, false), vec![]).await;
    let before = mock.requests().len();
    let mut wrong = invocation(Some("rank"));
    wrong.guild_id = Some(Id::new(9999));
    runtime.on_interaction(&wrong).await;
    let mut dm = invocation(Some("rank"));
    dm.guild_id = None;
    dm.member = None;
    runtime.on_interaction(&dm).await;
    assert_eq!(
        mock.requests().len(),
        before,
        "existing guild availability fence"
    );
    mock.shutdown().await;
}
