#![cfg(feature = "db")]
//! A write that Discord confirmed frees the shared send lane, and one that it
//! did not confirm keeps it (#3497). The PostgreSQL admission and the transport
//! are the real ones. Only Discord is a loopback double.
#[allow(dead_code)]
mod common;

use std::{sync::Arc, time::Duration};

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use two_bot_core::{leveling::RewardRolePlan, send_admission::PgSendAdmission};
use two_bot_discord::{
    executor::{StagingRevokeFence, TicketChannelRequest, TicketMessage},
    ActionExecutor, DiscordError, LanePolicy,
};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1545644954272137297;
const PRODUCTION: u64 = 326474832151838730;
const NEXT_CALL: &str = "/api/v10/channels/900/messages";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    GrantTwoRoles,
    RevokeTwoRoles,
    EditMessage,
    CreateTicketChannel,
    SetTicketPermission,
    PostTicketMessage,
    DeleteTicketChannel,
}
use Write::*;

const WRITES: [Write; 7] = [
    GrantTwoRoles,
    RevokeTwoRoles,
    EditMessage,
    CreateTicketChannel,
    SetTicketPermission,
    PostTicketMessage,
    DeleteTicketChannel,
];

impl Write {
    async fn send(self, rest: &ActionExecutor) -> Result<(), DiscordError> {
        let roles = || vec!["5555".to_owned(), "6666".to_owned()];
        match self {
            GrantTwoRoles | RevokeTwoRoles => {
                let mut plan = RewardRolePlan {
                    grant: roles(),
                    revoke: vec![],
                    grant_reason: "reached level 5".into(),
                    revoke_reason: Some("below level 5".into()),
                };
                if self == RevokeTwoRoles {
                    std::mem::swap(&mut plan.grant, &mut plan.revoke);
                }
                let fence = StagingRevokeFence::new(GUILD, PRODUCTION).ok();
                let (applied, failed, _) =
                    rest.execute_reward_roles(GUILD, 3333, &plan, fence).await?;
                match failed {
                    None => assert_eq!(applied, roles()),
                    Some((role, reason)) => {
                        return Err(DiscordError::Unavailable(format!("role {role}: {reason}")))
                    }
                }
                Ok(())
            }
            EditMessage => {
                rest.edit_message_with_components("600", "700", "edited", &[])
                    .await
            }
            CreateTicketChannel => rest
                .create_ticket_channel(
                    &TicketChannelRequest {
                        guild_id: &GUILD.to_string(),
                        category_id: "200",
                        staff_role_id: "300",
                        bot_id: "400",
                        opener_id: "500",
                        username: "member",
                        reservation_id: "reservation",
                    },
                    LanePolicy::FailFast,
                )
                .await
                .map(|id| assert_eq!(id, "600")),
            SetTicketPermission => {
                rest.set_ticket_opener_writes("600", "500", 0, 0, false)
                    .await
            }
            PostTicketMessage => rest
                .post_ticket_message(
                    "600",
                    TicketMessage::Claimed { staff_id: "300" },
                    LanePolicy::FailFast,
                )
                .await
                .map(|id| assert_eq!(id, "700")),
            DeleteTicketChannel => {
                rest.delete_ticket_channel("600", LanePolicy::FailFast)
                    .await
            }
        }
    }

    /// What Discord answers when it did the work.
    fn confirmed(self, request: &RestRequest) -> ScriptedResponse {
        match self {
            GrantTwoRoles | RevokeTwoRoles | SetTicketPermission => ScriptedResponse::status(204),
            EditMessage | PostTicketMessage => ScriptedResponse::json(200, json!({"id": "700"})),
            DeleteTicketChannel => ScriptedResponse::json(200, json!({"id": "600"})),
            CreateTicketChannel => {
                let asked: Value = serde_json::from_slice(&request.body).unwrap();
                let overwrites = &asked["permission_overwrites"];
                ScriptedResponse::json(
                    201,
                    json!({"id": "600", "guild_id": GUILD.to_string(), "type": 0,
                        "parent_id": "200", "topic": asked["topic"],
                        "permission_overwrites": overwrites}),
                )
            }
        }
    }
}

