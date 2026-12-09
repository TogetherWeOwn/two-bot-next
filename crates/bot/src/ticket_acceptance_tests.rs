//! Combined acceptance uses ONLY agent-testdb and the shared Discord double.
//! Ignored locally without the test service; explicitly enabled in tickets CI.
use super::*;
use crate::{
    command_runtime::CommandRuntime,
    discord_test_common::{MockRest, ScriptedResponse},
};
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

struct TestDb {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl TestDb {
    async fn new() -> Self {
        match std::env::var("TICKET_TEST_DB_HOST").as_deref() {
            Ok("agent-testdb") | Err(_) => {}
            _ => {
                panic!("ticket acceptance permits only agent-testdb; never substitute credentials")
            }
        }
        let options = PgConnectOptions::new()
            .host("agent-testdb")
            .port(5432)
            .username("agent_test")
            .password("")
            .database("agent_test");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .expect("connect to authorized test container");
        let schema = format!(
            "ticket_runtime_{}_{}",
            std::process::id(),
            NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed)
        );
        sqlx::QueryBuilder::new("CREATE SCHEMA ")
            .push(&schema)
            .build()
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect_with(options.options([("search_path", schema.clone())]))
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../../cutover/migrations/0210_tickets.sql"))
            .execute(&pool)
            .await
            .unwrap();
        Self {
            pool,
            admin,
            schema,
        }
    }

    async fn close(self) {
        self.pool.close().await;
        sqlx::QueryBuilder::new("DROP SCHEMA ")
            .push(&self.schema)
            .push(" CASCADE")
            .build()
            .execute(&self.admin)
            .await
            .unwrap();
        self.admin.close().await;
    }
}

fn config() -> TicketConfig {
    TicketConfig {
        guild_id: "100".into(),
        category_id: "200".into(),
        panel_channel_id: "700".into(),
        staff_role_id: "300".into(),
        cooldown_seconds: COOLDOWN_SECONDS,
    }
}

fn runtime(pool: PgPool, mock: &MockRest) -> Arc<TicketRuntime> {
    let executor =
        ActionExecutor::with_proxy("ticket-test-token".into(), Some(mock.origin())).unwrap();
    let runtime = Arc::new(
        TicketRuntime::new(pool, executor, config(), std::collections::HashMap::new()).unwrap(),
    );
    runtime.set_bot_id(400);
    runtime
}

fn button(
    action: TicketAction,
    guild: &str,
    actor: &str,
    roles: Vec<&str>,
    permissions: u64,
) -> Interaction {
    let custom_id = match action {
        TicketAction::Open => TICKET_OPEN_ID,
        TicketAction::Claim => TICKET_CLAIM_ID,
        TicketAction::Close => TICKET_CLOSE_ID,
    };
    serde_json::from_value(json!({
        "application_id":"400", "authorizing_integration_owners":{"0":guild},
        "id":"800", "token":"ticket-test-interaction-token", "type":3, "version":1, "attachment_size_limit":10485760,
        "guild_id":guild, "channel":{"id":"600","type":0,"name":"ticket-member","permissions":"0"},
        "data":{"custom_id":custom_id,"component_type":2},
        "member":{
            "roles":roles, "permissions":permissions.to_string(), "deaf":false,"mute":false,"flags":0,
            "user":{"id":actor,"username":"Member Name","discriminator":"0","avatar":null}
        }
    })).expect("wire-format ticket interaction")
}

fn channel() -> Value {
    let common = (Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::READ_MESSAGE_HISTORY)
        .bits();
    json!({"id":"600","guild_id":"100","type":0,"parent_id":"200",
    "permission_overwrites":[
        {"id":"400","type":1,"allow":(common | Permissions::MANAGE_CHANNELS.bits()).to_string(),"deny":"0"},
        {"id":"500","type":1,"allow":common.to_string(),"deny":"0"}
    ]})
}

fn private_channel(topic: &str) -> Value {
    let common = (Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::READ_MESSAGE_HISTORY)
        .bits();
    let mut body = channel();
    body["topic"] = json!(topic);
    body["permission_overwrites"] = json!([
        {"id":"100","type":0,"allow":"0","deny":Permissions::VIEW_CHANNEL.bits().to_string()},
        {"id":"400","type":1,"allow":(common | Permissions::MANAGE_CHANNELS.bits()).to_string(),"deny":"0"},
        {"id":"500","type":1,"allow":common.to_string(),"deny":"0"},
        {"id":"300","type":0,"allow":common.to_string(),"deny":"0"},
    ]);
    body
}

