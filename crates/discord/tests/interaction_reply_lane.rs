#![cfg(feature = "db")]
//! An interaction reply that Discord confirmed frees the shared send lane, and
//! one that it did not confirm keeps it (#3526). The PostgreSQL admission, the
//! transport and the reply router are the real ones. Only Discord is a
//! loopback double.
#[allow(dead_code)]
mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::json;
use twilight_model::{
    application::interaction::Interaction,
    http::interaction::{InteractionResponse, InteractionResponseType},
};
use two_bot_core::{
    router::replies::{InteractionReply, ReplyOperation, ReplyPolicy, ReplyTransport},
    send_admission::{PgSendAdmission, SendAdmission, SendCooldown, IN_FLIGHT_LEASE_MS},
    InteractionRouter, RouterGates,
};
use two_bot_discord::{
    dispatch_interaction,
    executor::{self_roles::SelfRoleRestError, RECEIPT_ADMISSION_BUDGET_MS},
    ActionExecutor, DiscordError, DispatchOptions, InteractionReplyTransport,
};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1545644954272137297;
const APPLICATION: u64 = 4;
const MEMBER: &str = "100000000000000500";
const ROLE: &str = "100000000000000600";
const NEXT_CALL: &str = "/api/v10/channels/900/messages";
const SERVER_LIST: &str = "/api/v10/users/@me/guilds?limit=200";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Reply {
    /// What the lobby buttons and commands use to complete a deferred reply.
    FinishDeferred,
    EditOriginal,
    EditFollowup,
    Followup,
    DeleteOriginal,
}
use Reply::*;

const REPLIES: [Reply; 5] = [
    FinishDeferred,
    EditOriginal,
    EditFollowup,
    Followup,
    DeleteOriginal,
];

impl Reply {
    async fn send(self, rest: &ActionExecutor) -> Result<(), DiscordError> {
        let content = "done".to_owned();
        let operation = match self {
            FinishDeferred => {
                return rest
                    .finish_interaction(APPLICATION, "made-up", &content)
                    .await
            }
            EditOriginal => ReplyOperation::EditOriginal { content },
            EditFollowup => ReplyOperation::EditFollowup {
                message_id: 700,
                content,
            },
            Followup => ReplyOperation::Followup(InteractionReply::new(content, true)),
            DeleteOriginal => ReplyOperation::DeleteOriginal,
        };
        let command = slash_command();
        let created = InteractionReplyTransport::new(rest, &command)
            .execute(operation)
            .await?;
        assert_eq!(created, (self == Followup).then_some(700));
        Ok(())
    }

    /// What Discord answers when it did the work.
    fn confirmed(self) -> ScriptedResponse {
        match self {
            DeleteOriginal => ScriptedResponse::status(204),
            _ => ScriptedResponse::json(200, json!({"id": "700"})),
        }
    }
}

fn slash_command() -> Interaction {
    serde_json::from_value(json!({
        "id": "5", "application_id": APPLICATION.to_string(), "guild_id": GUILD.to_string(),
        "type": 2, "token": "made-up", "attachment_size_limit": 10485760, "entitlements": [],
        "authorizing_integration_owners": {}, "data": {"id": "12", "type": 1, "name": "rank"},
        "member": {"user": {"id": "500", "username": "member", "discriminator": "0"},
                   "roles": [], "deaf": false, "mute": false, "flags": 0, "permissions": "0",
                   "joined_at": "2026-11-29T00:00:00.000000+00:00"},
    }))
    .expect("wire command")
}

/// Answers the next call normally, and the reply with `answer`.
async fn discord(
    answer: impl Fn(&RestRequest) -> ScriptedResponse + Send + Sync + 'static,
) -> MockRest {
    MockRest::with_responder(move |request| match request.path.as_str() {
        NEXT_CALL => ScriptedResponse::json(200, json!({"id": "901"})),
        _ => answer(request),
    })
    .await
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("test bootstrap required");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("disposable migrated fixture")
}

/// One of the bot's processes. Each case uses its own token, so its own lane.
fn process(db: &TestDatabase, discord: &MockRest, case: &str) -> ActionExecutor {
    let token = format!("made-up-{case}");
    let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
    ActionExecutor::with_admission(token, Some(discord.origin()), Arc::new(lane)).unwrap()
}

async fn next_call(rest: &ActionExecutor) -> Result<(), DiscordError> {
    rest.post_message("900", "next", None, two_bot_discord::LanePolicy::FailFast)
        .await
        .map(|_| ())
}

