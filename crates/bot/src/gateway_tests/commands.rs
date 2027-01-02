//! Real shard + runtime composition, with only loopback Discord traffic and
//! the parent's guarded, isolated TestDb. All database tests are opt-in.
#[path = "feed_list_pages_acceptance.rs"]
mod feed_list_pages_acceptance;
#[path = "help_replay.rs"]
mod help_replay;

use super::*;

use std::collections::HashMap;

use crate::gateway_commands::{GatewayCommandConfig, GatewayCommands};
use two_bot_discord::ActionExecutor;

use crate::discord_test_common::{MockRest, ScriptedResponse};

const RENDERED: &str = "Hi <@3333> tester in Bootstrap guild <#4444>";
const BOUND: Duration = Duration::from_secs(5);

fn vars(automod: Option<&str>) -> HashMap<String, String> {
    let mut vars = HashMap::from([
        ("TWO_AUTOMATIONS".into(), "1".into()),
        ("TWO_TEXT_COMMANDS".into(), "1".into()),
    ]);
    if let Some(value) = automod {
        vars.insert("TWO_AUTOMOD".into(), value.into());
    }
    vars
}

fn bootstrap_responses() -> Vec<ScriptedResponse> {
    vec![
        ScriptedResponse::json(200, json!({"id": "1111"})),
        ScriptedResponse::json(200, json!({"id": GUILD, "name": "Bootstrap guild"})),
    ]
}

async fn bootstrap(
    db: &TestDb,
    rest: &MockRest,
    vars: &HashMap<String, String>,
) -> Arc<crate::command_runtime::CommandRuntime> {
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(rest.origin())).unwrap();
    bootstrap_with_executor(db, rest, vars, executor).await
}

async fn bootstrap_with_executor(
    db: &TestDb,
    rest: &MockRest,
    vars: &HashMap<String, String>,
    executor: ActionExecutor,
) -> Arc<crate::command_runtime::CommandRuntime> {
    let config =
        GatewayCommandConfig::from_map_for_activation(2222, vars, true).expect("command config");
    let commands = tokio::time::timeout(
        BOUND,
        GatewayCommands::bootstrap(db.pool.clone(), executor, config),
    )
    .await
    .expect("bootstrap deadline")
    .expect("bootstrap context");
    let requests = rest.requests();
    assert_eq!(
        requests.len(),
        2,
        "context fetched before constructing shard"
    );
    assert_eq!(requests[0].method, "GET");
    assert!(requests[0].path.ends_with("/applications/@me"));
    assert_eq!(requests[1].method, "GET");
    assert!(requests[1].path.ends_with("/guilds/2222"));
    commands
}

async fn seed(db: &TestDb) {
    two_bot_core::custom_command_service::put(
        &db.pool,
        true,
        GUILD,
        "3333",
        &two_bot_core::custom_commands::PutCommandInput {
            name: "faq".into(),
            description: "FAQ".into(),
            template: "Hi {user} {username} in {server} {channel}".into(),
            text_trigger: Some("!faq".into()),
        },
        "seed",
        &two_bot_core::now_iso(),
    )
    .await
    .expect("seed custom command");
}

fn slash(sequence: u64, id: u64) -> Value {
    json!({"op": 0, "s": sequence, "t": "INTERACTION_CREATE", "d": {
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "token": "custom-command-fixture", "version": 1, "attachment_size_limit": 10485760,
        "guild_id": GUILD, "channel": {"id": "4444", "type": 0, "name": "commands"},
        "authorizing_integration_owners": {"0": GUILD}, "entitlements": [],
        "member": {
            "permissions": "0", "roles": [], "joined_at": null,
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null}
        },
        "data": {"id": "5555", "name": "faq", "type": 1, "options": []}
    }})
}

fn prefix(sequence: u64, id: u64) -> Value {
    json!({"op": 0, "s": sequence, "t": "MESSAGE_CREATE", "d": {
        "id": id.to_string(), "guild_id": GUILD, "channel_id": "4444", "type": 0,
        "author": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null},
        "content": "!FaQ ignored arguments", "timestamp": "2026-09-30T12:00:00.000000+00:00", "edited_timestamp": null,
        "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": false
    }})
}

