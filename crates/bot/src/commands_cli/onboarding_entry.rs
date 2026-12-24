use serde_json::{json, Value};
use two_bot_core::backup::guild_config::{
    LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID, STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID,
};
use two_bot_core::onboarding::START_BUTTON_ID;

use super::{executor, snowflake, HashMap, USAGE};

pub(super) async fn dispatch(
    args: &[String],
    vars: &HashMap<String, String>,
) -> Result<(), String> {
    let [channel, apply, flags @ ..] = args else {
        return Err(USAGE.to_owned());
    };
    let channel = snowflake(Some(channel), "CHANNEL_ID")?.to_string();
    let guild = vars.get("GUILD_ID").map_or("", String::as_str);
    let app = match (guild, apply.as_str(), flags) {
        (LIVE_GUILD_ID, "--apply", [flag]) if flag == "--allow-live-guild" => {
            LIVE_BOT_APPLICATION_ID
        }
        (TWO_STAGING_GUILD_ID, "--apply", []) => STAGING_BOT_APPLICATION_ID,
        _ => return Err(USAGE.to_owned()),
    };
    let exec = executor(vars.get("DISCORD_TOKEN").map_or("", String::as_str), vars).await?;
    let identity = exec
        .get_json_strict("/users/@me", two_bot_discord::LanePolicy::FailFast)
        .await
        .ok()
        .flatten();
    if !identity.is_some_and(|user| user["id"] == app && user["bot"].as_bool() == Some(true)) {
        return Err("Could not verify the bot identity for this guild.".to_owned());
    }
    let target = exec
        .fetch_channel_document(&channel)
        .await
        .map_err(|_| "Could not verify the start channel.")?;
    if target["id"].as_str() != Some(channel.as_str())
        || target["guild_id"].as_str() != Some(guild)
        || target["type"].as_u64() != Some(0)
        || target["name"].as_str() != Some("start-here")
    {
        return Err("CHANNEL_ID must identify #start-here in the selected TWO guild.".to_owned());
    }
    let recent = exec
        .fetch_channel_messages(&channel, None, 100)
        .await
        .map_err(|_| "Could not check for a recent entry.")?;
    let message = if let Some(id) = recent.iter().find_map(|message| entry_id(message, app)) {
        id.to_owned()
    } else {
        let components = [json!({"type":1,"components":[{
            "type":2,"style":1,"label":"Open onboarding","custom_id":START_BUTTON_ID
        }]})];
        let content = "Missed the welcome? Open your private onboarding picker to get started.";
        exec.post_message_with_components(&channel, content, &components, &format!("onb:{channel}"))
            .await
            .map_err(|_| "Could not confirm the post. Inspect #start-here before retrying.")?
    };
    println!("Pin this entry: https://discord.com/channels/{guild}/{channel}/{message}");
    Ok(())
}

fn entry_id<'a>(message: &'a Value, app: &str) -> Option<&'a str> {
    if message["author"]["id"].as_str() != Some(app)
        || message["components"][0]["components"][0]["custom_id"].as_str() != Some(START_BUTTON_ID)
    {
        return None;
    }
    message["id"]
        .as_str()
        .filter(|id| snowflake(Some(id), "message ID").is_ok())
}

#[cfg(test)]
#[tokio::test]
async fn publisher_verifies_target_and_reuses_the_existing_post() {
    use crate::discord_test_common::{MockRest, ScriptedResponse};
    use std::sync::atomic::{AtomicBool, Ordering};

    const RECENT_MESSAGES: &str = "/api/v10/channels/12/messages?limit=100";
    crate::gateway::ensure_crypto_provider();
    let posted = AtomicBool::new(false);
    let guild = TWO_STAGING_GUILD_ID;
    let app = STAGING_BOT_APPLICATION_ID;
    let mock = MockRest::with_responder(move |request| {
        let path = request.path.as_str();
        let body = match (request.method.as_str(), path) {
            ("GET", "/api/v10/users/@me") => json!({"bot": true, "id": app}),
            ("GET", "/api/v10/channels/12" | "/api/v10/channels/13") => {
                let id = if path.ends_with("/12") { "12" } else { "13" };
                let name = if id == "12" { "start-here" } else { "general" };
                json!({"id":id,"guild_id":guild,"type":0,"name":name})
            }
            ("GET", RECENT_MESSAGES) if !posted.load(Ordering::Relaxed) => json!([]),
            ("GET", RECENT_MESSAGES) => json!([{"id":"98","author":{"id":app},
                "components":[{"components":[{"custom_id":START_BUTTON_ID}]}]}]),
            ("POST", "/api/v10/channels/12/messages") => {
                assert!(!posted.swap(true, Ordering::Relaxed));
                let body: Value =
                    serde_json::from_slice(&request.body).expect("publisher sends JSON");
                let button = &body["components"][0]["components"][0];
                assert_eq!(button["custom_id"], START_BUTTON_ID);
                assert_eq!(body["allowed_mentions"]["parse"], json!([]));
                assert_eq!(body["nonce"], "onb:12");
                assert_eq!(body["enforce_nonce"], true);
                return ScriptedResponse::json(201, json!({"id":"98"}));
            }
            _ => return ScriptedResponse::status(500),
        };
        ScriptedResponse::json(200, body)
    })
    .await;
    let vars = HashMap::from([
        ("GUILD_ID".to_owned(), guild.to_owned()),
        ("DISCORD_TOKEN".to_owned(), "onboarding-fixture".to_owned()),
        ("DISCORD_API_BASE".to_owned(), mock.origin()),
    ]);
    let refusal = dispatch(&["13".into(), "--apply".into()], &vars).await;
    assert!(matches!(refusal, Err(error) if error.starts_with("CHANNEL_ID ")));
    let apply = ["12".into(), "--apply".into()];
    assert_eq!(dispatch(&apply, &vars).await, Ok(()));
    assert_eq!(dispatch(&apply, &vars).await, Ok(()));
}
