#![cfg(feature = "db")]

//! Routed management + dynamic slash proof. REST is loopback-only; DB is
//! agent-testdb or an explicitly opted-in credential-free CI service.

#[allow(dead_code)]
mod common;

#[path = "support/invalid_saved_templates_acceptance.rs"]
mod invalid_saved_templates_acceptance;

use std::{sync::Arc, time::Duration};

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use twilight_model::{application::interaction::Interaction, channel::Message, id::Id};
use two_bot_core::{
    custom_command_store as store,
    custom_commands::AutomationMessageAcceptance,
    send_admission::{PgSendAdmission, SendAdmission as _},
    InteractionRouter, RouterGates,
};
use two_bot_discord::{
    custom_commands::{CustomCommandRuntime, TextCommandOutcome},
    ActionExecutor,
};

const MIGRATION: &str = include_str!("../../cutover/migrations/0130_custom_commands.sql");

fn gates(enabled: bool) -> RouterGates {
    RouterGates {
        configured_guild: Some(2222),
        automations: enabled,
        moderation: false,
        voice: false,
        voice_assistant: false,
        scorecard: false,
        announcements: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

fn runtime(pool: sqlx::PgPool, mock: &MockRest, enabled: bool) -> CustomCommandRuntime {
    let mut router = InteractionRouter::new(gates(enabled));
    CustomCommandRuntime::register(&mut router);
    CustomCommandRuntime::new(
        pool,
        Arc::new(router),
        ActionExecutor::with_proxy("custom-command-fixture".to_owned(), Some(mock.origin()))
            .unwrap(),
        1111,
    )
}

fn slash(id: u64, name: &str, permissions: u64, options: &[(&str, &str)]) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "token": "custom-command-fixture", "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "2222", "channel": {"id": "4444", "type": 0, "name": "commands"},
        "authorizing_integration_owners": {"0": "2222"}, "entitlements": [],
        "member": {
            "permissions": permissions.to_string(), "roles": [], "joined_at": null,
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null}
        },
        "data": {"id": "5555", "name": name, "type": 1,
            "options": options.iter().map(|(name, value)| json!({"name": name, "type": 3, "value": value})).collect::<Vec<_>>()}
    })).expect("valid Twilight interaction fixture")
}

fn message(id: u64, content: &str) -> Message {
    serde_json::from_value(json!({
        "id": id.to_string(), "guild_id": "2222", "channel_id": "4444", "type": 0,
        "author": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null},
        "content": content, "timestamp": "2026-09-30T12:00:00.000000+00:00", "edited_timestamp": null,
        "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": false
    }))
    .expect("valid Twilight message fixture")
}

async fn expire_actor_window(pool: &sqlx::PgPool) {
    age_stored_attempts(pool).await;
    // Pause only between calls: a paused clock auto-advances during socket I/O.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    tokio::time::resume();
}

async fn age_stored_attempts(pool: &sqlx::PgPool) {
    sqlx::query(
        "UPDATE automation_audit_log SET created_at = created_at - interval '5 seconds'
         WHERE action = 'command.text_attempt'",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_text_command(pool: &sqlx::PgPool, template: &str) {
    two_bot_core::custom_command_service::put(
        pool,
        true,
        "2222",
        "3333",
        &two_bot_core::custom_commands::PutCommandInput {
            name: "faq".to_owned(),
            description: "FAQ".to_owned(),
            template: template.to_owned(),
            text_trigger: Some("!faq".to_owned()),
        },
        "seed",
        &two_bot_core::now_iso(),
    )
    .await
    .unwrap();
}

fn test_options() -> PgConnectOptions {
    let ci_service = std::env::var("CI").as_deref() == Ok("true")
        && std::env::var("TWO_CUSTOM_COMMAND_TEST_CI").as_deref() == Ok("1");
    PgConnectOptions::new()
        .host(if ci_service {
            "127.0.0.1"
        } else {
            "agent-testdb"
        })
        .port(5432)
        .username("agent_test")
        .password("")
        .database("agent_test")
        .options([("statement_timeout", "5000ms")])
}

async fn test_pool() -> sqlx::PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                // The service commits its own transactions. Session-local tables
                // survive commits but disappear when this one-connection pool closes.
                sqlx::raw_sql(
                    "CREATE TEMP TABLE custom_command_scope (id INT); SET search_path = pg_temp;",
                )
                .execute(&mut *conn)
                .await?;
                sqlx::raw_sql(MIGRATION).execute(&mut *conn).await?;
                Ok(())
            })
        })
        .connect_with(test_options())
        .await
        .expect("authorized test DB")
}

