use serde_json::Value;
use two_bot_core::backup::guild_config::{
    LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID, STAGING_BOT_APPLICATION_ID, TWO_STAGING_GUILD_ID,
};
use two_bot_discord::onboarding_messages::{
    start_entry_components, START_BUTTON_ID, START_ENTRY_CONTENT,
};

use super::{executor, guard_guild, snowflake, HashMap, USAGE};

pub(super) async fn dispatch(
    args: &[String],
    vars: &HashMap<String, String>,
) -> Result<(), String> {
    let Some((channel, flags)) = args.split_first() else {
        return Err(USAGE.to_owned());
    };
    let channel = snowflake(Some(channel.as_str()), "CHANNEL_ID")?.to_string();
    let (apply, allow_live) = match flags
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => (false, false),
        ["--allow-live-guild"] => (false, true),
        ["--apply"] => (true, false),
        ["--apply", "--allow-live-guild"] => (true, true),
        _ => return Err(USAGE.to_owned()),
    };
    let (guild, app) = match vars.get("GUILD_ID").map(String::as_str) {
        Some(LIVE_GUILD_ID) => (LIVE_GUILD_ID, LIVE_BOT_APPLICATION_ID),
        Some(TWO_STAGING_GUILD_ID) => (TWO_STAGING_GUILD_ID, STAGING_BOT_APPLICATION_ID),
        _ => return Err("GUILD_ID must identify TWO or TWO Staging.".to_owned()),
    };
    guard_guild(snowflake(Some(guild), "GUILD_ID")?, allow_live)?;
    let exec = executor(vars.get("DISCORD_TOKEN").map_or("", String::as_str), vars).await?;
    let identity = exec
        .get_json_strict("/users/@me")
        .await
        .map_err(|_| "Could not verify the bot identity.")?
        .ok_or("Could not verify the bot identity.")?;
    if identity["id"].as_str() != Some(app) || identity["bot"].as_bool() != Some(true) {
        return Err("The credential does not belong to the bot for this guild.".to_owned());
    }
    let target = exec
        .fetch_channel_document(&channel)
        .await
        .map_err(|_| "Could not verify the start channel.")?;
    if !is_start_channel(&target, guild, &channel) {
        return Err("CHANNEL_ID must identify #start-here in the selected TWO guild.".to_owned());
    }
    let pins = exec
        .fetch_channel_pins(&channel)
        .await
        .map_err(|_| "Could not read the start-channel pins.")?;
    let entries = pins["items"]
        .as_array()
        .ok_or("Could not read the start-channel pins.")?;
    if let Some(message) = entries
        .iter()
        .find_map(|pin| entry_id(&pin["message"], app))
    {
        println!("Pinned entry https://discord.com/channels/{guild}/{channel}/{message}");
        return Ok(());
    }
    if pins["has_more"].as_bool() != Some(false) {
        return Err("Inspect all start-channel pins before publishing another entry.".to_owned());
    }
    let recent = exec
        .fetch_channel_messages(&channel, None, 100)
        .await
        .map_err(|_| "Could not check for a recently posted entry.")?;
    let existing = recent.iter().find_map(|message| entry_id(message, app));
    if !apply {
        println!(
            "Verified #start-here ({channel}). {}",
            if existing.is_some() {
                "The existing entry can be pinned with --apply."
            } else {
                "Use --apply to post and pin the entry."
            }
        );
        return Ok(());
    }
    let message = if let Some(id) = existing {
        id.to_owned()
    } else {
        let components = start_entry_components()
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "Could not build the onboarding button.")?;
        // Discord uses this request key to deduplicate concurrent posts to the same channel.
        let nonce = format!("onb:{channel}");
        exec.post_message_with_components(&channel, START_ENTRY_CONTENT, &components, &nonce)
            .await
            .map_err(|_| "Could not confirm the post. Inspect #start-here before retrying.")?
    };
    let link = format!("https://discord.com/channels/{guild}/{channel}/{message}");
    exec.pin_message(&channel, &message)
        .await
        .map_err(|_| format!("Could not confirm the pin. Inspect this existing entry: {link}"))?;
    println!("Pinned entry {link}");
    Ok(())
}

fn is_start_channel(target: &Value, guild: &str, channel: &str) -> bool {
    target["id"].as_str() == Some(channel)
        && target["guild_id"].as_str() == Some(guild)
        && target["type"].as_u64() == Some(0)
        && target["name"].as_str() == Some("start-here")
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
mod tests {
    use super::*;
    use crate::discord_test_common::{MockRest, ScriptedResponse};
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn publisher_verifies_target_and_reuses_the_existing_pin() {
        crate::gateway::ensure_crypto_provider();
        let phase = Arc::new(AtomicU8::new(0));
        let discord_phase = Arc::clone(&phase);
        let mock = MockRest::with_responder(move |request| {
            let path = request.path.strip_prefix("/api/v10").unwrap();
            let stage = discord_phase.load(Ordering::Relaxed);
            match (request.method.as_str(), path.split('?').next().unwrap()) {
                ("GET", "/users/@me") => ScriptedResponse::json(
                    200,
                    json!({"bot":true,"id": STAGING_BOT_APPLICATION_ID}),
                ),
                ("GET", "/channels/12") => ScriptedResponse::json(
                    200,
                    json!({"id":"12","guild_id":TWO_STAGING_GUILD_ID,"type":0,
                        "name": if stage == 0 { "general" } else { "start-here" }}),
                ),
                ("GET", "/channels/12/messages/pins") => {
                    let items = if stage == 3 {
                        json!([{"message":{"id":"98","author":{"id":STAGING_BOT_APPLICATION_ID},
                            "components":start_entry_components()}}])
                    } else {
                        json!([])
                    };
                    ScriptedResponse::json(200, json!({"items":items,"has_more":false}))
                }
                ("GET", "/channels/12/messages") => ScriptedResponse::json(200, json!([])),
                ("POST", "/channels/12/messages") => {
                    assert_eq!(stage, 2);
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(
                        body["components"][0]["components"][0]["custom_id"],
                        START_BUTTON_ID
                    );
                    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
                    assert_eq!(body["nonce"], "onb:12");
                    assert_eq!(body["enforce_nonce"], true);
                    ScriptedResponse::json(201, json!({"id":"98"}))
                }
                ("PUT", "/channels/12/messages/pins/98") => {
                    assert_eq!(stage, 2);
                    discord_phase.store(3, Ordering::Relaxed);
                    ScriptedResponse::status(204)
                }
                _ => panic!("unexpected publisher request: {} {path}", request.method),
            }
        })
        .await;
        let vars = HashMap::from([
            ("GUILD_ID".to_owned(), TWO_STAGING_GUILD_ID.to_owned()),
            ("DISCORD_TOKEN".to_owned(), "onboarding-fixture".to_owned()),
            ("DISCORD_API_BASE".to_owned(), mock.origin()),
        ]);
        let check = ["12".to_owned()];
        let apply = ["12".to_owned(), "--apply".to_owned()];
        assert!(dispatch(&apply, &vars).await.is_err());
        phase.store(1, Ordering::Relaxed);
        dispatch(&check, &vars).await.unwrap();
        phase.store(2, Ordering::Relaxed);
        dispatch(&apply, &vars).await.unwrap();
        dispatch(&apply, &vars).await.unwrap();
        assert_eq!(phase.load(Ordering::Relaxed), 3);
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|request| request.method == "POST")
                .count(),
            1
        );
        assert_eq!(
            mock.requests()
                .iter()
                .filter(|request| request.method == "PUT")
                .count(),
            1
        );
    }
}