// Only these successful lifecycle scripts use a request-bound topic. Identity and
// private overwrites remain independent fixture literals, not request echoes.
async fn creation_receipt_mock(
    script: Vec<ScriptedResponse>,
    default: ScriptedResponse,
) -> MockRest {
    let state = std::sync::Mutex::new((std::collections::VecDeque::from(script), None::<String>));
    MockRest::with_responder(move |request| {
        let mut state = state.lock().unwrap();
        if request.method == "POST" && request.path == "/api/v10/guilds/100/channels" {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            state.1 = Some(body["topic"].as_str().expect("reservation topic").into());
        }
        let mut response = state.0.pop_front().unwrap_or_else(|| default.clone());
        if let Ok(mut body) = serde_json::from_slice::<Value>(&response.body) {
            if body["topic"] == "" {
                body["topic"] = json!(state.1.as_ref().expect("create precedes channel receipt"));
                response.body = serde_json::to_vec(&body).unwrap();
            }
        }
        response
    })
    .await
}

#[path = "ticket_receipt_retry_tests.rs"]
mod receipt_retry_tests;

fn history(id: u64) -> Value {
    json!({"id":id.to_string(),"timestamp":two_bot_core::funnel::format_iso_millis(id as i64),
        "author":{"id":"500","username":"member","discriminator":"0"},
        "content":format!("message-{id}"),"attachments":[{"url":"https://example.test/attachment"}]})
}

async fn active(runtime: &TicketRuntime, id: &str) -> Ticket {
    match runtime.store.reserve(id, "500", 0, 0).await.unwrap() {
        OpenResult::Created(_) => {}
        _ => panic!("expected reservation"),
    }
    runtime.store.record_channel(id, "600").await.unwrap();
    runtime.store.activate(id, "600").await.unwrap()
}

