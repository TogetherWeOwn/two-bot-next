//! `/event-tools schedule` repeats an earlier answer only while that event stands.

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::*;
use crate::{
    discord_test_common::{MockRest as Discord, ScriptedResponse},
    guild_event_tools::execute,
};
use serde_json::{json, Value};
use two_bot_core::guild_event_tools::COMMAND;
use CommandOptionValue::{Channel, Integer, String as Text, SubCommand};

const AT: &str = "2027-01-30T20:00:00Z";
const NOW: u64 = 1_798_761_600_000;

fn event(id: u64, start: &str, status: u8) -> Value {
    json!({
        "id": id.to_string(), "guild_id": GUILD_S, "channel_id": CHANNEL_S, "name": "Games",
        "scheduled_start_time": start, "scheduled_end_time": null, "status": status,
    })
}

fn listed(start: &str, status: u8) -> ScriptedResponse {
    ScriptedResponse::json(200, event(9001, start, status))
}

fn command(verb: &str, options: Vec<CommandDataOption>) -> Interaction {
    let options = vec![option(verb, SubCommand(options))];
    let interaction = slash(COMMAND, Some(CHANNEL), options);
    from_member(interaction, 4444, Permissions::MANAGE_EVENTS)
}

fn schedule() -> Interaction {
    let mut interaction = command(
        "schedule",
        vec![
            option("slot", Integer(1)),
            option("channel", Channel(Id::new(CHANNEL))),
            option("at", Text(AT.into())),
        ],
    );
    let Some(InteractionData::ApplicationCommand(data)) = &mut interaction.data else {
        unreachable!("a slash command");
    };
    data.resolved = serde_json::from_value(json!({"channels": { (CHANNEL_S): {
        "id": CHANNEL_S, "name": "Games", "type": 2,
        "permissions": Permissions::ADMINISTRATOR.bits().to_string(),
    }}}))
    .expect("resolved voice channel");
    interaction
}

struct Server {
    db: TestDb,
    discord: Discord,
    rest: ActionExecutor,
}

impl Server {
    /// A host has scheduled event 9001. From now on Discord gives `first_event` when asked
    /// about it, and creates 9002, 9003 and so on.
    async fn after_one_event(first_event: ScriptedResponse) -> Self {
        let db = TestDb::new().await;
        sqlx::query(
            "INSERT INTO members (guild_id, member_id, joined_at)
             VALUES ($1, '4444', '2014-12-01')",
        )
        .bind(GUILD_S)
        .execute(&db.pool)
        .await
        .expect("current member");
        let next = AtomicU64::new(9001);
        let discord = Discord::with_responder(move |request| {
            if request.method == "POST" {
                return ScriptedResponse::json(201, event(next.fetch_add(1, SeqCst), AT, 1));
            }
            if request.path.ends_with("/9001") {
                return first_event.clone();
            }
            ScriptedResponse::json(200, event(9002, AT, 1))
        })
        .await;
        let rest = executor_at(discord.origin());
        let server = Self { db, discord, rest };
        let options = vec![
            option("slot", Integer(1)),
            option("title", Text("Games".into())),
        ];
        server.run(command("save", options)).await.expect("saved");
        let first = server.run(schedule()).await.expect("first event");
        assert!(first.ends_with("/9001"), "{first}");
        server
    }

    async fn run(&self, interaction: Interaction) -> Result<String, &'static str> {
        execute(GUILD, &self.db.pool, &self.rest, &interaction, NOW).await
    }

    async fn created(self) -> usize {
        let requests = self.discord.requests();
        self.discord.shutdown().await;
        self.db.close().await;
        requests.iter().filter(|r| r.method == "POST").count()
    }
}

#[tokio::test]
async fn event_tools_schedule_creates_the_event_again_when_the_first_is_gone() {
    let (cancelled, ended) = (listed(AT, 4), listed(AT, 3));
    let moved = listed("2027-01-31T20:00:00Z", 1);
    for gone in [ScriptedResponse::status(404), cancelled, ended, moved] {
        let server = Server::after_one_event(gone).await;
        let second = server.run(schedule()).await.expect("second event");
        assert!(second.ends_with("/9002"), "{second}");
        assert_eq!(server.created().await, 2);
    }
}

#[tokio::test]
async fn event_tools_schedule_replaces_a_gone_event_once_for_two_hosts() {
    let server = Server::after_one_event(ScriptedResponse::status(404)).await;
    let (one, other) = tokio::join!(server.run(schedule()), server.run(schedule()));
    assert!(one.is_ok() || other.is_ok(), "{one:?} {other:?}");
    assert_eq!(server.created().await, 2);
}

#[tokio::test]
async fn event_tools_schedule_creates_nothing_beside_a_live_or_unknown_event() {
    for live in [listed(AT, 1), listed("2027-01-30T19:50:00Z", 2)] {
        let server = Server::after_one_event(live).await;
        let second = server.run(schedule()).await.expect("same event");
        assert!(second.ends_with("/9001"), "{second}");
        assert_eq!(server.created().await, 1);
    }
    let server = Server::after_one_event(ScriptedResponse::status(500)).await;
    let refusal = server.run(schedule()).await.expect_err("not confirmed");
    assert!(refusal.contains("Check Discord Events"), "{refusal}");
    assert_eq!(server.created().await, 1);
}
