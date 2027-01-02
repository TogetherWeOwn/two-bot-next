//! `/help` is answered on arrival, before its gateway position is saved. A bot
//! that dies in between gets the event again and answers again. Discord shows
//! one reply per interaction, so the repeat must not read as a failed `/help`.

use std::sync::{Arc, Mutex};

use two_bot_core::metrics::Metrics;

use super::*;

const HELP: &str = "60";

/// What Discord does with the first callback. It refuses a callback for an
/// interaction that already has a reply.
#[derive(Clone, Copy, PartialEq)]
enum First {
    Confirmed,
    /// The member sees the reply, but the bot gets an error.
    ShownUnconfirmed,
    /// The bot gets the same error, and the member sees nothing.
    LostUnconfirmed,
    /// Discord refuses the reply for another reason.
    Invalid,
}

/// Status of each callback attempt, and the replies the member sees.
#[derive(Default)]
struct Callbacks {
    statuses: Vec<u16>,
    visible: usize,
}

async fn discord(first: First, callbacks: Arc<Mutex<Callbacks>>) -> MockRest {
    MockRest::with_responder(move |request| match request.path.as_str() {
        path if path.ends_with("/applications/@me") => {
            ScriptedResponse::json(200, json!({"id": "1111"}))
        }
        path if path.ends_with("/guilds/2222") => {
            ScriptedResponse::json(200, json!({"id": GUILD, "name": "Bootstrap guild"}))
        }
        path if path.ends_with("/callback") => {
            let mut callbacks = callbacks.lock().unwrap();
            let unconfirmed = callbacks.statuses.is_empty() && first != First::Confirmed;
            let status = match (callbacks.visible, unconfirmed) {
                (0, true) if first == First::Invalid => 400,
                (0, true) => 500,
                (0, false) => 204,
                _ => 400,
            };
            if status == 204 || (status == 500 && first == First::ShownUnconfirmed) {
                callbacks.visible += 1;
            }
            callbacks.statuses.push(status);
            match status {
                400 if callbacks.visible == 0 => ScriptedResponse::json(
                    400,
                    json!({"code": 50035, "message": "Invalid Form Body"}),
                ),
                400 => ScriptedResponse::json(
                    400,
                    json!({"code": 40060, "message": "Interaction has already been acknowledged."}),
                ),
                status => ScriptedResponse::status(status),
            }
        }
        // Discord stores the published command list as sent.
        _ => {
            let body = serde_json::from_slice(&request.body).unwrap_or(json!({}));
            ScriptedResponse::json(200, body)
        }
    })
    .await
}

/// Boot like production: the command list is published before the gateway connects.
/// Each start counts from zero, like a new process.
async fn start(
    db: &TestDb,
    rest: &MockRest,
) -> (
    Arc<crate::command_runtime::CommandRuntime>,
    &'static Metrics,
) {
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(rest.origin())).unwrap();
    let config = GatewayCommandConfig::from_map_for_activation(2222, &vars(Some("0")), true);
    let commands = GatewayCommands::bootstrap(db.pool.clone(), executor, config.unwrap());
    let commands = commands.await.expect("bootstrap context");
    let published = commands.publish_registry_checked(Some(1111)).await;
    published.expect("command list");
    let metrics: &'static Metrics = Box::leak(Box::default());
    assert!(commands.interaction_ack_metrics.set(metrics).is_ok());
    (commands, metrics)
}

/// `/help` counts of one process: handled, errored, missed_3s_deadline.
fn counts(metrics: &Metrics) -> [u64; 3] {
    let text = metrics.render(None);
    ["handled", "errored", "missed_3s_deadline"].map(|outcome| {
        let series =
            format!("two_bot_command_invocations_total{{command=\"help\",outcome=\"{outcome}\"}} ");
        let line = text.lines().find_map(|line| line.strip_prefix(&series));
        line.expect("help series").parse().unwrap()
    })
}

struct Seen {
    statuses: Vec<u16>,
    visible: usize,
    /// `outcome/error_class` of each completion line of the one `/help`.
    completions: Vec<String>,
    /// Counts of the first and the second process.
    counts: [[u64; 3]; 2],
}