#[tokio::test]
async fn shared_router_refuses_unauthorized_and_foreign_guild_before_database_work() {
    let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@agent-testdb:5432/agent_test")
        .unwrap();
    let tickets = runtime(pool.clone(), &mock);
    let commands =
        CommandRuntime::with_tickets(pool, tickets.executor.clone(), Arc::clone(&tickets));
    for action in [TicketAction::Claim, TicketAction::Close] {
        commands
            .on_interaction(&button(action, "100", "501", vec![], 0))
            .await;
        assert!(tickets
            .authorize(&button(action, "100", "501", vec!["300"], 0), action)
            .is_ok());
        for permissions in [Permissions::MANAGE_CHANNELS, Permissions::ADMINISTRATOR] {
            assert!(tickets
                .authorize(
                    &button(action, "100", "501", vec![], permissions.bits()),
                    action
                )
                .is_ok());
        }
    }
    for action in [TicketAction::Open, TicketAction::Claim, TicketAction::Close] {
        commands
            .on_interaction(&button(
                action,
                "999",
                "501",
                vec!["300"],
                Permissions::ADMINISTRATOR.bits(),
            ))
            .await;
    }
    assert_eq!(
        mock.requests().len(),
        2,
        "foreign-guild router fence is silent"
    );
    for request in mock.requests() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["type"], 4);
        assert_eq!(body["data"]["flags"], 64);
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn failed_shared_defer_never_mutates_or_creates_a_channel() {
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://agent_test@agent-testdb:5432/agent_test")
        .unwrap();
    let tickets = runtime(pool.clone(), &mock);
    let commands = CommandRuntime::with_tickets(pool, tickets.executor.clone(), tickets);
    commands
        .on_interaction(&button(TicketAction::Open, "100", "500", vec![], 0))
        .await;
    assert!(mock
        .requests()
        .iter()
        .all(|r| r.path.ends_with("/callback")));
    mock.shutdown().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or CI service container"]
async fn partial_history_or_failed_insert_never_deletes_and_unsaved_close_recovers() {
    for failed_insert in [false, true] {
        let db = TestDb::new().await;
        if failed_insert {
            sqlx::raw_sql(
                "ALTER TABLE ticket_transcripts ADD CONSTRAINT reject_capture CHECK (false)",
            )
            .execute(&db.pool)
            .await
            .unwrap();
        }
        let mut script = vec![
            ScriptedResponse::json(200, channel()),
            ScriptedResponse::status(204),
        ];
        if failed_insert {
            script.push(ScriptedResponse::json(200, json!([history(1)])));
        } else {
            script.push(ScriptedResponse::json(
                200,
                json!((901..=1000).rev().map(history).collect::<Vec<_>>()),
            ));
            script.push(ScriptedResponse::status(500));
        }
        script.extend([
            ScriptedResponse::json(200, channel()),
            ScriptedResponse::status(204),
        ]);
        let mock = MockRest::start(script, ScriptedResponse::status(500)).await;
        let runtime = runtime(db.pool.clone(), &mock);
        let ticket = active(&runtime, "unsaved").await;
        assert!(runtime.close(&ticket).await.is_err());
        assert!(!runtime.store.transcript_exists("unsaved").await.unwrap());
        assert_eq!(
            runtime.store.get("unsaved").await.unwrap().unwrap().status,
            TicketStatus::Closing
        );
        assert!(mock.requests().iter().all(|r| r.method != "DELETE"));
        sqlx::query("UPDATE tickets SET closing_started_at=$1 WHERE id='unsaved'")
            .bind(two_bot_core::funnel::format_iso_millis(
                now_millis_for_test() - INTERRUPTED_AFTER_MS - 1,
            ))
            .execute(&db.pool)
            .await
            .unwrap();
        let stale = runtime.store.get("unsaved").await.unwrap().unwrap();
        assert!(runtime.recover_ticket(&stale).await.is_ok());
        assert_eq!(
            runtime.store.get("unsaved").await.unwrap().unwrap().status,
            TicketStatus::Open
        );
        let put = mock
            .requests()
            .into_iter()
            .rfind(|r| r.method == "PUT")
            .unwrap();
        let body: Value = serde_json::from_slice(&put.body).unwrap();
        let allow: u64 = body["allow"].as_str().unwrap().parse().unwrap();
        assert_ne!(allow & Permissions::SEND_MESSAGES.bits(), 0);
        assert!(runtime
            .store
            .save_transcript(
                "unsaved",
                stale.closing_started_at.unwrap(),
                now_millis_for_test(),
                format_transcript(vec![])
            )
            .await
            .is_err());
        mock.shutdown().await;
        db.close().await;
    }
}

#[tokio::test]
#[ignore = "requires agent-testdb or CI service container"]
async fn uncertain_create_survives_restart_and_uses_exact_topic_without_duplicate_create() {
    let db = TestDb::new().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"id":"200","guild_id":"100","type":4})),
            ScriptedResponse::json(201, json!({"unexpected":"missing channel id"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let first = runtime(db.pool.clone(), &mock);
    assert!(first
        .execute(
            &button(TicketAction::Open, "100", "500", vec![], 0),
            TicketAction::Open
        )
        .await
        .is_err());
    let ticket = first.store.recoverable().await.unwrap().remove(0);
    assert_eq!(ticket.status, TicketStatus::Creating);
    assert!(ticket.channel_id.is_none());
    sqlx::query("UPDATE tickets SET created_at=$1 WHERE id=$2")
        .bind(two_bot_core::funnel::format_iso_millis(
            now_millis_for_test() - INTERRUPTED_AFTER_MS - 1,
        ))
        .bind(&ticket.id)
        .execute(&db.pool)
        .await
        .unwrap();
    mock.shutdown().await;
    drop(first);
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(
                200,
                json!([{"id":"600","type":0,"topic":format!("two-ticket:{}",ticket.id)}]),
            ),
            ScriptedResponse::json(200, private_channel(&format!("two-ticket:{}", ticket.id))),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let restarted = runtime(db.pool.clone(), &mock);
    let stale = restarted.store.get(&ticket.id).await.unwrap().unwrap();
    assert!(restarted.recover_ticket(&stale).await.is_ok());
    assert_eq!(
        restarted
            .store
            .get(&ticket.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TicketStatus::Closed
    );
    assert!(mock.requests().iter().all(|r| r.method != "POST"));
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or CI service container"]
async fn safe_create_rejection_releases_reservation_but_failed_controls_cleanup_is_durable() {
    let db = TestDb::new().await;
    let mock = creation_receipt_mock(
        vec![
            ScriptedResponse::json(200, json!({"id":"200","guild_id":"100","type":4})),
            ScriptedResponse::json(403, json!({"code":50013})),
            ScriptedResponse::json(200, json!({"id":"200","guild_id":"100","type":4})),
            ScriptedResponse::json(201, private_channel("")),
            ScriptedResponse::status(500),
            ScriptedResponse::json(200, private_channel("")),
            ScriptedResponse::json(403, json!({"code":50013})),
            ScriptedResponse::json(404, json!({"code":10003})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(db.pool.clone(), &mock);
    let open = button(TicketAction::Open, "100", "500", vec![], 0);
    assert!(runtime.execute(&open, TicketAction::Open).await.is_err());
    assert!(runtime.store.recoverable().await.unwrap().is_empty());
    assert!(runtime.execute(&open, TicketAction::Open).await.is_err());
    let ticket = runtime.store.recoverable().await.unwrap().remove(0);
    assert_eq!(ticket.status, TicketStatus::CleanupPending);
    assert_eq!(ticket.channel_id.as_deref(), Some("600"));
    assert!(!runtime.store.transcript_exists(&ticket.id).await.unwrap());
    assert!(runtime.recover_ticket(&ticket).await.is_ok());
    assert_eq!(
        runtime.store.get(&ticket.id).await.unwrap().unwrap().status,
        TicketStatus::Closed
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or CI service container"]
async fn legacy_saved_close_and_member_erasure_preserve_guild_fences() {
    let db = TestDb::new().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::json(404, json!({"code":10003}))],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(db.pool.clone(), &mock);
    active(&runtime, "legacy").await;
    runtime.store.begin_close("legacy", 1).await.unwrap();
    runtime
        .store
        .save_transcript(
            "legacy",
            1,
            now_millis_for_test(),
            format_transcript(vec![]),
        )
        .await
        .unwrap();
    // Emulate a legacy crash between INSERT and the separate cleanup transition.
    sqlx::query("UPDATE tickets SET status='closing', closed_at=NULL WHERE id='legacy'")
        .execute(&db.pool)
        .await
        .unwrap();
    let ticket = runtime.store.get("legacy").await.unwrap().unwrap();
    assert!(runtime.recover_ticket(&ticket).await.is_ok());
    assert_eq!(
        runtime.store.get("legacy").await.unwrap().unwrap().status,
        TicketStatus::Closed
    );
    let foreign = TicketStore::new(db.pool.clone(), "999".into()).unwrap();
    assert_eq!(foreign.erase_member("500").await.unwrap(), 0);
    assert!(runtime.store.transcript_exists("legacy").await.unwrap());
    assert_eq!(runtime.store.erase_member("500").await.unwrap(), 1);
    assert!(!runtime.store.transcript_exists("legacy").await.unwrap());
    assert!(runtime.store.get("legacy").await.unwrap().is_none());
    assert!(mock.requests().iter().all(|r| r.method != "PUT"));
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or CI service container"]
async fn missing_open_channel_requires_typed_absence_and_releases_the_reservation() {
    let db = TestDb::new().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(403, json!({"code":50013})),
            ScriptedResponse::status(500),
            ScriptedResponse::json(404, json!({"message":"Unknown Channel 10003"})),
            ScriptedResponse::json(404, json!({"code":"10003"})),
            ScriptedResponse::json(404, json!({"code":10003})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(db.pool.clone(), &mock);
    let ticket = active(&runtime, "missing").await;
    for _ in 0..4 {
        assert!(runtime.recover_ticket(&ticket).await.is_err());
        assert_eq!(
            runtime.store.get("missing").await.unwrap().unwrap().status,
            TicketStatus::Open
        );
        assert!(matches!(
            runtime.store.reserve("blocked", "500", 1, 0).await.unwrap(),
            OpenResult::Refused(OpenDecision::Existing { .. })
        ));
        assert!(!runtime.store.transcript_exists("missing").await.unwrap());
    }
    assert!(runtime.recover_ticket(&ticket).await.is_ok());
    assert_eq!(
        runtime.store.get("missing").await.unwrap().unwrap().status,
        TicketStatus::Closed
    );
    assert!(!runtime.store.transcript_exists("missing").await.unwrap());
    assert!(matches!(
        runtime
            .store
            .reserve("replacement", "500", 2, 0)
            .await
            .unwrap(),
        OpenResult::Created(_)
    ));
    assert_eq!(mock.requests().len(), 5);
    assert!(mock.requests().iter().all(|r| r.method == "GET"));
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires agent-testdb or CI service container"]
async fn missing_open_retirement_rechecks_guild_channel_state_and_saved_capture() {
    let db = TestDb::new().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(db.pool.clone(), &mock);
    active(&runtime, "fenced").await;
    assert!(runtime
        .store
        .retire_missing_open("fenced", "601", 2)
        .await
        .is_err());
    let foreign = TicketStore::new(db.pool.clone(), "999".into()).unwrap();
    assert!(foreign
        .retire_missing_open("fenced", "600", 2)
        .await
        .is_err());
    assert_eq!(
        runtime.store.get("fenced").await.unwrap().unwrap().status,
        TicketStatus::Open
    );
    runtime.store.begin_close("fenced", 3).await.unwrap();
    assert!(runtime
        .store
        .retire_missing_open("fenced", "600", 4)
        .await
        .is_err());
    runtime
        .store
        .save_transcript("fenced", 3, 4, format_transcript(vec![]))
        .await
        .unwrap();
    assert!(runtime
        .store
        .retire_missing_open("fenced", "600", 5)
        .await
        .is_err());
    // A legacy inconsistent open row must not erase or reinterpret saved evidence.
    sqlx::query("UPDATE tickets SET status='open', closing_started_at=NULL, closed_at=NULL WHERE id='fenced'")
        .execute(&db.pool).await.unwrap();
    assert!(runtime
        .store
        .retire_missing_open("fenced", "600", 5)
        .await
        .is_err());
    assert!(runtime.store.transcript_exists("fenced").await.unwrap());
    assert_eq!(
        runtime.store.get("fenced").await.unwrap().unwrap().status,
        TicketStatus::Open
    );
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
    db.close().await;
}
