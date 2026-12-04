#![cfg(test)]

use super::*;
use serde_json::{json, Value};

const FIRST: u64 = 123_456_789_012_345_671;

fn ok(body: Value) -> RestResponse {
    RestResponse {
        body: Some(body.to_string()),
        ..RestResponse::status(200)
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
    sqlx::query(
        "INSERT INTO scheduled_events (guild_id, event_id, name, starts_at, status, updated_at)
                 SELECT $1, id::text, 'mirror title', $3, 'scheduled', $3
                 FROM generate_series($2::bigint, $2::bigint + 5) AS id
                 UNION ALL VALUES ('2222', ($2 - 3)::text, 'foreign', $3, 'scheduled', $3),
                   ($1, ($2 - 2)::text, 'past', '2000-01-01T00:00:00.000Z', 'scheduled', $3),
                   ($1, ($2 - 1)::text, 'cancelled', $3, 'cancelled', $3)",
    )
    .bind(guild)
    .bind(FIRST as i64)
    .bind("2099-01-01T00:00:00.000Z")
    .execute(&db.pool)
    .await
    .unwrap();
    for (allow, external) in [(true, false), (false, false), (true, true)] {
        let last_kind = if external { 3 } else { 2 };
        let last_channel = json!((!external).then_some("104"));
        let mut script = vec![
            RestResponse::status(204),
            event(guild, 0, 4, 3, Value::Null),
            event(guild, 1, 1, 2, json!("101")),
            event(guild, 2, 1, 1, json!("102")),
            event(GUILD_S, 3, 1, 3, Value::Null),
            event(guild, 4, 1, last_kind, last_channel),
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
        assert!(requests[8].path.ends_with("/members/88"));
        assert!(requests[1..requests.len() - 1]
            .iter()
            .all(|req| req.method == "GET"));
        let edit = requests.last().unwrap();
        assert_eq!(edit.method, "PATCH");
        assert!(edit.path.ends_with("/messages/@original"));
        let body: Value = serde_json::from_slice(&edit.body).unwrap();
        let link = format!("<https://discord.com/events/{guild}/{}>", FIRST + 4);
        let expected = if allow {
            link.as_str()
        } else {
            "I couldn't find an upcoming event you can open."
        };
        assert_eq!(body["content"], expected);
        mock.shutdown().await;
    }
    db.close().await;
}
