use super::*;
use crate::activation::fixtures::LIVE_TOKEN;
use serde_json::{json, Value};
use twilight_model::channel::ChannelType;
use two_bot_core::backup::guild_config::{LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID as HOME};
use two_bot_core::router::MOD_PREFLIGHT_COMMAND;

const STAFF: u64 = 88;
const BOT: u64 = 99;

fn invocation() -> Interaction {
    let mut event = from_member(
        slash(MOD_PREFLIGHT_COMMAND, Some(CHANNEL), Vec::new()),
        STAFF,
        Permissions::MODERATE_MEMBERS | Permissions::VIEW_CHANNEL | Permissions::USE_SLASH_COMMANDS,
    );
    event.application_id = Id::new(LIVE_BOT_APPLICATION_ID.parse().expect("application ID"));
    set_guild(&mut event, Some(Id::new(HOME.parse().expect("guild ID"))));
    event.channel.as_mut().expect("channel").guild_id = event.guild_id;
    event
}

fn evidence() -> [Value; 5] {
    let bot_permissions = Permissions::VIEW_CHANNEL
        | Permissions::READ_MESSAGE_HISTORY
        | Permissions::MANAGE_MESSAGES
        | Permissions::MANAGE_CHANNELS;
    [
        json!({"id":HOME,"owner_id":"55","roles":[
            {"id":HOME,"position":0,"permissions":Permissions::VIEW_CHANNEL.bits().to_string()},
            {"id":"33","position":1,"permissions":(Permissions::MODERATE_MEMBERS | Permissions::USE_SLASH_COMMANDS).bits().to_string()},
            {"id":"34","position":2,"permissions":bot_permissions.bits().to_string()}
        ]}),
        json!({"user":{"id":STAFF.to_string()},"roles":["33"],"communication_disabled_until":null}),
        json!({"id":BOT.to_string(),"bot":true}),
        json!({"user":{"id":BOT.to_string(),"bot":true},"roles":["34"]}),
        json!({"id":CHANNEL.to_string(),"guild_id":HOME,"type":0,"permission_overwrites":[]}),
    ]
}

fn deny(user: u64, bits: Permissions) -> Value {
    json!({"id":user.to_string(),"type":1,"allow":"0","deny":bits.bits().to_string()})
}

async fn invoke(
    event: &Interaction,
    docs: impl IntoIterator<Item = Value>,
) -> (String, Vec<RestRequest>) {
    invoke_script(event, docs.into_iter().map(scripted_json)).await
}

async fn invoke_script(
    event: &Interaction,
    reads: impl IntoIterator<Item = RestResponse>,
) -> (String, Vec<RestRequest>) {
    let mut script = vec![RestResponse::status(200)];
    script.extend(reads);
    let (mock, origin) = MockRest::start_script(script).await;
    activation_runtime(HOME.parse().expect("guild ID"), LIVE_TOKEN, origin)
        .on_interaction(event)
        .await;
    let calls = mock.requests();
    mock.shutdown().await;
    let ack = callback_json(&calls[0]);
    assert_eq!(ack["data"]["flags"], 64);
    assert_eq!(calls[0].method, "POST");
    assert!(calls[0].path.ends_with("/callback"));
    let text = if ack["type"] == 5 {
        let last = calls.last().expect("ephemeral completion");
        assert_eq!(last.method, "PATCH");
        assert!(last.path.ends_with("/messages/@original"));
        let edit: Value = serde_json::from_slice(&last.body).expect("edit JSON");
        assert_eq!(edit["allowed_mentions"]["parse"], json!([]));
        assert!(calls[1..calls.len() - 1]
            .iter()
            .all(|call| call.method == "GET"));
        edit["content"].as_str().expect("edit content").to_owned()
    } else {
        assert_eq!(calls.len(), 1);
        ack["data"]["content"]
            .as_str()
            .expect("refusal content")
            .to_owned()
    };
    (text, calls)
}