fn bodies(mock: &MockRest) -> Vec<Value> {
    mock.requests()
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

/// Serializes the two tests that touch the process-global refused series.
/// Exact delta asserts are only race-free while the sibling test (which also
/// drives refused prefix candidates through `handle_message`) cannot run.
static PREFIX_REFUSED_SERIES_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn rejected_prefix_inputs_never_access_database_or_discord() {
    use AutomationMessageAcceptance::*;
    let _series_guard = PREFIX_REFUSED_SERIES_GUARD.lock().await;
    let pool = PgPoolOptions::new().connect_lazy_with(test_options());
    pool.close().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(pool.clone(), &mock, true);
    for acceptance in [Matched, Unavailable, CaptureOnly] {
        assert_eq!(
            runtime
                .handle_message(&message(50, "!faq"), acceptance, true, None)
                .await
                .unwrap(),
            TextCommandOutcome::Refused
        );
    }
    for content in ["hello !faq", " !faq", "!", "! faq", "!RaNk ignored"] {
        assert_eq!(
            runtime
                .handle_message(&message(50, content), Unmatched, true, None)
                .await
                .unwrap(),
            TextCommandOutcome::Ignored
        );
    }
    for scope in ["bot", "webhook", "foreign", "dm"] {
        let mut input = message(50, "!faq");
        match scope {
            "bot" => input.author.bot = true,
            "webhook" => input.webhook_id = Some(Id::new(6666)),
            "foreign" => input.guild_id = Some(Id::new(7777)),
            "dm" => input.guild_id = None,
            _ => unreachable!(),
        }
        assert_eq!(
            runtime
                .handle_message(&input, Unmatched, true, None)
                .await
                .unwrap(),
            TextCommandOutcome::Ignored,
            "{scope}"
        );
    }
    assert_eq!(
        runtime
            .handle_message(&message(50, "!faq"), Unmatched, false, None)
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    let disabled = self::runtime(pool, &mock, false);
    assert_eq!(
        disabled
            .handle_message(&message(50, "!faq"), AutomodDisabled, true, None)
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}

#[tokio::test]
async fn explicitly_accepted_prefixes_render_audit_and_suppress_mentions() {
    use AutomationMessageAcceptance::*;
    let pool = test_pool().await;
    seed_text_command(&pool, "Hi {user} {username} in {server} {channel}").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime(pool.clone(), &mock, true);
    for (id, acceptance) in [(51, AutomodDisabled), (52, Unmatched), (53, Exempt)] {
        expire_actor_window(&pool).await;
        assert_eq!(
            runtime
                .handle_message(
                    &message(id, "!FaQ ignored arguments"),
                    acceptance,
                    true,
                    Some("Test guild")
                )
                .await
                .unwrap(),
            TextCommandOutcome::Delivered
        );
    }
    expire_actor_window(&pool).await;
    assert_eq!(
        runtime
            .handle_message(
                &message(54, "!unknown"),
                Unmatched,
                true,
                Some("Test guild")
            )
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    expire_actor_window(&pool).await;
    sqlx::query("UPDATE automation_commands SET enabled = FALSE WHERE name = 'faq'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        runtime
            .handle_message(&message(55, "!faq"), Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::Ignored
    );
    let calls = bodies(&mock);
    assert_eq!(calls.len(), 3);
    for (index, body) in calls.iter().enumerate() {
        assert_eq!(body["content"], "Hi <@3333> tester in Test guild <#4444>");
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
        assert_eq!(body["enforce_nonce"], true);
        assert_eq!(body["nonce"], 51 + index as u64);
    }
    let facts: Vec<(String, String)> = sqlx::query_as(
        "SELECT action, outcome FROM automation_audit_log WHERE id LIKE 'custom:text:%' ORDER BY id",
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(facts.len(), 6);
    assert_eq!(
        facts
            .iter()
            .filter(|(action, outcome)| action == "command.run" && outcome == "ok")
            .count(),
        3
    );
    assert_eq!(
        facts
            .iter()
            .filter(|(action, outcome)| action == "command.text_attempt" && outcome == "unknown")
            .count(),
        3
    );
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn prefix_attempt_survives_concurrency_restart_and_unknown_outcomes() {
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "hello").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let first = runtime(pool.clone(), &mock, true);
    let second = runtime(pool.clone(), &mock, true);
    let input = message(60, "!faq");
    let (a, b) = tokio::join!(
        first.handle_message(&input, Unmatched, true, Some("Test guild")),
        second.handle_message(&input, Unmatched, true, Some("Test guild")),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    assert!(outcomes.contains(&TextCommandOutcome::Delivered));
    assert!(outcomes.contains(&TextCommandOutcome::AlreadyAttempted));
    let restarted = runtime(pool.clone(), &mock, true);
    assert_eq!(
        restarted
            .handle_message(&input, Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::AlreadyAttempted
    );
    expire_actor_window(&pool).await;
    assert!(
        store::queue_text_attempt(&pool, "2222", "3333", "faq", 61, &two_bot_core::now_iso())
            .await
            .unwrap()
    );
    assert!(store::start_text_attempt(&pool, 61).await.unwrap());
    assert_eq!(
        restarted
            .handle_message(&message(61, "!faq"), Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::AlreadyAttempted
    );
    assert_eq!(mock.requests().len(), 1);

    // A process that stopped while the member waited for a turn sent nothing.
    expire_actor_window(&pool).await;
    assert!(
        store::queue_text_attempt(&pool, "2222", "3333", "faq", 62, &two_bot_core::now_iso())
            .await
            .unwrap()
    );
    let repeated = message(62, "!faq");
    let another = runtime(pool.clone(), &mock, true);
    let (a, b) = tokio::join!(
        restarted.handle_message(&repeated, Unmatched, true, Some("Test guild")),
        another.handle_message(&repeated, Unmatched, true, Some("Test guild")),
    );
    let outcomes = [a.unwrap(), b.unwrap()];
    assert!(outcomes.contains(&TextCommandOutcome::Delivered));
    assert!(outcomes.contains(&TextCommandOutcome::AlreadyAttempted));
    assert_eq!(mock.requests().len(), 2);
    mock.shutdown().await;
    pool.close().await;
}

/// Two processes with one database, each with its own pool and its own memory.
#[tokio::test]
async fn two_processes_answer_an_actor_once_per_cooldown() {
    use AutomationMessageAcceptance::Unmatched;
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("TWO_TEST_DATABASE_URL must name the disposable test bootstrap; never skip");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("isolated migrated disposable DB");
    let other_pool = db.independent_pool().await.expect("second process pool");
    let pool = db.pool().clone();
    seed_text_command(&pool, "hello").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let send = |runtime: CustomCommandRuntime, input: Message| async move {
        runtime
            .handle_message(&input, Unmatched, true, Some("Test guild"))
            .await
            .unwrap()
    };

    // Different messages at the same moment, one to each process.
    for round in 0..20 {
        let old = runtime(pool.clone(), &mock, true);
        let new = runtime(other_pool.clone(), &mock, true);
        let id = 1000 + round * 10;
        let sent = mock.requests().len();
        let (a, b) = tokio::join!(
            send(old.clone(), message(id, "!faq")),
            send(new.clone(), message(id + 1, "!faq")),
        );
        let outcomes = [a, b];
        assert!(
            outcomes.contains(&TextCommandOutcome::Delivered),
            "{outcomes:?}"
        );
        assert!(
            outcomes.contains(&TextCommandOutcome::CoolingDown),
            "{outcomes:?}"
        );
        assert_eq!(
            mock.requests().len(),
            sent + 1,
            "one answer in round {round}"
        );
        age_stored_attempts(&pool).await;
    }

    // One after the other, and the refusal starts no window of its own.
    let old = runtime(pool.clone(), &mock, true);
    let new = runtime(other_pool.clone(), &mock, true);
    assert_eq!(
        send(old, message(2000, "!faq")).await,
        TextCommandOutcome::Delivered
    );
    assert_eq!(
        send(new.clone(), message(2001, "!faq")).await,
        TextCommandOutcome::CoolingDown
    );
    let mut someone_else = message(2002, "!faq");
    someone_else.author.id = Id::new(4444);
    assert_eq!(
        send(new.clone(), someone_else).await,
        TextCommandOutcome::Delivered
    );
    age_stored_attempts(&pool).await;
    assert_eq!(
        send(new, message(2003, "!faq")).await,
        TextCommandOutcome::Delivered
    );

    // The answered message again, to the other process: no answer, no window.
    age_stored_attempts(&pool).await;
    let old = runtime(pool.clone(), &mock, true);
    let new = runtime(other_pool.clone(), &mock, true);
    assert_eq!(
        send(old.clone(), message(3000, "!faq")).await,
        TextCommandOutcome::Delivered
    );
    for again in [&new, &old] {
        assert_eq!(
            send(again.clone(), message(3000, "!faq")).await,
            TextCommandOutcome::AlreadyAttempted
        );
        assert_eq!(
            send(again.clone(), message(3001, "!faq")).await,
            TextCommandOutcome::CoolingDown
        );
    }
    age_stored_attempts(&pool).await;
    assert_eq!(
        send(new, message(3002, "!faq")).await,
        TextCommandOutcome::Delivered
    );

    mock.shutdown().await;
    other_pool.close().await;
    db.close().await.expect("drop only the owned test database");
}

/// `message` as a process left it that stopped `age` seconds ago while it waited.
async fn left_queued(pool: &sqlx::PgPool, message: u64, age: i32) {
    let now = two_bot_core::now_iso();
    assert!(
        store::queue_text_attempt(pool, "2222", "3333", "faq", message, &now)
            .await
            .unwrap()
    );
    sqlx::query(
        "UPDATE automation_audit_log SET created_at = created_at - make_interval(secs => $2)
         WHERE id = $1",
    )
    .bind(format!("custom:text:attempt:{message}"))
    .bind(f64::from(age))
    .execute(pool)
    .await
    .unwrap();
}

/// When the window of a stored attempt started, and how far the attempt got.
async fn stored_attempt(pool: &sqlx::PgPool, message: u64) -> (String, String) {
    sqlx::query_as("SELECT created_at::text, reason FROM automation_audit_log WHERE id = $1")
        .bind(format!("custom:text:attempt:{message}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A repeat that comes after a restart is a new use of the command, so it takes the
/// member's window in every process.
#[tokio::test]
async fn a_repeat_of_a_queued_command_shares_the_cooldown_with_other_processes() {
    use TextCommandOutcome::{AlreadyAttempted, CoolingDown, Delivered};
    let db = lane_database().await;
    let pool = db.pool();
    let other_pool = db.independent_pool().await.expect("second process pool");
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let mut wrong = Vec::new();
    for (round, age) in [60, 4, 60, 4, 60, 4].into_iter().enumerate() {
        let id = 7000 + round as u64 * 10;
        let start = || {
            (
                runtime(pool.clone(), &mock, true),
                runtime(other_pool.clone(), &mock, true),
            )
        };

        // The repeat first, then another message to the other process. The old window
        // of the 4 second old attempt would end before the new one does.
        left_queued(pool, id, age).await;
        let (a, b) = start();
        let sent = mock.requests().len();
        let first = say(&a, message(id, "!faq")).await;
        if age == 4 {
            tokio::time::sleep(Duration::from_millis(1_200)).await;
        }
        let second = say(&b, message(id + 1, "!faq")).await;
        if (&first, &second) != (&Ok(Delivered), &Ok(CoolingDown))
            || mock.requests().len() != sent + 1
        {
            wrong.push(format!("repeat first, {age} s: {first:?}, {second:?}"));
        }

        // The other way around. The refused repeat stays unsent and takes no window.
        age_stored_attempts(pool).await;
        left_queued(pool, id + 2, age + 5).await;
        let before = stored_attempt(pool, id + 2).await;
        let (a, b) = start();
        let sent = mock.requests().len();
        let first = say(&b, message(id + 3, "!faq")).await;
        let second = say(&a, message(id + 2, "!faq")).await;
        if (&first, &second) != (&Ok(Delivered), &Ok(CoolingDown))
            || mock.requests().len() != sent + 1
            || stored_attempt(pool, id + 2).await != before
        {
            wrong.push(format!("repeat second, {age} s: {first:?}, {second:?}"));
        }

        // Both at the same moment.
        age_stored_attempts(pool).await;
        left_queued(pool, id + 4, age + 5).await;
        let (a, b) = start();
        let sent = mock.requests().len();
        let (first, second) = tokio::join!(
            say(&a, message(id + 4, "!faq")),
            say(&b, message(id + 5, "!faq")),
        );
        let outcomes = [first, second];
        if !outcomes.contains(&Ok(Delivered))
            || !outcomes.contains(&Ok(CoolingDown))
            || mock.requests().len() != sent + 1
        {
            wrong.push(format!("same moment, {age} s: {outcomes:?}"));
        }

        // The same repeat to both processes: one answer, then one window.
        age_stored_attempts(pool).await;
        left_queued(pool, id + 6, age + 5).await;
        let (a, b) = start();
        let sent = mock.requests().len();
        let (first, second) = tokio::join!(
            say(&a, message(id + 6, "!faq")),
            say(&b, message(id + 6, "!faq")),
        );
        let outcomes = [first, second];
        let started = stored_attempt(pool, id + 6).await;
        let third = say(&start().1, message(id + 7, "!faq")).await;
        let again = say(&start().0, message(id + 6, "!faq")).await;
        if !outcomes.contains(&Ok(Delivered))
            || !outcomes.contains(&Ok(AlreadyAttempted))
            || (&third, &again) != (&Ok(CoolingDown), &Ok(AlreadyAttempted))
            || mock.requests().len() != sent + 1
            || stored_attempt(pool, id + 6).await != started
        {
            wrong.push(format!(
                "one repeat to both, {age} s: {outcomes:?}, {third:?}, {again:?}"
            ));
        }

        // The window ends.
        age_stored_attempts(pool).await;
        let (_, b) = start();
        assert_eq!(say(&b, message(id + 8, "!faq")).await, Ok(Delivered));
        age_stored_attempts(pool).await;
    }
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    mock.shutdown().await;
    other_pool.close().await;
    db.close().await.expect("drop only the owned test database");
}

/// After a restart Discord repeats a member's messages: one that may already have been
/// answered, one that still waits, and one that the cooldown refused.
#[tokio::test]
async fn a_repeat_of_a_started_command_leaves_the_waiting_one_its_turn() {
    use TextCommandOutcome::{AlreadyAttempted, CoolingDown, Delivered};
    let db = lane_database().await;
    let pool = db.pool();
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    // Seconds since the waiting command took the stored window: it ended, or it still
    // refuses the member's other messages.
    for (started, age, refusal) in [(8000, 60, AlreadyAttempted), (8010, 1, CoolingDown)] {
        let (waiting, refused) = (started + 1, started + 2);
        left_queued(pool, started, age + 6).await;
        assert!(store::start_text_attempt(pool, started).await.unwrap());
        left_queued(pool, waiting, age).await;
        let bot_pool = db.independent_pool().await.expect("restarted bot pool");
        let bot = runtime(bot_pool.clone(), &mock, true);
        let sent = mock.requests().len();

        // The first repeat is still being looked up when the others arrive.
        let mut slow = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE automation_audit_log IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *slow)
            .await
            .unwrap();
        let (first, (second, third, ())) =
            tokio::join!(say(&bot, message(started, "!faq")), async {
                until_a_lookup_waits(&mut slow).await;
                tokio::join!(
                    say(&bot, message(waiting, "!faq")),
                    say(&bot, message(refused, "!faq")),
                    async {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        slow.commit().await.unwrap();
                    },
                )
            });
        assert_eq!(
            [first, second, third],
            [Ok(refusal), Ok(Delivered), Ok(CoolingDown)],
            "the started, the waiting and the refused command, {age} s"
        );
        let answers = bodies(&mock);
        assert_eq!(answers.len(), sent + 1);
        assert_eq!(answers[sent]["nonce"], waiting);

        // The answer takes the member's window in every process, and this one refuses
        // without its database.
        let other = runtime(pool.clone(), &mock, true);
        assert_eq!(
            say(&other, message(started + 3, "!faq")).await,
            Ok(CoolingDown)
        );
        bot_pool.close().await;
        for id in [started, refused, started + 4] {
            assert_eq!(say(&bot, message(id, "!faq")).await, Ok(CoolingDown));
        }
        assert_eq!(mock.requests().len(), sent + 1);
        age_stored_attempts(pool).await;
    }
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

/// Messages that wait for a lookup of their member are refused with it, without lookups of
/// their own.
#[tokio::test]
async fn a_refused_lookup_answers_for_the_messages_that_waited_for_it() {
    use TextCommandOutcome::CoolingDown;
    let db = lane_database().await;
    let pool = db.pool();
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    left_queued(pool, 8100, 1).await;
    let bot = runtime(pool.clone(), &mock, true);

    let mut slow = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE automation_audit_log IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *slow)
        .await
        .unwrap();
    let (first, (second, third, ())) = tokio::join!(say(&bot, message(8101, "!faq")), async {
        until_a_lookup_waits(&mut slow).await;
        // A lookup of its own would find no command and ignore the message.
        sqlx::query("UPDATE automation_commands SET enabled = FALSE")
            .execute(&mut *slow)
            .await
            .unwrap();
        tokio::join!(
            say(&bot, message(8102, "!faq")),
            say(&bot, message(8103, "!faq")),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                slow.commit().await.unwrap();
            },
        )
    });
    assert_eq!([first, second, third], [const { Ok(CoolingDown) }; 3]);
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

/// The lookup of one message is stuck for longer than the cooldown. What is sent
/// meanwhile counts from when it was sent.
#[tokio::test]
async fn messages_behind_a_stuck_lookup_count_from_when_they_were_sent() {
    use TextCommandOutcome::{CoolingDown, Delivered};
    let db = lane_database().await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let (refused, answered) = tokio::join!(
        // An attempt from a second ago refuses the stuck lookup. Its window ends 4 s
        // from now, so it covers the message after 2 s and not the one after 6.5 s.
        behind_a_stuck_lookup(&db, &mock, 3333, 8201, Some(8200)),
        // Nothing refuses the stuck lookup. Its own window ends after 5 s.
        behind_a_stuck_lookup(&db, &mock, 4444, 8301, None),
    );
    assert_eq!(
        (refused, answered),
        (
            [Ok(CoolingDown), Ok(CoolingDown), Ok(Delivered)],
            [Ok(Delivered), Ok(CoolingDown), Ok(Delivered)],
        ),
        "behind a refused lookup, and behind an answered one"
    );
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

/// An unknown `!word` takes the member's window in memory only. The message that waits
/// behind its slow lookup was sent inside that window, also if another member's message
/// comes after the window ended and before the wait does.
#[tokio::test]
async fn another_member_does_not_end_the_window_of_a_waiting_message() {
    use TextCommandOutcome::{CoolingDown, Delivered, Ignored};
    let db = lane_database().await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    left_queued(db.pool(), 8400, 60).await;
    let bot_pool = patient_pool(&db).await;
    let bot = runtime(bot_pool.clone(), &mock, true);
    let mut slow = db.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE automation_commands IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *slow)
        .await
        .unwrap();
    let send = |id: u64, member: u64, content: &str, after: u64| {
        let (bot, mut input) = (bot.clone(), message(id, content));
        input.author.id = Id::new(member);
        async move {
            tokio::time::sleep(Duration::from_millis(after)).await;
            say(&bot, input).await
        }
    };
    let (unknown, waiting, other, ()) = tokio::join!(
        send(8401, 3333, "!nothing", 0),
        send(8402, 3333, "!faq", 500),
        send(8403, 4444, "!faq", 5_100),
        async {
            tokio::time::sleep(Duration::from_millis(5_300)).await;
            slow.commit().await.unwrap();
        },
    );
    assert_eq!(
        (unknown, waiting, other),
        (Ok(Ignored), Ok(CoolingDown), Ok(Delivered))
    );
    bot_pool.close().await;
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

/// A pool whose statements may take as long as the bot's own.
async fn patient_pool(db: &two_bot_testsupport::TestDatabase) -> sqlx::PgPool {
    let options = db.pool().connect_options().as_ref().clone();
    PgPoolOptions::new()
        .connect_with(options.options([("statement_timeout", "15000ms")]))
        .await
        .unwrap()
}

/// Messages of one member at once, after 2 s and after 6.5 s. The first lookup is stuck
/// for 6.8 s.
async fn behind_a_stuck_lookup(
    db: &two_bot_testsupport::TestDatabase,
    mock: &MockRest,
    member: u64,
    first: u64,
    prior: Option<u64>,
) -> [Result<TextCommandOutcome, String>; 3] {
    let bot_pool = patient_pool(db).await;
    let bot = runtime(bot_pool.clone(), mock, true);
    let mut stuck = db.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("custom:text:attempt:2222:{member}"))
        .execute(&mut *stuck)
        .await
        .unwrap();
    // Queue the prior attempt only after setup finishes so pool connect and
    // lock acquisition do not consume the remaining 4 s cooldown window.
    if let Some(prior) = prior {
        left_queued(db.pool(), prior, 1).await;
    }
    let send = |id: u64, after: u64| {
        let (bot, mut input) = (bot.clone(), message(id, "!faq"));
        input.author.id = Id::new(member);
        async move {
            tokio::time::sleep(Duration::from_millis(after)).await;
            say(&bot, input).await
        }
    };
    let (a, b, c, ()) = tokio::join!(
        send(first, 0),
        send(first + 1, 2_000),
        send(first + 2, 6_500),
        async {
            tokio::time::sleep(Duration::from_millis(6_800)).await;
            stuck.commit().await.unwrap();
        },
    );
    bot_pool.close().await;
    [a, b, c]
}

/// Returns once another connection waits for the attempts that `holder` has locked.
async fn until_a_lookup_waits(holder: &mut sqlx::PgConnection) {
    let waits = async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_locks
             WHERE relation = 'automation_audit_log'::regclass AND NOT granted)",
        )
        .fetch_one(&mut *holder)
        .await
        .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), waits)
        .await
        .expect("a lookup waits");
}

/// The window moves only to a later repeat, and only until the send may start.
#[tokio::test]
async fn repeats_stop_moving_the_window_once_the_send_may_start() {
    let db = lane_database().await;
    let pool = db.pool();
    let at = |second: u32| format!("2026-10-01T00:00:{second:02}Z");
    let queue = |second| {
        let at = at(second);
        async move {
            store::queue_text_attempt(pool, "2222", "3333", "faq", 90, &at)
                .await
                .unwrap()
        }
    };
    let window = || async move { stored_attempt(pool, 90).await.0[17..19].to_owned() };
    assert!(queue(10).await);
    assert!(queue(20).await);
    assert_eq!(window().await, "20");
    assert!(queue(15).await, "a late writer may still wait");
    assert_eq!(window().await, "20", "but moves nothing back");
    assert!(store::start_text_attempt(pool, 90).await.unwrap());
    assert!(!queue(30).await);
    assert!(!store::start_text_attempt(pool, 90).await.unwrap());
    assert_eq!(window().await, "20");
    db.close().await.expect("drop only the owned test database");
}

/// One process of the bot behind the real send lane, which all processes with
/// this database share.
fn runtime_behind_lane(pool: &sqlx::PgPool, mock: &MockRest) -> CustomCommandRuntime {
    let mut router = InteractionRouter::new(gates(true));
    CustomCommandRuntime::register(&mut router);
    let executor = ActionExecutor::with_admission(
        LANE_TOKEN.to_owned(),
        Some(mock.origin()),
        Arc::new(lane(pool)),
    )
    .unwrap();
    CustomCommandRuntime::new(pool.clone(), Arc::new(router), executor, 1111)
}

const LANE_TOKEN: &str = "custom-command-fixture";

fn lane(pool: &sqlx::PgPool) -> PgSendAdmission {
    PgSendAdmission::new(pool.clone(), LANE_TOKEN).unwrap()
}

/// Another Discord call of the bot that has the lane for `time`.
async fn hold_lane(pool: &sqlx::PgPool, time: Duration) -> tokio::task::JoinHandle<()> {
    let permit = lane(pool).admit().await.expect("the lane is free");
    tokio::spawn(async move {
        tokio::time::sleep(time).await;
        permit
            .finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .expect("the lane is given back");
    })
}

async fn say(runtime: &CustomCommandRuntime, input: Message) -> Result<TextCommandOutcome, String> {
    let acceptance = AutomationMessageAcceptance::Unmatched;
    runtime
        .handle_message(&input, acceptance, true, Some("Test guild"))
        .await
        .map_err(|error| error.to_string())
}

/// The stored result of a text command: outcome and reason.
async fn text_result(pool: &sqlx::PgPool, message: u64) -> Option<(String, Option<String>)> {
    store::load_audit(pool, &format!("custom:text:result:{message}"))
        .await
        .unwrap()
}

async fn lane_database() -> two_bot_testsupport::TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("TWO_TEST_DATABASE_URL must name the disposable test bootstrap; never skip");
    let db =
        two_bot_testsupport::TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("isolated migrated disposable DB");
    seed_text_command(db.pool(), "hello").await;
    db
}

#[tokio::test]
async fn a_text_command_waits_for_a_busy_lane_and_is_answered_once() {
    let db = lane_database().await;
    let pool = db.pool();
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime_behind_lane(pool, &mock);

    let other_call = hold_lane(pool, Duration::from_millis(500)).await;
    assert_eq!(
        say(&runtime, message(80, "!faq")).await,
        Ok(TextCommandOutcome::Delivered)
    );
    other_call.await.unwrap();
    assert_eq!(bodies(&mock).len(), 1);
    assert_eq!(bodies(&mock)[0]["content"], "hello");
    assert_eq!(text_result(pool, 80).await, Some(("ok".into(), None)));

    assert_eq!(
        say(&runtime, message(80, "!faq")).await,
        Ok(TextCommandOutcome::AlreadyAttempted)
    );
    assert_eq!(mock.requests().len(), 1, "exactly one answer");
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn a_text_command_gives_up_on_a_lane_that_stays_busy_and_says_not_sent() {
    let db = lane_database().await;
    let pool = db.pool();
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime_behind_lane(pool, &mock);

    let other_call = lane(pool).admit().await.expect("the lane is free");
    let result = tokio::time::timeout(Duration::from_secs(5), say(&runtime, message(81, "!faq")))
        .await
        .expect("the wait has an end");
    let error = result.expect_err("nothing was sent");
    assert!(error.contains("not sent"), "{error}");
    assert!(!error.contains("unknown"), "{error}");
    assert_eq!(
        text_result(pool, 81).await,
        Some(("failed".into(), Some("not_sent".into())))
    );

    // A free lane does not bring the old message back.
    other_call
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .unwrap();
    assert_eq!(
        say(&runtime, message(81, "!faq")).await,
        Ok(TextCommandOutcome::AlreadyAttempted)
    );
    assert!(mock.requests().is_empty());
    age_stored_attempts(pool).await;
    assert_eq!(
        say(&runtime_behind_lane(pool, &mock), message(82, "!faq")).await,
        Ok(TextCommandOutcome::Delivered)
    );
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn an_unknown_outcome_after_a_busy_lane_is_never_sent_again() {
    let db = lane_database().await;
    let pool = db.pool();
    let answer = ScriptedResponse::json(200, json!({"id": "9000"}));
    for (id, case, response) in [
        (83, "server error", ScriptedResponse::status(500)),
        (84, "broken connection", answer.clone().truncated_body()),
        (85, "timeout", answer.delayed(Duration::from_secs(6))),
    ] {
        age_stored_attempts(pool).await;
        sqlx::query("DELETE FROM public.discord_send_admission")
            .execute(pool)
            .await
            .unwrap();
        let mock = MockRest::start(vec![], response).await;
        let runtime = runtime_behind_lane(pool, &mock);
        let other_call = hold_lane(pool, Duration::from_millis(200)).await;
        let error = say(&runtime, message(id, "!faq")).await.unwrap_err();
        other_call.await.unwrap();
        assert!(error.contains("unknown"), "{case}: {error}");
        assert_eq!(text_result(pool, id).await, None, "{case}");
        assert_eq!(
            say(&runtime, message(id, "!faq")).await,
            Ok(TextCommandOutcome::AlreadyAttempted),
            "{case}"
        );
        assert_eq!(mock.requests().len(), 1, "{case}: sent again");
        mock.shutdown().await;
    }
    db.close().await.expect("drop only the owned test database");
}

/// The answer may start late in the wait. It still gets its own time on the wire.
#[tokio::test]
async fn a_slow_answer_after_a_busy_lane_is_not_cut_short() {
    let db = lane_database().await;
    let pool = db.pool();
    let slow = ScriptedResponse::json(200, json!({"id": "9000"})).delayed(Duration::from_secs(2));
    let mock = MockRest::start(vec![], slow).await;
    let runtime = runtime_behind_lane(pool, &mock);
    let other_call = hold_lane(pool, Duration::from_millis(1_500)).await;
    assert_eq!(
        say(&runtime, message(86, "!faq")).await,
        Ok(TextCommandOutcome::Delivered)
    );
    other_call.await.unwrap();
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn two_processes_behind_a_busy_lane_answer_an_actor_once_per_cooldown() {
    let db = lane_database().await;
    let pool = db.pool();
    let other_pool = db.independent_pool().await.expect("second process pool");
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    for round in 0..5 {
        let old = runtime_behind_lane(pool, &mock);
        let new = runtime_behind_lane(&other_pool, &mock);
        let id = 4000 + round * 10;
        let sent = mock.requests().len();
        let mut someone_else = message(id + 2, "!faq");
        someone_else.author.id = Id::new(4444);
        let other_call = hold_lane(pool, Duration::from_millis(300)).await;
        let (a, b, c) = tokio::join!(
            say(&old, message(id, "!faq")),
            say(&new, message(id + 1, "!faq")),
            say(&new, someone_else),
        );
        other_call.await.unwrap();
        let outcomes = [a, b];
        for expected in [
            TextCommandOutcome::Delivered,
            TextCommandOutcome::CoolingDown,
        ] {
            assert!(outcomes.contains(&Ok(expected)), "{outcomes:?}");
        }
        assert_eq!(c, Ok(TextCommandOutcome::Delivered), "another member");
        assert_eq!(mock.requests().len(), sent + 2, "round {round}");
        age_stored_attempts(pool).await;
    }
    mock.shutdown().await;
    other_pool.close().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn prefix_uncertain_delivery_remains_unresolved_and_never_reposts() {
    use two_bot_discord::custom_commands::CustomCommandError;
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "hello").await;
    for (id, response) in [
        (67, ScriptedResponse::status(500)),
        (68, ScriptedResponse::rate_limited(0.01, "0.01")),
        (
            69,
            ScriptedResponse::json(200, json!({"id": "9000"}))
                .delayed(std::time::Duration::from_secs(6)),
        ),
    ] {
        age_stored_attempts(&pool).await;
        let mock = MockRest::start(vec![], response).await;
        let runtime = runtime(pool.clone(), &mock, true);
        assert!(matches!(
            runtime
                .handle_message(&message(id, "!faq"), Unmatched, true, Some("Test guild"))
                .await,
            Err(CustomCommandError::DeliveryUnknown)
        ));
        assert_eq!(
            runtime
                .handle_message(&message(id, "!faq"), Unmatched, true, Some("Test guild"))
                .await
                .unwrap(),
            TextCommandOutcome::AlreadyAttempted
        );
        let result: Option<String> =
            sqlx::query_scalar("SELECT outcome FROM automation_audit_log WHERE id = $1")
                .bind(format!("custom:text:result:{id}"))
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert!(
            result.is_none(),
            "uncertain delivery must not be resolved as failed"
        );
        let attempt: String =
            sqlx::query_scalar("SELECT outcome FROM automation_audit_log WHERE id = $1")
                .bind(format!("custom:text:attempt:{id}"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(attempt, "unknown");
        assert_eq!(mock.requests().len(), 1);
        mock.shutdown().await;
    }
    pool.close().await;
}

#[tokio::test]
async fn prefix_storage_failure_never_permits_an_untracked_or_repeated_post() {
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "hello").await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime(pool.clone(), &mock, true);
    sqlx::query("ALTER TABLE automation_audit_log ADD CONSTRAINT refuse_attempt CHECK (action <> 'command.text_attempt')")
        .execute(&pool).await.unwrap();
    assert!(runtime
        .handle_message(&message(65, "!faq"), Unmatched, true, Some("Test guild"))
        .await
        .is_err());
    assert!(mock.requests().is_empty());
    sqlx::query("ALTER TABLE automation_audit_log DROP CONSTRAINT refuse_attempt")
        .execute(&pool)
        .await
        .unwrap();
    expire_actor_window(&pool).await;
    sqlx::query("ALTER TABLE automation_audit_log ADD CONSTRAINT refuse_result CHECK (action <> 'command.run')")
        .execute(&pool).await.unwrap();
    assert!(runtime
        .handle_message(&message(66, "!faq"), Unmatched, true, Some("Test guild"))
        .await
        .is_err());
    let restarted = self::runtime(pool.clone(), &mock, true);
    assert_eq!(
        restarted
            .handle_message(&message(66, "!faq"), Unmatched, true, Some("Test guild"))
            .await
            .unwrap(),
        TextCommandOutcome::AlreadyAttempted
    );
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn permissions_and_disabled_management_refuse_before_database_access() {
    let pool = PgPoolOptions::new().connect_lazy_with(test_options());
    for (enabled, permissions, expected) in [
        (true, 0, "Manage Server"),
        (false, 32, "Automations are disabled"),
    ] {
        let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
        let runtime = runtime(pool.clone(), &mock, enabled);
        assert!(runtime
            .handle_interaction(&slash(10, "command-list", permissions, &[]), None)
            .await
            .unwrap());
        let calls = bodies(&mock);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["type"], 4);
        assert_eq!(calls[0]["data"]["flags"], 64);
        assert!(calls[0]["data"]["content"]
            .as_str()
            .unwrap()
            .contains(expected));
        assert!(!runtime
            .handle_interaction(&slash(11, "rank", 32, &[]), None)
            .await
            .unwrap());
        assert_eq!(mock.requests().len(), 1);
        mock.shutdown().await;
    }
    pool.close().await;
}

#[tokio::test]
async fn collision_and_audit_failure_do_not_mutate_and_publish_failure_is_honest() {
    let pool = test_pool().await;
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id": "9000"}))).await;
    let runtime = runtime(pool.clone(), &mock, true);
    runtime
        .handle_interaction(
            &slash(
                30,
                "command",
                32,
                &[("name", "rank"), ("template", "shadow")],
            ),
            None,
        )
        .await
        .unwrap();
    assert!(store::get_command(&pool, "2222", "rank")
        .await
        .unwrap()
        .is_none());
    assert!(!mock
        .requests()
        .iter()
        .any(|request| request.method == "PUT"));
    assert!(runtime
        .handle_interaction(
            &slash(
                30,
                "command",
                32,
                &[("name", "faq"), ("template", "never committed")]
            ),
            None
        )
        .await
        .is_err());
    assert!(store::get_command(&pool, "2222", "faq")
        .await
        .unwrap()
        .is_none());
    mock.shutdown().await;

    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            ScriptedResponse::status(403),
            ScriptedResponse::json(200, json!({"id": "9000"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = self::runtime(pool.clone(), &mock, true);
    runtime
        .handle_interaction(
            &slash(31, "command", 32, &[("name", "faq"), ("template", "saved")]),
            None,
        )
        .await
        .unwrap();
    assert!(store::get_command(&pool, "2222", "faq")
        .await
        .unwrap()
        .is_some());
    assert!(bodies(&mock)[2]["content"]
        .as_str()
        .unwrap()
        .contains("Registry publication failed"));
    mock.shutdown().await;
    pool.close().await;
}

type RunAuditRow = (
    String,
    Option<String>,
    String,
    Option<String>,
    String,
    Option<String>,
);

async fn run_audit_row(pool: &sqlx::PgPool, interaction_id: u64) -> Option<RunAuditRow> {
    sqlx::query_as(
        "SELECT guild_id, actor_id, action, target_key, outcome, reason \
         FROM automation_audit_log WHERE id = $1",
    )
    .bind(format!("custom:run:{interaction_id}"))
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn command_run_row_count(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM automation_audit_log WHERE action = 'command.run'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn refused_slash_defer_leaves_failed_command_run_row() {
    let pool = test_pool().await;
    seed_text_command(&pool, "audit marker xyzzy {user}").await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(403)],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(&slash(140, "faq", 0, &[]), Some("Test guild"))
        .await
        .is_err());
    assert_eq!(mock.requests().len(), 1, "only the refused defer is sent");
    mock.shutdown().await;

    let row = run_audit_row(&pool, 140)
        .await
        .expect("a refused defer leaves a failed command.run row");
    assert_eq!(
        row,
        (
            "2222".to_owned(),
            Some("3333".to_owned()),
            "command.run".to_owned(),
            Some("faq".to_owned()),
            "failed".to_owned(),
            Some("delivery_failed".to_owned()),
        )
    );
    assert_eq!(command_run_row_count(&pool).await, 1);
    let joined = [
        "custom:run:140",
        row.0.as_str(),
        row.1.as_deref().unwrap_or_default(),
        row.2.as_str(),
        row.3.as_deref().unwrap_or_default(),
        row.4.as_str(),
        row.5.as_deref().unwrap_or_default(),
    ]
    .join(" ");
    assert!(
        !joined.contains("xyzzy"),
        "audit row stores no template/message content: {joined}"
    );
    assert!(
        !joined.contains("<@"),
        "audit row stores no rendered mention: {joined}"
    );
    pool.close().await;
}

#[tokio::test]
async fn ambiguous_slash_defer_leaves_no_command_run_row() {
    let pool = test_pool().await;
    seed_text_command(&pool, "audit marker xyzzy {user}").await;
    for (id, response) in [
        (141, ScriptedResponse::status(500)),
        (
            142,
            ScriptedResponse::status(204).delayed(std::time::Duration::from_secs(6)),
        ),
    ] {
        let mock = MockRest::start(vec![response], ScriptedResponse::status(500)).await;
        let runtime = runtime(pool.clone(), &mock, true);
        assert!(runtime
            .handle_interaction(&slash(id, "faq", 0, &[]), Some("Test guild"))
            .await
            .is_err());
        assert_eq!(
            mock.requests().len(),
            1,
            "the uncertain defer is not retried"
        );
        mock.shutdown().await;
        assert!(
            run_audit_row(&pool, id).await.is_none(),
            "an ambiguous defer must not append a definitive command.run row"
        );
    }
    assert_eq!(command_run_row_count(&pool).await, 0);

    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            ScriptedResponse::json(200, json!({"id": "9000"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = self::runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(&slash(141, "faq", 0, &[]), Some("Test guild"))
        .await
        .unwrap());
    mock.shutdown().await;
    let row = run_audit_row(&pool, 141)
        .await
        .expect("the retry records its success");
    assert_eq!(row.4, "ok");
    assert_eq!(command_run_row_count(&pool).await, 1, "no double-record");
    pool.close().await;
}

#[tokio::test]
async fn prefix_empty_args_only_template_refuses_as_render_failed() {
    use AutomationMessageAcceptance::Unmatched;
    let pool = test_pool().await;
    seed_text_command(&pool, "{args}").await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(pool.clone(), &mock, true);
    for id in [162u64, 163] {
        expire_actor_window(&pool).await;
        let content = if id == 162 { "!faq" } else { "!faq   " };
        assert!(matches!(
            runtime
                .handle_message(&message(id, content), Unmatched, true, Some("Test guild"))
                .await,
            Err(two_bot_discord::custom_commands::CustomCommandError::Render)
        ));
        let failed: (String, String, Option<String>) = sqlx::query_as(
            "SELECT action, outcome, reason FROM automation_audit_log WHERE id = $1",
        )
        .bind(format!("custom:text:result:{id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            failed,
            (
                "command.run".to_owned(),
                "failed".to_owned(),
                Some("render_failed".to_owned())
            )
        );
    }
    assert_eq!(mock.requests().len(), 0, "refusals send nothing");
    mock.shutdown().await;
    pool.close().await;
}

#[tokio::test]
async fn slash_args_validation_refuses_before_defer_with_no_audit() {
    let pool = test_pool().await;
    seed_text_command(&pool, "Says {args}").await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204), // malformed correction
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(pool.clone(), &mock, true);
    assert!(runtime
        .handle_interaction(
            &slash(151, "faq", 0, &[("arguments", "a"), ("arguments", "b")]),
            Some("Test guild")
        )
        .await
        .unwrap());
    assert!(runtime
        .handle_interaction(
            &slash(152, "faq", 0, &[("arguments", &"x".repeat(501))]),
            Some("Test guild")
        )
        .await
        .unwrap());
    assert_eq!(
        mock.requests().len(),
        2,
        "two direct corrections, no defer and no edit"
    );
    for (request, expected) in mock.requests().iter().zip([
        "Invalid arguments: expected a single text value. Example: /quote arguments:hello",
        "Arguments must be at most 500 UTF-16 units. Shorten them and retry.",
    ]) {
        assert!(request.path.ends_with("/callback"), "direct answer");
        let body: Value = serde_json::from_slice(&request.body).expect("callback JSON");
        assert_eq!(body["type"], 4, "immediate channel message, not a defer");
        assert_eq!(body["data"]["content"], expected);
        assert_eq!(body["data"]["flags"], 64, "ephemeral correction");
        assert_eq!(body["data"]["allowed_mentions"]["parse"], json!([]));
    }
    assert!(!runtime
        .handle_interaction(
            &slash(153, "nope", 0, &[("arguments", "a"), ("arguments", "b")]),
            Some("Test guild")
        )
        .await
        .unwrap());
    assert_eq!(mock.requests().len(), 2, "the miss sends nothing");
    mock.shutdown().await;

    assert!(run_audit_row(&pool, 151).await.is_none());
    assert!(run_audit_row(&pool, 152).await.is_none());
    assert_eq!(command_run_row_count(&pool).await, 0);
    pool.close().await;
}
