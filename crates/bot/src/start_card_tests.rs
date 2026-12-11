use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use two_bot_core::{CommandDefinition, InteractionRouter, RouterGates};
use two_bot_discord::executor::ActionExecutor;

use super::*;
use crate::discord_test_common::{MockRest, ScriptedResponse};

const BOT: u64 = 77;

fn all_on() -> RouterGates {
    RouterGates {
        configured_guild: Some(2222),
        scorecard: true,
        automations: true,
        announcements: true,
        moderation: true,
        voice: true,
        voice_assistant: true,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    }
}

fn published() -> Vec<CommandDefinition> {
    InteractionRouter::new(all_on())
        .publish_set(&[])
        .expect("registry")
}

fn listed(card: &str) -> Vec<&str> {
    let lines: Vec<&str> = card.lines().collect();
    lines[1..lines.len() - 1]
        .iter()
        .flat_map(|line| line.split('`').skip(1).step_by(2))
        .filter_map(|t| t.strip_prefix('/'))
        .filter(|t| !t.is_empty())
        .collect()
}

/// Drift: the card is a pure function of the published registry.
#[test]
fn card_lists_only_published_member_commands() {
    let mut defs = published();
    defs.push(CommandDefinition::new("faq", "A custom row"));
    defs.push(two_bot_core::commands::game_price_command());
    let card = render(&defs);
    let names = listed(&card);
    assert!(names.len() > 5, "card lost its commands: {card}");
    for name in &names {
        let def = defs.iter().find(|d| d.name == *name);
        let def = def.unwrap_or_else(|| panic!("/{name} is not published"));
        assert!(def.default_member_permissions.is_none(), "/{name} is gated");
    }
    for def in &defs {
        let on_card = names.contains(&def.name.as_str());
        let member = def.default_member_permissions.is_none() && def.name != "faq";
        assert_eq!(on_card, member, "/{} card membership drifted", def.name);
    }
    // An unpublished command never appears, however it is spelled.
    let trimmed: Vec<_> = defs.iter().filter(|d| d.name != "rsvp").cloned().collect();
    assert!(!listed(&render(&trimmed)).contains(&"rsvp"));
    assert!(listed(&card).contains(&"rsvp"));
    assert!(
        names.contains(&"game-price"),
        "optional builtin missing: {card}"
    );
}

#[test]
fn card_stays_within_eight_lines_and_one_message() {
    let real = render(&published());
    assert!(real.lines().count() <= MAX_LINES, "{real}");
    let many: Vec<String> = (0..400).map(|n| format!("command-number-{n}")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let big = render_names(&refs);
    assert_eq!(big.lines().count(), MAX_LINES, "{big}");
    assert!(big.encode_utf16().count() <= 2000);
    assert!(big.contains("more: type `/` to browse"));
    let visible = big.matches("`/command-number-").count();
    let more: usize = big
        .split("+")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .expect("more count");
    assert_eq!(visible + more, many.len(), "{big}");
    let empty = render_names(&[]);
    assert_eq!(empty.lines().count(), 2);
}

fn staging_channel() -> String {
    use two_bot_core::backup::guild_config::{STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID};
    let id = |raw: &str| raw.parse::<u64>().expect("fixture id");
    let (guild, app) = (id(TWO_STAGING_GUILD_ID), id(STAGING_BOT_APPLICATION_ID));
    configured_channel(Some("12"), guild, app).expect("staging may post")
}

struct Channel {
    messages: Mutex<Vec<Value>>,
}

async fn mock(channel: Arc<Channel>) -> MockRest {
    MockRest::with_responder(move |request| {
        let mut messages = channel.messages.lock().expect("messages");
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", path) if path.starts_with("/api/v10/channels/12/messages") => {
                ScriptedResponse::json(200, Value::Array(messages.clone()))
            }
            ("POST", "/api/v10/channels/12/messages") => {
                let body: Value = serde_json::from_slice(&request.body).expect("json");
                assert_eq!(body["nonce"], "sc:12");
                assert_eq!(body["allowed_mentions"]["parse"], json!([]));
                messages.insert(
                    0,
                    json!({"id":"98","author":{"id":BOT.to_string()},"content":body["content"]}),
                );
                ScriptedResponse::json(201, json!({"id":"98"}))
            }
            ("PATCH", "/api/v10/channels/12/messages/98") => {
                let body: Value = serde_json::from_slice(&request.body).expect("json");
                messages[0]["content"] = body["content"].clone();
                ScriptedResponse::json(200, json!({"id":"98"}))
            }
            _ => ScriptedResponse::status(500),
        }
    })
    .await
}

fn count(mock: &MockRest, method: &str) -> usize {
    mock.requests()
        .iter()
        .filter(|r| r.method == method)
        .count()
}

#[tokio::test]
async fn first_publish_posts_once_then_each_change_costs_one_edit() {
    crate::gateway::ensure_crypto_provider();
    let channel = Arc::new(Channel {
        messages: Mutex::new(vec![
            json!({"id":"99","author":{"id":"5"},"content":"**TWO quick start** forged"}),
        ]),
    });
    let mock = mock(channel).await;
    let executor =
        ActionExecutor::with_proxy("start-card-fixture".into(), Some(mock.origin())).expect("rest");
    let defs = published();
    // The channel comes through the configured-channel parser, as in production.
    let channel_id = staging_channel();
    let channel_id = channel_id.as_str();

    assert_eq!(
        sync(&executor, channel_id, BOT, &defs).await.ok(),
        Some(Outcome::Posted)
    );
    for _ in 0..3 {
        // Repeat publishes of the same registry: no post, no edit.
        let again = sync(&executor, channel_id, BOT, &defs).await;
        assert_eq!(again.ok(), Some(Outcome::Unchanged));
    }
    assert_eq!((count(&mock, "POST"), count(&mock, "PATCH")), (1, 0));

    let fewer: Vec<_> = defs.iter().filter(|d| d.name != "rsvp").cloned().collect();
    assert_eq!(
        sync(&executor, channel_id, BOT, &fewer).await.ok(),
        Some(Outcome::Edited)
    );
    assert_eq!((count(&mock, "POST"), count(&mock, "PATCH")), (1, 1));
    mock.shutdown().await;
}

#[test]
fn off_by_default_and_fenced_by_identity() {
    use two_bot_core::backup::guild_config::{
        LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID, STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID,
    };
    let id = |raw: &str| raw.parse::<u64>().expect("fixture id");
    let (guild, app) = (id(TWO_STAGING_GUILD_ID), id(STAGING_BOT_APPLICATION_ID));
    assert_eq!(configured_channel(None, guild, app), None);
    for bad in ["", "0", "-1", "start-here"] {
        assert_eq!(configured_channel(Some(bad), guild, app), None, "{bad}");
    }
    assert_eq!(
        configured_channel(Some("12"), guild, app).as_deref(),
        Some("12")
    );
    let live = (id(LIVE_GUILD_ID), id(LIVE_BOT_APPLICATION_ID));
    assert_eq!(configured_channel(Some("12"), live.0, live.1), None);
    assert_eq!(configured_channel(Some("12"), 5, app), None);
}