/// Answers the reads and the next call normally, and the write with `answer`.
async fn discord(
    answer: impl Fn(&RestRequest) -> ScriptedResponse + Send + Sync + 'static,
) -> MockRest {
    MockRest::with_responder(move |request| {
        let role = |id: &str, position| {
            json!({"id": id, "permissions": "268435456", "position": position, "managed": false})
        };
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v10/users/@me") => ScriptedResponse::json(200, json!({"id": "400"})),
            ("GET", path) if path.ends_with("/members/400") => {
                ScriptedResponse::json(200, json!({"roles": ["8888"]}))
            }
            ("GET", _) => ScriptedResponse::json(
                200,
                json!([
                    role(&GUILD.to_string(), 0),
                    role("5555", 1),
                    role("6666", 2),
                    role("8888", 9)
                ]),
            ),
            (_, NEXT_CALL) => ScriptedResponse::json(200, json!({"id": "901"})),
            _ => answer(request),
        }
    })
    .await
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("disposable migrated fixture")
}

/// One of the bot's processes. Each write uses its own token, so its own lane.
fn process(db: &TestDatabase, discord: &MockRest, write: Write) -> ActionExecutor {
    let token = format!("made-up-{write:?}");
    let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
    ActionExecutor::with_admission(token, Some(discord.origin()), Arc::new(lane)).unwrap()
}

async fn next_call(rest: &ActionExecutor) -> Result<(), DiscordError> {
    rest.post_message("900", "next", None, LanePolicy::FailFast)
        .await
        .map(|_| ())
}

fn refused(result: &Result<(), DiscordError>) -> bool {
    matches!(result, Err(error) if error.is_admission_blocked())
}

fn writes_sent(discord: &MockRest) -> usize {
    let requests = discord.requests();
    let writes = requests.iter().filter(|r| r.method != "GET");
    writes.filter(|r| r.path != NEXT_CALL).count()
}

#[tokio::test]
async fn a_confirmed_write_lets_the_next_call_go_out() {
    let db = database().await;
    let mut problems = Vec::new();
    for write in WRITES {
        let discord = discord(move |request| write.confirmed(request)).await;
        let rest = process(&db, &discord, write);
        if let Err(error) = write.send(&rest).await {
            problems.push(format!("{write:?} failed: {error}"));
        }
        for (who, rest) in [
            ("the same process", rest),
            ("another process", process(&db, &discord, write)),
        ] {
            if let Err(error) = next_call(&rest).await {
                problems.push(format!("{write:?}, next call from {who}: {error}"));
            }
        }
        discord.shutdown().await;
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_unconfirmed_write_keeps_the_lane() {
    let db = database().await;
    let truncated = ScriptedResponse::json(200, json!({"id": "700"})).truncated_body();
    let unreadable = ScriptedResponse::json(200, json!("no receipt"));
    for (case, answer, writes) in [
        ("server error", ScriptedResponse::status(500), &WRITES[..]),
        ("cut off", truncated, &WRITES[..]),
        (
            "no receipt",
            unreadable,
            &[EditMessage, CreateTicketChannel, PostTicketMessage],
        ),
    ] {
        for write in writes {
            let answer = answer.clone();
            let discord = discord(move |_| answer.clone()).await;
            sqlx::query("DELETE FROM public.discord_send_admission")
                .execute(db.pool())
                .await
                .unwrap();
            let sent = write.send(&process(&db, &discord, *write)).await;
            assert!(sent.is_err(), "{write:?}, {case}: reported as done");
            let next = next_call(&process(&db, &discord, *write)).await;
            assert!(refused(&next), "{write:?}, {case}: {next:?}");
            assert_eq!(writes_sent(&discord), 1, "{write:?}, {case}: sent again");
            discord.shutdown().await;
        }
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_write_cut_short_keeps_the_lane_until_its_lease_ends() {
    let db = database().await;
    for write in WRITES {
        let discord =
            discord(move |request| write.confirmed(request).delayed(Duration::from_secs(30))).await;
        let rest = process(&db, &discord, write);
        let sending = tokio::spawn(async move { write.send(&rest).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while writes_sent(&discord) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the write reached Discord");
        sending.abort();
        assert!(sending.await.unwrap_err().is_cancelled());

        let restarted = process(&db, &discord, write);
        let next = next_call(&restarted).await;
        assert!(refused(&next), "{write:?}: {next:?}");
        sqlx::query(
            "UPDATE public.discord_send_admission SET in_flight_since_ms = in_flight_since_ms - $1",
        )
        .bind(two_bot_core::send_admission::IN_FLIGHT_LEASE_MS)
        .execute(db.pool())
        .await
        .unwrap();
        next_call(&restarted).await.expect("the lease ended");
        assert_eq!(writes_sent(&discord), 1, "{write:?}: sent again");
        discord.shutdown().await;
    }
    db.close().await.unwrap();
}
