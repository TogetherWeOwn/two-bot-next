#![cfg(test)]
use super::*;
use serde_json::{json, Value};
use two_bot_testsupport::TestDatabase;

const FIRST: u64 = 123_456_789_012_345_671;

fn event(guild: &str, index: u64, status: u64, kind: u64, channel: Option<&str>) -> RestResponse {
    let live_hour = [0, 1, 2, 5, 4][index as usize];
    scripted_json(json!({
        "id": (FIRST + index).to_string(), "guild_id": guild, "status": status,
        "privacy_level": 2, "entity_type": kind, "channel_id": channel,
        "scheduled_start_time": format!("2099-01-01T{live_hour:02}:00:00Z"),
        "name": "Private fixture title", "description": "Private fixture description"
    }))
}

fn channel(guild: &str, id: &str, kind: u64, deny: &str) -> RestResponse {
    scripted_json(json!({
        "id": id, "guild_id": guild, "type": kind,
        "permission_overwrites": [{"id": guild, "type": 0, "allow": "0", "deny": deny}]
    }))
}

#[tokio::test]
async fn next_event_checks_five_live_candidates_and_edits_only_the_private_reply() {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .unwrap();
    let guild = two_bot_core::TWO_GUILD_ID;
    let guild_id = guild.parse().unwrap();
    sqlx::query(include_str!("../tests/fixtures/next_event.sql"))
        .bind(guild)
        .bind(FIRST as i64)
        .bind("2099-01-01T00:00:00.000Z")
        .execute(db.pool())
        .await
        .unwrap();
    let permissions = ((1 << 10) | (1 << 20)).to_string();
    for (destination, peer_guild, winner) in [
        (Some("104"), GUILD_S, Some(4)),
        (Some("104"), GUILD_S, None),
        (None, guild, Some(4)),
    ] {
        let kind = if destination.is_some() { 2 } else { 3 };
        let mut script = vec![
            RestResponse::status(204),
            event(guild, 0, 4, 3, None),
            event(guild, 1, 1, 2, Some("101")),
            event(guild, 2, 1, 1, Some("102")),
            event(peer_guild, 3, 1, 3, None),
            event(guild, 4, 1, kind, destination),
            scripted_json(json!({"id": guild, "owner_id": "10"})),
            scripted_json(json!([{"id": guild, "permissions": permissions}])),
            scripted_json(json!({"user": {"id": "88"}, "roles": [], "pending": false})),
            channel(guild, "101", 2, "1048576"),
            channel(guild, "102", 13, "1024"),
        ];
        if let Some(id) = destination {
            let deny = if winner.is_some() { "0" } else { "1024" };
            script.push(channel(guild, id, 2, deny));
        }
        let (mock, origin) = MockRest::start_script(script).await;
        let runtime = CommandRuntime::new(
            db.pool().clone(),
            executor_at(origin),
            router_with_commands(RouterGates {
                configured_guild: Some(guild_id),
                ..gates(false, false)
            }),
            guild_id,
            false,
        );
        let mut interaction = slash("next-event", Some(CHANNEL), vec![]);
        interaction.guild_id = Some(Id::new(guild_id));
        if let Some(InteractionData::ApplicationCommand(data)) = &mut interaction.data {
            data.guild_id = interaction.guild_id;
        }
        runtime.on_interaction(&interaction).await;
        let requests = mock.requests();
        assert_eq!(requests.len(), 12 + usize::from(destination.is_some()));
        assert!(requests[0].path.ends_with("/callback"));
        let ack: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(ack["type"], 5);
        assert_eq!(ack["data"]["flags"], 64);
        for (index, req) in requests[1..6].iter().enumerate() {
            let expected = format!("/guilds/{guild}/scheduled-events/{}", FIRST + index as u64);
            assert!(req.path.split('?').next().unwrap().ends_with(&expected));
        }
        let member_path = format!("/api/v10/guilds/{guild}/members/88");
        assert_eq!(requests[8].path, member_path);
        assert!(requests[1..requests.len() - 1]
            .iter()
            .all(|req| req.method == "GET"));
        let edit = requests.last().unwrap();
        assert_eq!(edit.method, "PATCH");
        assert!(edit.path.ends_with("/messages/@original"));
        let body: Value = serde_json::from_slice(&edit.body).unwrap();
        let expected = match winner {
            Some(index) => format!("<https://discord.com/events/{guild}/{}>", FIRST + index),
            None => "I couldn't find an upcoming event you can open.".to_owned(),
        };
        assert_eq!(body["content"], expected);
        mock.shutdown().await;
    }
    db.close().await.unwrap();
}