fn refused(result: &Result<(), DiscordError>) -> bool {
    matches!(result, Err(error) if error.is_admission_blocked())
}

fn replies_sent(discord: &MockRest) -> usize {
    let requests = discord.requests();
    requests.iter().filter(|r| r.path != NEXT_CALL).count()
}

#[tokio::test]
async fn a_confirmed_reply_lets_the_next_call_go_out() {
    let db = database().await;
    let mut problems = Vec::new();
    for reply in REPLIES {
        let discord = discord(move |_| reply.confirmed()).await;
        let case = format!("{reply:?}");
        let rest = process(&db, &discord, &case);
        if let Err(error) = reply.send(&rest).await {
            problems.push(format!("{case} failed: {error}"));
        }
        for (who, rest) in [
            ("the same process", rest),
            ("another process", process(&db, &discord, &case)),
        ] {
            if let Err(error) = next_call(&rest).await {
                problems.push(format!("{case}, next call from {who}: {error}"));
            }
        }
        discord.shutdown().await;
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_deferred_slash_command_lets_the_next_call_go_out() {
    let db = database().await;
    let discord = discord(|request| {
        if request.path.ends_with("/callback") {
            ScriptedResponse::status(204)
        } else {
            ScriptedResponse::json(200, json!({"id": "700"}))
        }
    })
    .await;
    let rest = process(&db, &discord, "slash");
    let router = InteractionRouter::new(RouterGates {
        configured_guild: Some(GUILD),
        scorecard: false,
        automations: false,
        announcements: false,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    });
    let command = slash_command();
    let handled = dispatch_interaction(
        &router,
        &command,
        &InteractionReplyTransport::new(&rest, &command),
        DispatchOptions {
            reply_policy: ReplyPolicy::new(Duration::ZERO).unwrap(),
            ..DispatchOptions::default()
        },
        |_, _| async {
            // Keep the command pending until Discord sees the defer, even on a stalled runner.
            wait_for_path(&discord, "/callback").await;
            Ok::<_, &str>(InteractionReply::new("done", false))
        },
    )
    .await
    .expect("deferred, then answered");
    assert!(handled);
    let requests = discord.requests();
    let methods: Vec<_> = requests.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(methods, ["POST", "PATCH"]);
    let callback: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        callback["type"],
        json!(InteractionResponseType::DeferredChannelMessageWithSource)
    );

    next_call(&process(&db, &discord, "slash"))
        .await
        .expect("next call from another process");
    next_call(&rest).await.expect("next call");
    discord.shutdown().await;
    db.close().await.unwrap();
}

/// Discord has no reply to edit if it never took the acknowledgement (#3666).
#[tokio::test]
async fn a_reply_that_was_never_acknowledged_lets_the_next_call_go_out() {
    let db = database().await;
    let unknown = ScriptedResponse::json(404, json!({"code": 10015}));
    let discord = discord(move |_| unknown.clone()).await;
    let edited = process(&db, &discord, "never-acknowledged")
        .edit_unconfirmed_interaction_response(
            APPLICATION,
            "made-up",
            "again",
            two_bot_discord::LanePolicy::Receipt,
        )
        .await;
    assert_eq!(edited, Ok(false));
    next_call(&process(&db, &discord, "never-acknowledged"))
        .await
        .expect("the lane is free");
    assert_eq!(replies_sent(&discord), 1);
    discord.shutdown().await;
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_unconfirmed_reply_keeps_the_lane() {
    let db = database().await;
    let truncated = ScriptedResponse::json(200, json!({"id": "700"})).truncated_body();
    let unreadable = ScriptedResponse::json(200, json!("no receipt"));
    let with_receipt = &[FinishDeferred, EditOriginal, EditFollowup, Followup];
    for (case, answer, replies) in [
        ("server-error", ScriptedResponse::status(500), &REPLIES[..]),
        ("cut-off", truncated, &REPLIES[..]),
        ("no-receipt", unreadable, &with_receipt[..]),
    ] {
        for reply in replies {
            let answer = answer.clone();
            let discord = discord(move |_| answer.clone()).await;
            let lane = format!("{reply:?}-{case}");
            let sent = reply.send(&process(&db, &discord, &lane)).await;
            assert!(sent.is_err(), "{lane}: reported as done");
            let next = next_call(&process(&db, &discord, &lane)).await;
            assert!(refused(&next), "{lane}: {next:?}");
            assert_eq!(replies_sent(&discord), 1, "{lane}: sent again");
            discord.shutdown().await;
        }
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_reply_cut_short_keeps_the_lane_until_its_lease_ends() {
    let db = database().await;
    for reply in REPLIES {
        let discord = discord(move |_| reply.confirmed().delayed(Duration::from_secs(30))).await;
        let case = format!("{reply:?}");
        let rest = process(&db, &discord, &case);
        let sending = tokio::spawn(async move { reply.send(&rest).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while replies_sent(&discord) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the reply reached Discord");
        sending.abort();
        assert!(sending.await.unwrap_err().is_cancelled());

        let restarted = process(&db, &discord, &case);
        let next = next_call(&restarted).await;
        assert!(refused(&next), "{case}: {next:?}");
        sqlx::query(
            "UPDATE public.discord_send_admission SET in_flight_since_ms = in_flight_since_ms - $1",
        )
        .bind(IN_FLIGHT_LEASE_MS)
        .execute(db.pool())
        .await
        .unwrap();
        next_call(&restarted).await.expect("the lease ended");
        assert_eq!(replies_sent(&discord), 1, "{case}: sent again");
        discord.shutdown().await;
    }
    db.close().await.unwrap();
}

/// A callback that gets the lane near the end of its budget still gets its
/// answer, so it does not close the lane for a minute.
#[tokio::test]
async fn a_late_callback_is_confirmed_and_frees_the_lane() {
    let db = database().await;
    let budget = Duration::from_millis(RECEIPT_ADMISSION_BUDGET_MS);
    let slow = ScriptedResponse::status(204).delayed(Duration::from_millis(600));
    let discord = discord(move |_| slow.clone()).await;
    let rest = process(&db, &discord, "late");
    let lane = PgSendAdmission::new(db.pool().clone(), "made-up-late").unwrap();
    let held = lane.admit().await.expect("an open lane");
    let free = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        held.finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .expect("free the lane");
    });
    let response = InteractionResponse {
        kind: InteractionResponseType::DeferredChannelMessageWithSource,
        data: None,
    };
    let received = tokio::time::Instant::now() + Duration::from_millis(500) - budget;
    rest.answer_interaction(
        5,
        "made-up",
        &response,
        two_bot_discord::LanePolicy::InteractionCallbackSince(received),
    )
    .await
    .expect("confirmed after the budget");
    free.await.unwrap();
    next_call(&rest).await.expect("the lane is free");

    let expired = tokio::time::Instant::now() - budget;
    let late = rest
        .answer_interaction(
            5,
            "made-up",
            &response,
            two_bot_discord::LanePolicy::InteractionCallbackSince(expired),
        )
        .await;
    assert!(late.is_err());
    assert_eq!(replies_sent(&discord), 1, "no callback starts too late");
    discord.shutdown().await;
    db.close().await.unwrap();
}

/// A lobby role press hears that the lane was busy, so it can try again, and
/// sends once. A self-role panel still gives up at once.
#[tokio::test]
async fn a_role_change_waits_for_the_lane_only_when_asked() {
    let db = database().await;
    for (case, waits, still_open, sent) in [
        ("panel", false, true, 0),
        ("lobby", true, true, 1),
        ("closed", true, false, 0),
    ] {
        let discord = discord(|_| ScriptedResponse::status(204)).await;
        let rest = process(&db, &discord, case);
        let held = PgSendAdmission::new(db.pool().clone(), &format!("made-up-{case}"))
            .unwrap()
            .admit()
            .await
            .expect("an open lane");
        let free = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            held.finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("free the lane");
        });
        let started = tokio::time::Instant::now();
        let rest = if waits {
            rest.self_roles_waiting_until(started + Duration::from_secs(5))
        } else {
            rest
        };
        // The card is open at first. In one case it closes during the wait.
        let owns =
            || async move { Ok(still_open || started.elapsed() < Duration::from_millis(150)) };
        let guild = GUILD.to_string();
        let step = loop {
            match rest.self_role_step(&guild, MEMBER, ROLE, true, owns).await {
                Err(SelfRoleRestError::LaneBusy) => assert!(waits, "{case}"),
                step => break step,
            }
        };
        match case {
            "panel" => assert_eq!(step.unwrap().result, Err(SelfRoleRestError::Ambiguous)),
            "lobby" => assert_eq!(step.unwrap().result, Ok(())),
            _ => assert_eq!(step.unwrap_err(), SelfRoleRestError::StaleClaim),
        }
        assert_eq!(discord.requests().len(), sent, "{case}");
        free.await.unwrap();
        discord.shutdown().await;
    }
    db.close().await.unwrap();
}

async fn wait_for_path(discord: &MockRest, needle: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !discord.requests().iter().any(|r| r.path.contains(needle)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for request matching {needle}"));
}

async fn lookup_discord(
    lookup_delay: Duration,
    reply_delay: Option<(&'static str, Duration)>,
) -> MockRest {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    MockRest::with_responder(move |request| {
        if request.path == SERVER_LIST {
            ScriptedResponse::json(200, json!([{"id": "2222"}])).delayed(lookup_delay)
        } else if let Some((token, delay)) = reply_delay {
            if request.path.contains(token) {
                ScriptedResponse::json(200, json!({"id": "701"})).delayed(delay)
            } else if request.path.contains("/webhooks/") {
                ScriptedResponse::json(200, json!({"id": "702"}))
            } else {
                ScriptedResponse::json(200, json!({"id": "4444", "type": 0}))
            }
        } else if request.path.contains("/webhooks/") {
            ScriptedResponse::json(200, json!({"id": "702"}))
        } else {
            ScriptedResponse::json(200, json!({"id": "4444", "type": 0}))
        }
    })
    .await
}

async fn assert_refused_at_once(
    rest: &ActionExecutor,
    limit: Duration,
    label: &str,
) -> Option<String> {
    let began = Instant::now();
    let outcome = rest
        .fetch_ticket_channel("4444", two_bot_discord::LanePolicy::FailFast)
        .await;
    let took = began.elapsed();
    if matches!(&outcome, Err(error) if error.is_admission_blocked()) && took < limit {
        None
    } else {
        Some(format!("{label}: {outcome:?} after {took:?}"))
    }
}

#[tokio::test]
async fn a_refused_reply_gives_up_its_lookup_turn_under_a_rate_limit() {
    let db = database().await;
    let discord = lookup_discord(Duration::from_secs(1), None).await;
    let token = "made-up-rate-limit-turn";
    let lane = PgSendAdmission::new(db.pool().clone(), token).unwrap();
    let bot = ActionExecutor::with_admission(
        token.to_owned(),
        Some(discord.origin()),
        Arc::new(lane.clone()),
    )
    .unwrap();
    let servers = tokio::spawn({
        let bot = bot.clone();
        async move { bot.servers().await }
    });
    wait_for_path(&discord, SERVER_LIST).await;
    lane.extend(SendCooldown::FiniteMs(60_000)).await.unwrap();

    let t0 = tokio::time::Instant::now();
    let mut handles = Vec::with_capacity(4);
    for idx in 0u64..4 {
        let bot = bot.clone();
        handles.push(tokio::spawn(async move {
            if idx > 0 {
                tokio::time::sleep_until(t0 + Duration::from_secs(3 * idx)).await;
            }
            let reply_token = format!("turn-limit-{idx}");
            let _ = match idx {
                1 => {
                    bot.finish_interaction(APPLICATION, &reply_token, "done")
                        .await
                }
                2 => {
                    bot.edit_interaction_response(
                        APPLICATION,
                        &reply_token,
                        "done",
                        two_bot_discord::LanePolicy::Receipt,
                    )
                    .await
                }
                _ => {
                    bot.edit_interaction_response(
                        APPLICATION,
                        &reply_token,
                        "done",
                        two_bot_discord::LanePolicy::FailFast,
                    )
                    .await
                }
            };
        }));
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!servers.is_finished(), "lookup should still be running");
    servers.await.unwrap().unwrap();

    let mut failures = Vec::new();
    tokio::time::sleep(Duration::from_millis(200)).await;
    failures.extend(assert_refused_at_once(&bot, Duration::from_secs(1), "after lookup").await);
    for (step, offset_ms) in [(1, 3_500), (2, 6_500), (3, 9_500)] {
        tokio::time::sleep_until(t0 + Duration::from_millis(offset_ms)).await;
        failures.extend(
            assert_refused_at_once(&bot, Duration::from_secs(1), &format!("after reply {step}"))
                .await,
        );
    }

    for handle in handles {
        handle.abort();
        let _ = handle.await;
    }
    assert_eq!(discord.requests().len(), 1, "only the lookup was sent");
    discord.shutdown().await;
    db.close().await.unwrap();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn a_refused_reply_gives_up_its_lookup_turn_behind_another_process() {
    let db = database().await;
    let discord = lookup_discord(Duration::from_secs(1), None).await;
    let token = "made-up-other-process-turn";
    let lane = PgSendAdmission::new(db.pool().clone(), token).unwrap();
    let bot =
        ActionExecutor::with_admission(token.to_owned(), Some(discord.origin()), Arc::new(lane))
            .unwrap();
    let servers = tokio::spawn({
        let bot = bot.clone();
        async move { bot.servers().await }
    });
    wait_for_path(&discord, SERVER_LIST).await;

    let updated = sqlx::query(
        "UPDATE public.discord_send_admission \
         SET in_flight = TRUE, \
             generation = generation + 1, \
             in_flight_since_ms = (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
    )
    .execute(db.pool())
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);

    let reply = tokio::spawn({
        let bot = bot.clone();
        async move {
            bot.edit_interaction_response(
                APPLICATION,
                "turn-other-proc",
                "done",
                two_bot_discord::LanePolicy::FailFast,
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!servers.is_finished(), "lookup should still be running");
    servers.await.unwrap().unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    let failure =
        assert_refused_at_once(&bot, Duration::from_secs(1), "behind another process").await;

    reply.abort();
    let _ = reply.await;
    assert_eq!(discord.requests().len(), 1, "only the lookup was sent");
    discord.shutdown().await;
    db.close().await.unwrap();
    assert!(failure.is_none(), "{}", failure.unwrap());
}

#[tokio::test]
async fn a_sent_once_reply_still_succeeds_after_giving_up_its_lookup_turn() {
    let db = database().await;
    let discord = lookup_discord(
        Duration::from_millis(500),
        Some(("overtake", Duration::from_secs(2))),
    )
    .await;
    let token = "made-up-overtake-turn";
    let lane = PgSendAdmission::new(db.pool().clone(), token).unwrap();
    let bot =
        ActionExecutor::with_admission(token.to_owned(), Some(discord.origin()), Arc::new(lane))
            .unwrap();
    let servers = tokio::spawn({
        let bot = bot.clone();
        async move { bot.servers().await }
    });
    wait_for_path(&discord, SERVER_LIST).await;

    let r0 = tokio::spawn({
        let bot = bot.clone();
        async move {
            bot.edit_interaction_response(
                APPLICATION,
                "overtake",
                "done",
                two_bot_discord::LanePolicy::FailFast,
            )
            .await
        }
    });
    wait_for_path(&discord, "overtake").await;
    let r1 = tokio::spawn({
        let bot = bot.clone();
        async move {
            bot.edit_interaction_response(
                APPLICATION,
                "waiting",
                "done",
                two_bot_discord::LanePolicy::FailFast,
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!servers.is_finished(), "lookup should still be running");
    servers.await.unwrap().unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    let failure = assert_refused_at_once(
        &bot,
        Duration::from_millis(800),
        "while overtaking reply runs",
    )
    .await;

    assert_eq!(r0.await.unwrap(), Ok(()));
    assert_eq!(r1.await.unwrap(), Ok(()));
    let paths: Vec<_> = discord.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(paths.iter().any(|p| p == SERVER_LIST), "{paths:?}");
    assert!(paths.iter().any(|p| p.contains("overtake")), "{paths:?}");
    assert!(paths.iter().any(|p| p.contains("waiting")), "{paths:?}");
    assert!(
        !paths.iter().any(|p| p.contains("/channels/4444")),
        "{paths:?}"
    );

    discord.shutdown().await;
    db.close().await.unwrap();
    assert!(failure.is_none(), "{}", failure.unwrap());
}

#[tokio::test]
async fn waiting_messages_send_when_reply_overlaps_lookup_end() {
    let db = database().await;
    for (case, reply_delay_ms, reply_count) in [
        ("early-reply", 100, 1usize),
        ("overlapping-reply", 300, 1),
        ("concurrent-replies", 250, 10),
    ] {
        let discord = lookup_discord(
            Duration::from_secs(1),
            Some(("overlap-", Duration::from_millis(reply_delay_ms))),
        )
        .await;
        let token = format!("made-up-{case}");
        let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let bot =
            ActionExecutor::with_admission(token, Some(discord.origin()), Arc::new(lane)).unwrap();
        let servers = tokio::spawn({
            let bot = bot.clone();
            async move { bot.servers().await }
        });
        wait_for_path(&discord, SERVER_LIST).await;

        let mut messages = Vec::new();
        for offset_ms in [100u64, 200, 400] {
            let bot = bot.clone();
            messages.push(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(offset_ms)).await;
                bot.post_message("900", "hello", None, two_bot_discord::LanePolicy::FailFast)
                    .await
            }));
        }

        let start_ms = if case == "early-reply" { 200 } else { 850 };
        tokio::time::sleep(Duration::from_millis(start_ms)).await;
        let mut replies = Vec::new();
        for idx in 0..reply_count {
            let bot = bot.clone();
            replies.push(tokio::spawn(async move {
                bot.edit_interaction_response(
                    APPLICATION,
                    &format!("overlap-{case}-{idx}"),
                    "done",
                    two_bot_discord::LanePolicy::FailFast,
                )
                .await
            }));
        }

        servers.await.unwrap().unwrap();
        for reply in replies {
            assert_eq!(reply.await.unwrap(), Ok(()), "{case}");
        }
        for message in messages {
            assert!(message.await.unwrap().is_ok(), "{case}");
        }
        let paths: Vec<_> = discord.requests().into_iter().map(|r| r.path).collect();
        let message_sends = paths.iter().filter(|p| p.as_str() == NEXT_CALL).count();
        let reply_sends = paths.iter().filter(|p| p.contains("overlap-")).count();
        assert_eq!(message_sends, 3, "{case}: {paths:?}");
        assert_eq!(reply_sends, reply_count, "{case}: {paths:?}");
        discord.shutdown().await;
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn waiting_messages_stop_on_rate_limit_or_cancelled_reply_after_lookup_end() {
    let db = database().await;
    for case in ["rate-limit", "cancelled"] {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let discord = MockRest::with_responder(move |request| {
            if request.path == SERVER_LIST {
                ScriptedResponse::json(200, json!([{"id": "2222"}]))
                    .delayed(Duration::from_millis(500))
            } else if request.path.contains("/webhooks/") {
                if case == "rate-limit" {
                    ScriptedResponse::json(
                        429,
                        json!({"message": "rate limited", "retry_after": 60.0}),
                    )
                    .delayed(Duration::from_millis(300))
                } else {
                    ScriptedResponse::json(200, json!({"id": "701"}))
                        .delayed(Duration::from_secs(30))
                }
            } else {
                ScriptedResponse::json(200, json!({"id": "702"}))
            }
        })
        .await;
        let token = format!("made-up-stop-{case}");
        let lane = PgSendAdmission::new(db.pool().clone(), &token).unwrap();
        let bot =
            ActionExecutor::with_admission(token, Some(discord.origin()), Arc::new(lane)).unwrap();
        let servers = tokio::spawn({
            let bot = bot.clone();
            async move { bot.servers().await }
        });
        wait_for_path(&discord, SERVER_LIST).await;

        let waiter = tokio::spawn({
            let bot = bot.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                bot.post_message("900", "hello", None, two_bot_discord::LanePolicy::FailFast)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(350)).await;
        let reply = tokio::spawn({
            let bot = bot.clone();
            async move {
                bot.edit_interaction_response(
                    APPLICATION,
                    &format!("stop-{case}"),
                    "done",
                    two_bot_discord::LanePolicy::FailFast,
                )
                .await
            }
        });
        wait_for_path(&discord, &format!("stop-{case}")).await;
        servers.await.unwrap().unwrap();
        let mut reply = Some(reply);
        if case == "cancelled" {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some(reply) = reply.take() {
                reply.abort();
                let _ = reply.await;
            }
        }
        let began = Instant::now();
        let result = waiter.await.unwrap();
        assert!(
            matches!(&result, Err(error) if error.is_admission_blocked()),
            "{case}: {result:?}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{case}: waited {:?}",
            began.elapsed()
        );
        let paths: Vec<_> = discord.requests().into_iter().map(|r| r.path).collect();
        assert!(
            !paths.iter().any(|p| p.as_str() == NEXT_CALL),
            "{case}: {paths:?}"
        );
        assert_eq!(
            paths
                .iter()
                .filter(|p| p.contains(&format!("stop-{case}")))
                .count(),
            1,
            "{case}: {paths:?}"
        );
        if let Some(reply) = reply.take() {
            reply.abort();
            let _ = reply.await;
        }
        discord.shutdown().await;
    }
    db.close().await.unwrap();
}