/// Answer one `/help`, die before its position is saved, resume and get it again.
async fn killed_before_its_position_is_saved(options: Value, first: First) -> Seen {
    let logs = crate::logging::Capture::default();
    let _logging =
        tracing::subscriber::set_default(crate::logging::capture_subscriber(logs.clone()));
    let completions = || -> Vec<String> {
        let lines = logs.lines();
        let own = lines.iter().filter(|line| {
            line["msg"] == "interaction_completed" && line["interaction_id"] == HELP
        });
        own.map(|line| {
            let class = line["error_class"].as_str().unwrap_or("none");
            format!("{}/{class}", line["outcome"].as_str().unwrap())
        })
        .collect()
    };
    let wait_completions = |count| async move {
        let done = async {
            while completions().len() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let done = tokio::time::timeout(BOUND, done).await;
        done.expect("completion deadline");
        completions()
    };
    let mut help = slash(2, HELP.parse().unwrap());
    help["d"]["data"]["name"] = json!("help");
    help["d"]["data"]["options"] = options;
    let callbacks = Arc::new(Mutex::new(Callbacks::default()));
    let rest = discord(first, callbacks.clone()).await;
    let db = TestDb::new().await;

    let (commands, before) = start(&db, &rest).await;
    let mut gateway = CommandGateway::start(45000).await;
    let (runner, state) = spawn_runner_with_commands(&db, &gateway.url, Some(commands)).await;
    gateway.authentication().await;
    gateway.send(ready(&gateway.url, "help-session")).await;
    wait_sequence(&db.store, 1).await;
    wait_connected(&state).await;
    // Position 2 cannot be saved while this transaction holds the row.
    let mut hold = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM gateway_sessions FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    gateway.send(help.clone()).await;
    wait_completions(1).await;
    // The process dies, and its waiting write goes with it.
    let killed = async {
        loop {
            let ended: Vec<bool> = sqlx::query_scalar(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                 WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid))",
            )
            .fetch_all(&mut *hold)
            .await
            .unwrap();
            if !ended.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let waiting = tokio::time::timeout(BOUND, killed);
    waiting.await.expect("the write of position 2 was waiting");
    runner.abort();
    let _ = runner.await;
    hold.rollback().await.unwrap();
    gateway.stop().await;
    assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 1);

    let (commands, after) = start(&db, &rest).await;
    let mut gateway = CommandGateway::start(45000).await;
    let (runner, _state) = spawn_runner_with_commands(&db, &gateway.url, Some(commands)).await;
    let resume = gateway.authentication().await;
    assert_eq!((&resume["op"], &resume["d"]["seq"]), (&json!(6), &json!(1)));
    gateway.send(help).await;
    gateway.send(resumed(3)).await;
    wait_sequence(&db.store, 3).await;
    let completions = wait_completions(2).await;
    runner.abort();
    let _ = runner.await;
    gateway.stop().await;
    let callbacks = callbacks.lock().unwrap();
    Seen {
        statuses: callbacks.statuses.clone(),
        visible: callbacks.visible,
        completions,
        counts: [counts(before), counts(after)],
    }
}

async fn check(first: First, statuses: [u16; 2], completions: [&str; 2], counts: [[u64; 3]; 2]) {
    let focused = json!([{"name": "command", "type": 3, "value": "help"}]);
    for options in [json!([]), focused] {
        let seen = killed_before_its_position_is_saved(options.clone(), first).await;
        assert_eq!(seen.visible, 1, "replies the member sees, {options}");
        assert_eq!(seen.statuses, statuses, "callback attempts, {options}");
        let logged: Vec<&str> = seen.completions.iter().map(String::as_str).collect();
        assert_eq!(
            (logged, seen.counts),
            (completions.to_vec(), counts),
            "{options}"
        );
    }
}

// Tracing callsite interest is process-global, so parallel tests without a
// subscriber can silence `interaction_completed` for a thread-local capture.
// Run each test in its own process.

#[tokio::test]
async fn a_repeat_of_an_answered_help_is_not_logged_as_a_failure() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    check(
        First::Confirmed,
        [204, 400],
        ["ok/none", "already_answered/none"],
        [[1, 0, 0], [0, 0, 0]],
    )
    .await;
}

#[tokio::test]
async fn a_repeat_shows_that_an_unconfirmed_help_reply_arrived() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    check(
        First::ShownUnconfirmed,
        [500, 400],
        ["failed/help_delivery", "already_answered/none"],
        [[0, 1, 1], [0, 0, 0]],
    )
    .await;
}

/// The reason to try again: here the repeat is the member's only reply.
#[tokio::test]
async fn a_repeat_answers_a_help_whose_first_reply_was_lost() {
    if crate::tuning_test_support::isolated_log_test() {
        return;
    }
    let completions = ["failed/help_delivery", "ok/none"];
    let counts = [[0, 1, 1], [1, 0, 0]];
    check(First::LostUnconfirmed, [500, 204], completions, counts).await;
    check(First::Invalid, [400, 204], completions, counts).await;
}
