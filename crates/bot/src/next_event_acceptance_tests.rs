use super::*;
use serde_json::{json, Value};

const START: &str = "2099-01-01T00:00:00.000Z";
const FIRST: u64 = 123_456_789_012_345_671;

fn ok(body: Value) -> RestResponse {
    RestResponse {
        status: 200,
        body: Some(body.to_string()),
        delay: Duration::ZERO,
    }
}

fn event(guild: &str, index: u64, status: u64, entity_type: u64, channel: Value) -> RestResponse {
    ok(json!({
        "id": (FIRST + index).to_string(), "guild_id": guild, "status": status,
        "privacy_level": 2, "entity_type": entity_type, "channel_id": channel,
        "scheduled_start_time": format!("2099-01-01T{index:02}:00:00Z"),
        "name": "Private fixture title", "description": "Private fixture description"
    }))
}

fn channel(guild: &str, id: &str, kind: u64, deny: &str) -> RestResponse {
    ok(json!({
        "id": id, "guild_id": guild, "type": kind,
        "permission_overwrites": [{"id": guild, "type": 0, "allow": "0", "deny": deny}]
    }))
}

#[tokio::test]
async fn next_event_checks_five_live_candidates_and_edits_only_the_private_reply() {
    let db = TestDb::new().await;
    let guild = two_bot_core::TWO_GUILD_ID;
    let guild_id = guild.parse().unwrap();
    for (row_guild, event_id, status, start) in [
        (GUILD_S, FIRST - 3, "scheduled", START),
        (guild, FIRST - 2, "scheduled", "2000-01-01T00:00:00.000Z"),
        (guild, FIRST - 1, "cancelled", START),
    ]
    .into_iter()
    .chain(
        (0..6)
            .rev()
            .map(|index| (guild, FIRST + index, "scheduled", START)),
    ) {
        sqlx::query("INSERT INTO scheduled_events (guild_id, event_id, name, starts_at, status, updated_at) VALUES ($1, $2, 'mirror title', $3, $4, $3)")
            .bind(row_guild)
            .bind(event_id.to_string())
            .bind(start)
            .bind(status)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    for (allow, external) in [(true, false), (false, false), (true, true)] {
        let last = if external {
            event(guild, 4, 1, 3, Value::Null)
        } else {
            event(guild, 4, 1, 2, json!("104"))
        };
        let mut script = vec![
            RestResponse::status(204),
            event(guild, 0, 4, 3, Value::Null),
            event(guild, 1, 1, 2, json!("101")),
            event(guild, 2, 1, 1, json!("102")),
            event(GUILD_S, 3, 1, 3, Value::Null),
            last,
            ok(json!({"id": guild, "owner_id": "10"})),
            ok(json!([{"id": guild, "permissions": ((1 << 10) | (1 << 20)).to_string()}])),
            ok(json!({"user": {"id": "88"}, "roles": [], "pending": false})),
            channel(guild, "101", 2, "1048576"),
            channel(guild, "102", 13, "1024"),
        ];
        if !external {
            script.push(channel(guild, "104", 2, if allow { "0" } else { "1024" }));
        }
        let (mock, origin) = MockRest::start_script(script).await;
        let runtime = CommandRuntime::new(
            db.pool.clone(),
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
        assert_eq!(requests.len(), if external { 12 } else { 13 });
        assert!(requests[0].path.ends_with("/callback"));
        let ack: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(ack["type"], 5);
        assert_eq!(ack["data"]["flags"], 64);
        for (index, req) in requests[1..6].iter().enumerate() {
            let expected = format!("/guilds/{guild}/scheduled-events/{}", FIRST + index as u64);
            assert!(req.path.split('?').next().unwrap().ends_with(&expected));
        }
        assert!(requests[8]
            .path
            .ends_with(&format!("/guilds/{guild}/members/88")));
        assert!(requests[1..requests.len() - 1]
            .iter()
            .all(|req| req.method == "GET"));
        let edit = requests.last().unwrap();
        assert_eq!(edit.method, "PATCH");
        assert!(edit.path.ends_with("/messages/@original"));
        let body: Value = serde_json::from_slice(&edit.body).unwrap();
        let expected = if allow {
            format!(
                "Open the next event: <https://discord.com/events/{guild}/{}>",
                FIRST + 4
            )
        } else {
            "I couldn't find an upcoming event you can open.".to_owned()
        };
        assert_eq!(body["content"], expected);
        mock.shutdown().await;
    }
    db.close().await;
}