#[tokio::test]
async fn expired_preflight_receipt_starts_no_callback_or_permission_reads() {
    let (mock, origin) = MockRest::start(vec![200]).await;
    let runtime = activation_runtime(HOME.parse().expect("guild ID"), LIVE_TOKEN, origin);
    let event = interaction_event(invocation());
    let expired = Instant::now()
        - Duration::from_millis(two_bot_discord::executor::RECEIPT_ADMISSION_BUDGET_MS);
    preview_callback_acceptance::dispatch_worker(|| {
        assert!(runtime.dispatch_received(&event, true, expired, "2026-01-01T00:00:00Z"));
    })
    .await
    .expect("expired preflight worker completed");

    assert_eq!(runtime.executor().requests(), 0);
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

#[tokio::test]
async fn preflight_reports_only_the_four_effective_permissions_privately() {
    let restricted = Permissions::READ_MESSAGE_HISTORY | Permissions::MANAGE_MESSAGES;
    for (denied, expected, admin, timeout) in [
        (Permissions::empty(), ["Yes"; 4], false, false),
        (restricted, ["Yes", "No", "No", "Yes"], false, false),
        (Permissions::VIEW_CHANNEL, ["Yes"; 4], true, false),
        (
            Permissions::empty(),
            ["Yes", "Yes", "No", "No"],
            false,
            true,
        ),
    ] {
        let mut event = invocation();
        let mut docs = evidence();
        if admin {
            docs[0]["roles"][2]["permissions"] = json!("8");
            docs[4]["type"] = json!(5);
            event.channel.as_mut().expect("channel").kind = ChannelType::GuildAnnouncement;
        }
        if timeout {
            docs[3]["communication_disabled_until"] = json!("2099-01-01T00:00:00Z");
        }
        docs[4]["permission_overwrites"] = json!([deny(BOT, denied)]);
        let (text, calls) = invoke(&event, docs).await;
        assert_eq!(text, format!(
            "Bot permissions in this channel\nView Channel — {}\nRead Message History — {}\nManage Messages — {}\nManage Channels — {}",
            expected[0], expected[1], expected[2], expected[3]
        ));
        let paths: Vec<_> = calls[1..6].iter().map(|call| call.path.clone()).collect();
        assert_eq!(
            paths,
            [
                format!("/api/v10/guilds/{HOME}"),
                format!("/api/v10/guilds/{HOME}/members/{STAFF}"),
                "/api/v10/users/@me".to_owned(),
                format!("/api/v10/guilds/{HOME}/members/{BOT}"),
                format!("/api/v10/channels/{CHANNEL}"),
            ]
        );
        assert_eq!(calls.len(), 7);
    }
}

#[tokio::test]
async fn preflight_requires_corroboration_for_a_channel_discord_withholds() {
    let denied = Some(Permissions::empty());
    for (app_bits, actor_view, bot_admin, expected) in [
        (denied, true, false, true),
        (None, true, false, false),
        (Some(Permissions::VIEW_CHANNEL), true, false, false),
        (Some(Permissions::ADMINISTRATOR), true, false, false),
        (denied, false, false, false),
        (denied, true, true, false),
    ] {
        let mut event = invocation();
        event.app_permissions = app_bits;
        if !actor_view {
            event.member.as_mut().expect("member").permissions =
                Some(Permissions::MODERATE_MEMBERS | Permissions::USE_SLASH_COMMANDS);
        }
        let mut docs = evidence();
        if bot_admin {
            docs[0]["roles"][2]["permissions"] = json!("8");
        }
        let reads = docs.into_iter().take(4).map(scripted_json);
        let (reply, calls) = invoke_script(
            &event,
            reads.chain([RestResponse {
                status: 403,
                body: Some(json!({"code":50001}).to_string()),
                delay: Duration::ZERO,
            }]),
        )
        .await;
        if expected {
            assert_eq!(reply, "Bot permissions in this channel\nView Channel — No\nRead Message History — No\nManage Messages — No\nManage Channels — No");
        } else {
            assert!(reply.starts_with("Could not verify"), "{reply}");
        }
        assert_eq!(calls.len(), 7);
    }
}

#[tokio::test]
async fn preflight_withholds_evidence_when_the_read_budget_expires() {
    let mut reads = evidence().map(scripted_json);
    reads[4].delay = Duration::from_secs(8);
    let event = invocation();
    let (reply, calls) = tokio::time::timeout(Duration::from_secs(7), invoke_script(&event, reads))
        .await
        .expect("one five-second budget for the complete read");
    assert!(reply.starts_with("Could not verify"), "{reply}");
    assert_eq!(calls.len(), 7);
}

#[tokio::test]
async fn preflight_withholds_evidence_on_revocation_and_invalid_scope() {
    let event = invocation();
    let hidden = |user| json!([deny(user, Permissions::VIEW_CHANNEL)]);
    let denied = "You need the Moderate Members";
    let unknown = "Could not verify";
    for (slot, field, value, read_count, prefix) in [
        (1, "roles", json!([]), 2, denied),
        (4, "permission_overwrites", hidden(STAFF), 5, denied),
        (4, "permission_overwrites", hidden(BOT), 5, unknown),
        (4, "permission_overwrites", Value::Null, 5, unknown),
        (4, "guild_id", json!("2222"), 5, unknown),
        (4, "type", json!(5), 5, unknown),
        (4, "flags", json!(1 << 17), 5, unknown),
    ] {
        let mut docs = evidence();
        docs[slot][field] = value;
        let (text, calls) = invoke(&event, docs.into_iter().take(read_count)).await;
        assert!(text.starts_with(prefix), "{text}");
        assert!(!text.contains(" — "), "{text}");
        assert_eq!(calls.len(), read_count + 2);
    }

    let mut nonstaff = event.clone();
    nonstaff.member.as_mut().expect("member").permissions = Some(Permissions::empty());
    let mut foreign_guild = event.clone();
    set_guild(&mut foreign_guild, Some(Id::new(GUILD)));
    for untrusted in [nonstaff, foreign_guild] {
        let (text, calls) = invoke(&untrusted, []).await;
        assert!(!text.contains(" — "), "{text}");
        assert_eq!(calls.len(), 1);
    }
    let mut wrong_app = event.clone();
    wrong_app.application_id = Id::new(BOT);
    let (mock, origin) = MockRest::start(Vec::new()).await;
    let runtime = activation_runtime(HOME.parse().expect("guild ID"), LIVE_TOKEN, origin);
    runtime.on_interaction(&wrong_app).await;
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
    let mut thread = event.clone();
    thread.channel.as_mut().expect("channel").kind = ChannelType::PublicThread;
    let mut options = event;
    if let Some(InteractionData::ApplicationCommand(command)) = &mut options.data {
        command
            .options
            .push(option("channel", CommandOptionValue::Integer(3456)));
    }
    for unsupported in [options, thread] {
        let (text, calls) = invoke(&unsupported, []).await;
        assert!(text.contains("no options") && !text.contains(" — "));
        assert_eq!(calls.len(), 2);
    }
}