fn resumed(sequence: u64) -> Value {
    json!({"op": 0, "s": sequence, "t": "RESUMED", "d": {}})
}

/// Channel-driven dispatch like deadline.rs: no race with READY checkpointing,
/// no sleeps to inject events, and heartbeat ACKs remain live while waiting.
pub(super) struct CommandGateway {
    pub(super) url: String,
    dispatch: mpsc::Sender<Value>,
    auth: mpsc::Receiver<Value>,
    task: JoinHandle<()>,
}

impl CommandGateway {
    pub(super) async fn start(heartbeat_ms: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (dispatch, mut incoming) = mpsc::channel::<Value>(4);
        let (authenticated, auth) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
            ws.send(Message::text(
                json!({"op": 10, "d": {"heartbeat_interval": heartbeat_ms}}).to_string(),
            ))
            .await
            .unwrap();
            loop {
                tokio::select! {
                    packet = ws.next() => {
                        let Some(Ok(message)) = packet else { break };
                        if !message.is_text() { continue; }
                        let packet: Value = serde_json::from_str(message.as_text().unwrap()).unwrap();
                        match packet["op"].as_u64() {
                            Some(1) => ws.send(Message::text("{\"op\":11,\"d\":null}".to_owned())).await.unwrap(),
                            Some(2 | 6) => authenticated.send(packet).await.unwrap(),
                            _ => {}
                        }
                    }
                    Some(event) = incoming.recv() => {
                        ws.send(Message::text(event.to_string())).await.unwrap();
                    }
                }
            }
        });
        Self {
            url,
            dispatch,
            auth,
            task,
        }
    }

    pub(super) async fn authentication(&mut self) -> Value {
        tokio::time::timeout(BOUND, self.auth.recv())
            .await
            .expect("authentication deadline")
            .expect("authentication")
    }

    pub(super) async fn send(&self, event: Value) {
        tokio::time::timeout(BOUND, self.dispatch.send(event))
            .await
            .expect("dispatch deadline")
            .expect("dispatch receiver");
    }

    pub(super) async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn wait_connected(state: &RwLock<GatewayState>) {
    tokio::time::timeout(BOUND, async {
        while *state.read().await != GatewayState::Connected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("readiness deadline");
}

async fn wait_requests(rest: &MockRest, count: usize) {
    tokio::time::timeout(BOUND, async {
        while rest.requests().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("REST request deadline");
}

/// Detached command work commits its audit rows after the checkpoint the test
/// already waited on, so poll for them instead of asserting immediately.
async fn wait_audit_ok(pool: &PgPool, expected: i64) {
    tokio::time::timeout(BOUND, async {
        loop {
            let ok: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM automation_audit_log WHERE action = 'command.run' AND outcome = 'ok'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if ok >= expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("command audit deadline");
}

async fn wait_audit_result(pool: &PgPool, id: &str) -> (String, String) {
    tokio::time::timeout(BOUND, async {
        loop {
            if let Ok(fact) =
                sqlx::query_as("SELECT outcome, reason FROM automation_audit_log WHERE id = $1")
                    .bind(id)
                    .fetch_one(pool)
                    .await
            {
                return fact;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("command audit deadline")
}

fn assert_registry(rest: &MockRest) {
    let requests = rest.requests();
    let sets = requests
        .iter()
        .filter(|request| request.method == "PUT")
        .collect::<Vec<_>>();
    assert_eq!(sets.len(), 1);
    assert!(sets[0]
        .path
        .ends_with("/applications/1111/guilds/2222/commands"));
    let commands: Vec<Value> = serde_json::from_slice(&sets[0].body).unwrap();
    for name in ["rank", "command", "command-remove", "command-list", "faq"] {
        assert!(
            commands.iter().any(|command| command["name"] == name),
            "complete registry contains {name}"
        );
    }
}

fn assert_rendered_replies(rest: &MockRest, message_id: u64) {
    let requests = rest.requests();
    let edits = requests
        .iter()
        .filter(|request| request.method == "PATCH")
        .collect::<Vec<_>>();
    assert_eq!(edits.len(), 1);
    assert!(edits[0]
        .path
        .ends_with("/webhooks/1111/custom-command-fixture/messages/@original"));
    let edit: Value = serde_json::from_slice(&edits[0].body).unwrap();
    assert_eq!(edit["content"], RENDERED);
    assert_eq!(edit["allowed_mentions"]["parse"], json!([]));
    let callbacks = requests
        .iter()
        .filter(|request| request.path.ends_with("/callback"))
        .collect::<Vec<_>>();
    assert_eq!(callbacks.len(), 1);
    assert_eq!(callbacks[0].method, "POST");
    let defer: Value = serde_json::from_slice(&callbacks[0].body).unwrap();
    assert_eq!(defer["type"], 5);
    let messages = requests
        .iter()
        .filter(|request| request.path.ends_with("/channels/4444/messages"))
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].method, "POST");
    let body: Value = serde_json::from_slice(&messages[0].body).unwrap();
    assert_eq!(body["content"], RENDERED);
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    assert_eq!(body["enforce_nonce"], true);
    assert_eq!(body["nonce"], message_id);
}

#[tokio::test]
async fn stalled_settings_poll_leaves_rank_and_readiness_working() {
    use tower::ServiceExt as _;
    use two_bot_core::send_admission::PgSendAdmission;

    let db = TestDb::with_pool_max(two_bot_store::DB_POOL_MAX).await;
    sqlx::query(two_bot_testsupport::KNOWN_HIDES)
        .bind(GUILD)
        .execute(&db.pool)
        .await
        .unwrap();
    let rest = MockRest::start(
        bootstrap_responses(),
        ScriptedResponse::json(200, json!({"id": "9001"})),
    )
    .await;
    let admission = PgSendAdmission::new(db.pool.clone(), TOKEN).unwrap();
    let executor =
        ActionExecutor::with_admission(TOKEN.into(), Some(rest.origin()), Arc::new(admission))
            .unwrap();
    let bot = bootstrap_with_executor(&db, &rest, &vars(Some("0")), executor).await;
    let app = crate::server::router(crate::server::SharedState::new(
        Arc::new(RwLock::new(GatewayState::Connected)),
        Some(db.pool.clone()),
    ));
    let (tick, reader) = crate::settings_jobs::isolated_tick(db.pool.clone());
    bot.set_live_settings(reader);
    let blocker = db.independent_pool(1).await;
    let mut tx = blocker.begin().await.unwrap();
    sqlx::query("LOCK guild_settings_revision IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let busy = futures_util::future::try_join_all(
        (1..two_bot_store::DB_POOL_MAX).map(|_| db.pool.acquire()),
    )
    .await
    .unwrap();
    let task = tokio::spawn(tick);
    tokio::time::timeout(BOUND, async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
             AND relation = 'guild_settings_revision'::regclass)",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("settings read reached the locked table");

    let mut data = slash(2, 20)["d"].clone();
    data["data"]["name"] = json!("rank");
    let rank = serde_json::from_value(data).unwrap();
    let probe = axum::http::Request::builder()
        .uri("/readyz")
        .body(axum::body::Body::empty())
        .unwrap();
    let (_, ready) = tokio::join!(bot.on_interaction(&rank), app.oneshot(probe));
    let requests = rest.requests();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.path.ends_with("/callback"))
            .count(),
        1
    );
    let edit = requests
        .iter()
        .find(|r| r.path.ends_with("/messages/@original"))
        .expect("rank reply");
    let body: Value = serde_json::from_slice(&edit.body).unwrap();
    assert!(body["content"]
        .as_str()
        .unwrap()
        .contains("Rank **Unranked**"));
    assert_eq!(ready.unwrap().status(), axum::http::StatusCode::OK);

    tx.rollback().await.unwrap();
    tokio::time::timeout(BOUND, task)
        .await
        .expect("poll recovers")
        .unwrap()
        .unwrap();
    drop(busy);
    rest.shutdown().await;
    blocker.close().await;
    db.close().await;
}

#[tokio::test]
async fn gateway_privately_refuses_moderation_registered_in_another_guild() {
    let db = TestDb::new().await;
    let mut script = bootstrap_responses();
    script.push(ScriptedResponse::status(200));
    let rest = MockRest::start(script, ScriptedResponse::status(204)).await;
    let commands = bootstrap(&db, &rest, &vars(Some("0"))).await;
    let mut gateway = CommandGateway::start(45000).await;
    let (runner, _) = spawn_runner_with_commands(&db, &gateway.url, Some(commands)).await;
    assert_eq!(gateway.authentication().await["op"], 2);
    gateway.send(ready(&gateway.url, "command-session")).await;
    wait_requests(&rest, 3).await;

    let mut command = slash(2, 102);
    let data = &mut command["d"];
    data["guild_id"] = json!("9999");
    data["authorizing_integration_owners"] = json!({"0": "9999"});
    data["member"]["permissions"] = json!("4");
    data["data"]["guild_id"] = json!("9999");
    data["data"]["name"] = json!("tempban-list");
    gateway.send(command).await;
    wait_sequence(&db.store, 2).await;

    let callback = tokio::time::timeout(BOUND, async {
        loop {
            if let Some(request) = rest.requests().into_iter().find(|r| {
                r.path
                    .ends_with("/interactions/102/custom-command-fixture/callback")
            }) {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("missing callback for the other guild's moderation command");
    let reply: Value = serde_json::from_slice(&callback.body).unwrap();
    assert_eq!(reply["type"], 4);
    assert_eq!(reply["data"]["flags"], 64);
    assert!(reply["data"]["content"]
        .as_str()
        .unwrap()
        .starts_with(two_bot_core::router::GUILD_RESTRICTED_REPLY));

    runner.abort();
    let _ = runner.await;
    gateway.stop().await;
    rest.shutdown().await;
    db.close().await;
}

const OTHER_GUILD: &str = "9999";

/// A slash command invoked in, and registered for, a guild this bot does not serve.
fn slash_elsewhere(sequence: u64, id: u64, name: &str) -> Value {
    let mut command = slash(sequence, id);
    let data = &mut command["d"];
    data["guild_id"] = json!(OTHER_GUILD);
    data["authorizing_integration_owners"] = json!({"0": OTHER_GUILD});
    data["member"]["permissions"] = json!("8");
    data["data"]["guild_id"] = json!(OTHER_GUILD);
    data["data"]["name"] = json!(name);
    data["data"]["options"] =
        json!([{"name": "reason", "type": 3, "value": "words from elsewhere"}]);
    command
}

/// Interaction ID and reply of every callback, once no command work is left.
async fn callbacks_when_idle(
    commands: &crate::command_runtime::CommandRuntime,
    rest: &MockRest,
) -> Vec<(String, Value)> {
    tokio::time::timeout(BOUND, async {
        while commands.work_in_flight() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("command work deadline");
    rest.requests()
        .iter()
        .filter(|request| request.path.ends_with("/callback"))
        .map(|request| {
            let id = request.path.split('/').rev().nth(2).unwrap().to_owned();
            (id, serde_json::from_slice(&request.body).unwrap())
        })
        .collect()
}

/// Every table with a row that names the other guild or repeats its text.
async fn tables_naming_the_other_guild(pool: &PgPool) -> Vec<String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables
         WHERE table_schema = current_schema() AND table_type = 'BASE TABLE'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(tables.iter().any(|table| table == "moderation_audit"));
    let mut named = Vec::new();
    for table in tables {
        let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT FROM \"{table}\" AS stored
             WHERE to_jsonb(stored)::text LIKE '%\"{OTHER_GUILD}\"%'
                OR to_jsonb(stored)::text LIKE '%words from elsewhere%')"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        if found {
            named.push(table);
        }
    }
    named
}

#[tokio::test]
async fn moderation_refused_in_another_guild_stores_nothing() {
    let db = TestDb::new().await;
    let rest = MockRest::start(bootstrap_responses(), ScriptedResponse::status(204)).await;
    let commands = bootstrap(&db, &rest, &vars(Some("0"))).await;
    let mut gateway = CommandGateway::start(45000).await;
    let (runner, _) = spawn_runner_with_commands(&db, &gateway.url, Some(commands.clone())).await;
    assert_eq!(gateway.authentication().await["op"], 2);
    gateway.send(ready(&gateway.url, "command-session")).await;
    wait_requests(&rest, 3).await;

    let names = [
        "lockdown",
        "unlock",
        "slowmode",
        "purge",
        "purge-preview",
        "lockdown-preview",
        "channel-inspect",
        "ban",
        "tempban",
        "warn",
        "kick",
        "timeout",
        "tempban-list",
        "moderation-recent",
        "automod-preview",
        "mod-preflight",
    ];
    for (sequence, name) in (2u64..).zip(names) {
        gateway
            .send(slash_elsewhere(sequence, 100 + sequence, name))
            .await;
        wait_sequence(&db.store, sequence).await;
        callbacks_when_idle(&commands, &rest).await;
    }
    assert_eq!(
        tables_naming_the_other_guild(&db.pool).await,
        Vec::<String>::new()
    );
    let callbacks = callbacks_when_idle(&commands, &rest).await;
    assert_eq!(callbacks.len(), names.len(), "one reply each");
    for ((sequence, name), (id, reply)) in (2u64..).zip(names).zip(callbacks) {
        assert_eq!(id, (100 + sequence).to_string(), "/{name}");
        assert_eq!(reply["type"], 4, "/{name}");
        assert_eq!(reply["data"]["flags"], 64, "/{name}");
        assert_eq!(
            reply["data"]["content"],
            two_bot_core::router::GUILD_RESTRICTED_REPLY,
            "/{name}"
        );
    }

    runner.abort();
    let _ = runner.await;
    gateway.stop().await;
    rest.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn only_moderation_is_answered_in_another_guild_even_at_the_member_limit() {
    let db = TestDb::new().await;
    let mut script = bootstrap_responses();
    script.push(ScriptedResponse::status(200));
    script.push(ScriptedResponse::status(204).delayed(Duration::from_millis(1500)));
    let rest = MockRest::start(script, ScriptedResponse::status(204)).await;
    let commands = bootstrap(&db, &rest, &vars(Some("0"))).await;
    let _held = [3333; crate::interaction_admission::PER_USER_IN_FLIGHT]
        .map(|user| commands.acquire_user_slot_for_test(user).unwrap());
    let mut gateway = CommandGateway::start(45000).await;
    let (runner, _) = spawn_runner_with_commands(&db, &gateway.url, Some(commands.clone())).await;
    assert_eq!(gateway.authentication().await["op"], 2);
    gateway.send(ready(&gateway.url, "command-session")).await;
    wait_requests(&rest, 3).await;

    let silent = |sequence, name: &str| slash_elsewhere(sequence, 100 + sequence, name);
    let mut other_application = silent(8, "lockdown");
    other_application["d"]["application_id"] = json!("1112");
    let mut autocomplete = silent(9, "lockdown");
    autocomplete["d"]["type"] = json!(4);
    let mut registered_here = silent(10, "lockdown");
    registered_here["d"]["data"]["guild_id"] = json!(GUILD);
    let mut button = silent(11, "lockdown");
    button["d"]["type"] = json!(3);
    button["d"]["data"] = json!({"custom_id": "two:lfg:join", "component_type": 2});
    button["d"]["message"] = json!({
        "id": "777", "channel_id": "4444", "type": 0, "content": "",
        "author": {"id": "1111", "username": "bot", "discriminator": "0000", "avatar": null},
        "timestamp": "2026-09-30T12:00:00.000000+00:00", "edited_timestamp": null,
        "tts": false, "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": false
    });
    let frames = [
        silent(2, "rank"),
        silent(3, "faq"),
        silent(4, "help"),
        silent(5, "rsvp"),
        silent(6, "lfg"),
        silent(7, "not-a-command"),
        other_application,
        autocomplete,
        registered_here,
        button,
    ];
    for (sequence, frame) in (2..).zip(frames) {
        let sent = frame.to_string();
        gateway.send(frame).await;
        wait_sequence(&db.store, sequence).await;
        let callbacks = callbacks_when_idle(&commands, &rest).await;
        assert!(callbacks.is_empty(), "{callbacks:?} for {sent}");
    }

    // Discord is slow to take the first reply, so the third command finds no slot.
    for sequence in 12..=14 {
        gateway.send(silent(sequence, "lockdown")).await;
    }
    wait_sequence(&db.store, 14).await;
    let callbacks = callbacks_when_idle(&commands, &rest).await;
    assert_eq!(callbacks[0].0, "112");
    assert_eq!(
        callbacks[0].1["data"]["content"],
        two_bot_core::router::GUILD_RESTRICTED_REPLY
    );
    assert!(callbacks.iter().all(|(id, _)| id != "114"), "{callbacks:?}");
    assert_eq!(
        tables_naming_the_other_guild(&db.pool).await,
        Vec::<String>::new()
    );

    runner.abort();
    let _ = runner.await;
    gateway.stop().await;
    rest.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn ready_routes_custom_slash_and_accepted_prefix_before_checkpoint() {
    let db = TestDb::new().await;
    seed(&db).await;
    let mut script = bootstrap_responses();
    script.extend([
        ScriptedResponse::json(200, json!({})),
        ScriptedResponse::status(204),
        ScriptedResponse::json(200, json!({"id": "9001"})),
        ScriptedResponse::json(200, json!({"id": "9000"})),
        ScriptedResponse::status(403),
    ]);
    let rest = MockRest::start(script, ScriptedResponse::status(500)).await;
    let commands = bootstrap(&db, &rest, &vars(Some("0"))).await;
    let mut gateway = CommandGateway::start(45000).await;
    let (runner, state) = spawn_runner_with_commands(&db, &gateway.url, Some(commands)).await;
    assert_eq!(gateway.authentication().await["op"], 2);
    gateway.send(ready(&gateway.url, "command-session")).await;
    wait_sequence(&db.store, 1).await;
    wait_requests(&rest, 3).await;
    wait_connected(&state).await;
    assert_registry(&rest);
    gateway.send(slash(2, 20)).await;
    wait_sequence(&db.store, 2).await;
    gateway.send(prefix(3, 51)).await;
    wait_sequence(&db.store, 3).await;
    wait_requests(&rest, 6).await;
    wait_connected(&state).await;
    assert_rendered_replies(&rest, 51);
    assert_eq!(db.count().await, 1, "ordinary message capture still runs");
    wait_audit_ok(&db.pool, 2).await;

    let mut failed_prefix = prefix(4, 52);
    failed_prefix["d"]["author"]["id"] = json!("3334");
    gateway.send(failed_prefix).await;
    wait_sequence(&db.store, 4).await;
    wait_requests(&rest, 7).await;
    wait_connected(&state).await;
    let fact = wait_audit_result(&db.pool, "custom:text:result:52").await;
    assert_eq!(fact, ("failed".into(), "delivery_failed".into()));
    assert_eq!(rest.requests().len(), 7);
    runner.abort();
    let _ = runner.await;
    gateway.stop().await;
    rest.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn cold_resume_publishes_complete_registry_and_uses_bootstrap_guild_name() {
    let db = TestDb::new().await;
    seed(&db).await;
    let mut script = bootstrap_responses();
    script.extend([
        ScriptedResponse::json(200, json!({"id": "1111"})),
        ScriptedResponse::json(200, json!({})),
        ScriptedResponse::status(204),
        ScriptedResponse::json(200, json!({"id": "9001"})),
        ScriptedResponse::json(200, json!({"id": "9000"})),
    ]);
    let rest = MockRest::start(script, ScriptedResponse::status(500)).await;
    let commands = bootstrap(&db, &rest, &vars(Some("0"))).await;
    let mut gateway = CommandGateway::start(45000).await;
    db.store
        .commit_dispatch(
            &checkpoint("cold-session", 42, &gateway.url),
            FunnelBatch::default(),
        )
        .await
        .unwrap();
    let (runner, state) = spawn_runner_with_commands(&db, "ws://127.0.0.1:1", Some(commands)).await;
    let auth = gateway.authentication().await;
    assert_eq!(auth["op"], 6);
    assert_eq!(auth["d"]["seq"], 42);
    assert_eq!(auth["d"]["session_id"], "cold-session");
    gateway.send(resumed(43)).await;
    wait_sequence(&db.store, 43).await;
    wait_requests(&rest, 4).await;
    wait_connected(&state).await;
    assert_registry(&rest);
    gateway.send(slash(44, 21)).await;
    wait_sequence(&db.store, 44).await;
    gateway.send(prefix(45, 53)).await;
    wait_sequence(&db.store, 45).await;
    wait_requests(&rest, 7).await;
    assert_rendered_replies(&rest, 53);
    assert_eq!(db.count().await, 1);
    wait_audit_ok(&db.pool, 2).await;
    runner.abort();
    let _ = runner.await;
    gateway.stop().await;
    rest.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn unavailable_automod_or_disabled_command_gates_capture_without_prefix_posts() {
    for (automod, automations, text) in [
        (None, "1", "1"),
        (Some("1"), "1", "1"),
        (Some("invalid"), "1", "1"),
        (Some("0"), "0", "1"),
        (Some("0"), "1", "0"),
    ] {
        let db = TestDb::new().await;
        seed(&db).await;
        let mut script = bootstrap_responses();
        script.push(ScriptedResponse::json(200, json!({})));
        let rest = MockRest::start(script, ScriptedResponse::status(500)).await;
        let mut vars = vars(automod);
        vars.insert("TWO_AUTOMATIONS".into(), automations.into());
        vars.insert("TWO_TEXT_COMMANDS".into(), text.into());
        let commands = bootstrap(&db, &rest, &vars).await;
        let mut gateway = CommandGateway::start(45000).await;
        let (runner, state) = spawn_runner_with_commands(&db, &gateway.url, Some(commands)).await;
        assert_eq!(gateway.authentication().await["op"], 2);
        gateway.send(ready(&gateway.url, "gated-session")).await;
        wait_sequence(&db.store, 1).await;
        wait_requests(&rest, 3).await;
        gateway.send(prefix(2, 54)).await;
        wait_sequence(&db.store, 2).await;
        wait_connected(&state).await;
        assert_eq!(db.count().await, 1, "capture is not automod acceptance");
        let attempts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM automation_audit_log WHERE action = 'command.text_attempt'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(attempts, 0);
        assert_eq!(rest.requests().len(), 3);
        assert!(rest
            .requests()
            .iter()
            .all(|request| request.method != "POST"));
        runner.abort();
        let _ = runner.await;
        gateway.stop().await;
        rest.shutdown().await;
        db.close().await;
    }
}

#[tokio::test]
async fn slow_prefix_rest_commits_checkpoint_and_reservation_fences_resume() {
    let db = TestDb::new().await;
    seed(&db).await;
    let mut script = bootstrap_responses();
    script.extend([
        ScriptedResponse::json(200, json!({})),
        ScriptedResponse::json(200, json!({"id": "9000"})),
    ]);
    let (rest, pending_reply) = MockRest::start_gated(script, ScriptedResponse::status(500)).await;
    let rest_timeout = Duration::from_secs(40);
    let executor = ActionExecutor::with_proxy_and_moderation_timeout(
        TOKEN.into(),
        Some(rest.origin()),
        rest_timeout,
    )
    .unwrap();
    let commands = bootstrap_with_executor(&db, &rest, &vars(Some("0")), executor).await;
    let mut gateway = CommandGateway::start(45000).await;
    let (runner, state) = spawn_runner_with_commands(&db, &gateway.url, Some(commands)).await;
    assert_eq!(gateway.authentication().await["op"], 2);
    gateway.send(ready(&gateway.url, "slow-session")).await;
    wait_sequence(&db.store, 1).await;
    wait_requests(&rest, 3).await;
    wait_connected(&state).await;
    assert_registry(&rest);
    let earliest_rest_deadline = tokio::time::Instant::now() + rest_timeout;
    gateway.send(prefix(2, 60)).await;
    tokio::time::timeout(BOUND, pending_reply.wait_for_request())
        .await
        .expect("pending prefix response");
    wait_sequence(&db.store, 2).await;
    wait_connected(&state).await;
    assert_eq!(db.count().await, 1, "capture committed with REST pending");
    let attempt: String = sqlx::query_scalar(
        "SELECT outcome FROM automation_audit_log WHERE id = 'custom:text:attempt:60'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(attempt, "unknown");
    runner.abort();
    assert!(runner
        .await
        .expect_err("runner must be cancelled while the POST is pending")
        .is_cancelled());
    assert!(
        tokio::time::Instant::now() < earliest_rest_deadline,
        "checkpoint and cancellation must finish before the prefix POST can time out"
    );
    gateway.stop().await;
    let result: Option<String> = sqlx::query_scalar(
        "SELECT outcome FROM automation_audit_log WHERE id = 'custom:text:result:60'",
    )
    .fetch_optional(&db.pool)
    .await
    .unwrap();
    assert!(
        result.is_none(),
        "cancellation must not resolve an uncertain send"
    );
    assert_eq!(
        rest.requests()
            .iter()
            .filter(|request| request.method == "POST")
            .count(),
        1
    );

    let mut script = bootstrap_responses();
    script.extend([
        ScriptedResponse::json(200, json!({"id": "1111"})),
        ScriptedResponse::json(200, json!({})),
    ]);
    let restarted_rest = MockRest::start(script, ScriptedResponse::status(500)).await;
    let commands = bootstrap(&db, &restarted_rest, &vars(Some("0"))).await;
    let mut gateway = CommandGateway::start(45000).await;
    sqlx::query("UPDATE gateway_sessions SET resume_url = $1")
        .bind(&gateway.url)
        .execute(&db.pool)
        .await
        .unwrap();
    let (runner, state) = spawn_runner_with_commands(&db, "ws://127.0.0.1:1", Some(commands)).await;
    let auth = gateway.authentication().await;
    assert_eq!(auth["op"], 6);
    assert_eq!(auth["d"]["seq"], 2);
    gateway.send(prefix(3, 60)).await;
    wait_sequence(&db.store, 3).await;
    assert_eq!(
        db.count().await,
        1,
        "replayed capture committed exactly once"
    );
    gateway.send(resumed(4)).await;
    wait_sequence(&db.store, 4).await;
    wait_connected(&state).await;
    wait_requests(&restarted_rest, 4).await;
    assert_registry(&restarted_rest);
    assert_eq!(restarted_rest.requests().len(), 4);
    assert!(restarted_rest
        .requests()
        .iter()
        .all(|request| request.method != "POST"));
    runner.abort();
    let _ = runner.await;
    gateway.stop().await;
    restarted_rest.shutdown().await;
    rest.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn ready_registry_failure_or_application_mismatch_warns_and_remains_retryable() {
    for mismatch in [false, true] {
        let db = TestDb::new().await;
        let rest = MockRest::start(bootstrap_responses(), ScriptedResponse::status(403)).await;
        let commands = bootstrap(&db, &rest, &vars(Some("0"))).await;
        let mut gateway = CommandGateway::start(45000).await;
        let probe = Arc::clone(&commands);
        let (runner, state) = spawn_runner_with_commands(&db, &gateway.url, Some(commands)).await;
        assert_eq!(gateway.authentication().await["op"], 2);
        let mut packet = ready(&gateway.url, "failed-session");
        if mismatch {
            packet["d"]["application"]["id"] = json!("7777");
        }
        gateway.send(packet).await;
        wait_sequence(&db.store, 1).await;
        wait_connected(&state).await;
        if mismatch {
            assert_eq!(rest.requests().len(), 2);
            assert!(rest
                .requests()
                .iter()
                .all(|request| request.method != "PUT"));
            let error = probe
                .publish_registry_checked(Some(7777))
                .await
                .expect_err("mismatched application stays unpublished");
            assert_eq!(error, crate::command_runtime::RegistrySyncError::Publish);
        } else {
            wait_requests(&rest, 3).await;
            assert_eq!(rest.requests().len(), 3);
            assert_eq!(
                rest.requests()
                    .iter()
                    .filter(|request| request.method == "PUT")
                    .count(),
                1,
                "one failed registry write, then warn"
            );
            let error = probe
                .publish_registry_checked(Some(1111))
                .await
                .expect_err("refused registry write stays retryable");
            assert_eq!(error, crate::command_runtime::RegistrySyncError::Publish);
        }
        assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 1);
        runner.abort();
        let _ = runner.await;
        gateway.stop().await;
        rest.shutdown().await;
        db.close().await;
    }
}
