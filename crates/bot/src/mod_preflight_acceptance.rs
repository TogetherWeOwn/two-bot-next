use super::*;
use serde_json::{json, Value};
use two_bot_core::router::MOD_PREFLIGHT_COMMAND;

const HOME: u64 = 326474832151838730;
const APP: u64 = 1539711683898118154;
const TOKEN: &str = "MTUzOTcxMTY4Mzg5ODExODE1NA.mock.signature";
const STAFF: u64 = 88;
const BOT: u64 = 99;

fn invocation() -> Interaction {
    let mut event = from_member(
        slash(MOD_PREFLIGHT_COMMAND, Some(CHANNEL), Vec::new()),
        STAFF,
        Permissions::MODERATE_MEMBERS,
    );
    event.application_id = Id::new(APP);
    event.guild_id = Some(Id::new(HOME));
    event.channel.as_mut().expect("channel").guild_id = event.guild_id;
    if let Some(InteractionData::ApplicationCommand(command)) = &mut event.data {
        command.guild_id = event.guild_id;
    }
    event
}

fn evidence() -> [Value; 5] {
    let bot_permissions = Permissions::VIEW_CHANNEL
        | Permissions::READ_MESSAGE_HISTORY
        | Permissions::MANAGE_MESSAGES
        | Permissions::MANAGE_CHANNELS;
    [
        json!({"id":HOME.to_string(),"owner_id":"55","roles":[
            {"id":HOME.to_string(),"position":0,"permissions":Permissions::VIEW_CHANNEL.bits().to_string()},
            {"id":"33","position":1,"permissions":(Permissions::MODERATE_MEMBERS | Permissions::USE_SLASH_COMMANDS).bits().to_string()},
            {"id":"34","position":2,"permissions":bot_permissions.bits().to_string()}
        ]}),
        json!({"user":{"id":STAFF.to_string()},"roles":["33"],"communication_disabled_until":null}),
        json!({"id":BOT.to_string(),"bot":true}),
        json!({"user":{"id":BOT.to_string(),"bot":true},"roles":["34"]}),
        json!({"id":CHANNEL.to_string(),"guild_id":HOME.to_string(),"type":0,"permission_overwrites":[]}),
    ]
}

fn deny(user: u64, bits: Permissions) -> Value {
    json!({"id":user.to_string(),"type":1,"allow":"0","deny":bits.bits().to_string()})
}

async fn invoke(event: &Interaction, docs: Vec<Value>) -> (String, Vec<RestRequest>) {
    let mut script = vec![RestResponse::status(200)];
    script.extend(docs.into_iter().map(|doc| RestResponse {
        status: 200,
        body: Some(doc.to_string()),
        delay: Duration::ZERO,
    }));
    let (mock, origin) = MockRest::start_script(script).await;
    activation_runtime(HOME, TOKEN, origin)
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
async fn preflight_reports_only_the_four_effective_permissions_privately() {
    for (denied, expected) in [
        (Permissions::empty(), ["Yes", "Yes", "Yes", "Yes"]),
        (
            Permissions::READ_MESSAGE_HISTORY | Permissions::MANAGE_MESSAGES,
            ["Yes", "No", "No", "Yes"],
        ),
        (Permissions::VIEW_CHANNEL, ["No", "No", "No", "No"]),
    ] {
        let mut docs = evidence();
        docs[4]["permission_overwrites"] = json!([deny(BOT, denied)]);
        let (text, calls) = invoke(&invocation(), docs.into()).await;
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
async fn preflight_withholds_evidence_on_revocation_and_invalid_scope() {
    let event = invocation();
    let mut revoked = evidence();
    revoked[1]["roles"] = json!([]);
    let mut hidden = evidence();
    hidden[4]["permission_overwrites"] = json!([deny(STAFF, Permissions::VIEW_CHANNEL)]);
    let mut foreign = evidence();
    foreign[4]["guild_id"] = json!("2222");
    let mut malformed = evidence();
    malformed[4]["permission_overwrites"] = Value::Null;
    for (docs, read_count) in [(revoked, 2), (hidden, 5), (foreign, 5), (malformed, 5)] {
        let (text, calls) = invoke(&event, docs.into_iter().take(read_count).collect()).await;
        assert!(!text.contains(" — "), "{text}");
        assert_eq!(calls.len(), read_count + 2);
    }

    let mut nonstaff = event.clone();
    nonstaff.member.as_mut().expect("member").permissions = Some(Permissions::empty());
    let mut foreign_guild = event.clone();
    foreign_guild.guild_id = Some(Id::new(GUILD));
    if let Some(InteractionData::ApplicationCommand(command)) = &mut foreign_guild.data {
        command.guild_id = foreign_guild.guild_id;
    }
    for untrusted in [nonstaff, foreign_guild] {
        let (text, calls) = invoke(&untrusted, Vec::new()).await;
        assert!(!text.contains(" — "), "{text}");
        assert_eq!(calls.len(), 1);
    }
    let mut options = event;
    if let Some(InteractionData::ApplicationCommand(command)) = &mut options.data {
        command
            .options
            .push(option("channel", CommandOptionValue::Integer(3456)));
    }
    let (text, calls) = invoke(&options, Vec::new()).await;
    assert!(text.contains("no options"));
    assert_eq!(calls.len(), 2);
}
