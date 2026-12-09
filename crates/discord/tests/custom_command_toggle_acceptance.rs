#![cfg(feature = "db")]

//! Protected behavioral acceptance for pausing/resuming a saved response.
//!
//! Public contract: /command-disable name:<name> and /command-enable name:<name>
//! are guild-only, Manage Server, automation-gated management operations. A
//! successful transition changes only enabled and update/audit metadata. A
//! repeated state is an explicit no-op, not an implicit registry repair. Failed
//! publication is a committed save, not a failed validation or a confirmed sync.
//!
//! The real router, service, Postgres store and executor run here; only Discord
//! HTTP is doubled. All DB fixtures use the guarded disposable test service.
//! No product adapter, schema change, ignored test or implementation is supplied.

use crate::common;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::{postgres::PgConnectOptions, postgres::PgPoolOptions, PgPool};
use twilight_model::{application::interaction::Interaction, channel::Message};
use two_bot_core::{
    automation_transfer as transfer, custom_command_service as service,
    custom_command_store as store,
    custom_commands::{
        builtin_command_names, max_custom_commands, publishable_builtin_names,
        reserved_command_names, AutomationMessageAcceptance, CommandError, PutCommandInput,
        StoredCommand,
    },
    InteractionRouter, RouterGates, AUTOMATIONS_DISABLED_REPLY, MANAGE_SERVER_REQUIRED,
};
use two_bot_discord::{
    custom_commands::{CustomCommandError, CustomCommandRuntime, TextCommandOutcome},
    ActionExecutor,
};
use two_bot_testsupport::TestDatabase;

const ENABLE: &str = "command-enable";
const DISABLE: &str = "command-disable";
const TEMPLATE: &str = "Saved {user} {username} in {server} {channel}";
const AT: &str = "2026-10-01T00:00:00Z";

fn gates(automations: bool) -> RouterGates {
    RouterGates {
        configured_guild: Some(2222),
        automations,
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

fn runtime(pool: PgPool, executor: ActionExecutor, automations: bool) -> CustomCommandRuntime {
    let mut router = InteractionRouter::new(gates(automations));
    CustomCommandRuntime::register(&mut router);
    CustomCommandRuntime::new(pool, Arc::new(router), executor, 1111)
}

fn option(name: &str, value: &str) -> Value {
    json!({"name": name, "type": 3, "value": value})
}

fn interaction(id: u64, command: &str, permissions: u64, options: Vec<Value>) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "token": format!("toggle-fixture-{id}"), "version": 1, "attachment_size_limit": 10485760,
        "guild_id": "2222", "channel": {"id": "4444", "type": 0, "name": "commands"},
        "authorizing_integration_owners": {"0": "2222"}, "entitlements": [],
        "member": {
            "permissions": permissions.to_string(), "roles": [], "joined_at": null,
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": "3333", "username": "tester", "discriminator": "0000", "avatar": null}
        },
        "data": {"id": "5555", "name": command, "type": 1, "options": options}
    }))
    .expect("Twilight guild interaction fixture")
}

fn toggle(id: u64, enabled: bool, name: &str) -> Interaction {
    interaction(
        id,
        if enabled { ENABLE } else { DISABLE },
        32,
        vec![option("name", name)],
    )
}

fn prefix(id: u64, actor: u64) -> Message {
    serde_json::from_value(json!({
        "id": id.to_string(), "guild_id": "2222", "channel_id": "4444", "type": 0,
        "author": {"id": actor.to_string(), "username": "tester", "discriminator": "0000", "avatar": null},
        "content": "!faq ordinary arguments", "timestamp": "2026-10-24T00:00:00.000000+00:00",
        "edited_timestamp": null, "tts": false, "mention_everyone": false,
        "mentions": [], "mention_roles": [], "attachments": [], "embeds": [], "pinned": false
    }))
    .expect("human prefix fixture")
}

#[derive(Default)]
struct WireFailures {
    publish: AtomicBool,
    ack: AtomicBool,
}

fn reply_to(request: &RestRequest, failures: &WireFailures) -> ScriptedResponse {
    match request.method.as_str() {
        "POST" if request.path.ends_with("/callback") => {
            ScriptedResponse::status(if failures.ack.load(Ordering::SeqCst) {
                403
            } else {
                204
            })
        }
        "PATCH" if request.path.ends_with("/messages/@original") => {
            ScriptedResponse::json(200, json!({"id": "9000"}))
        }
        "POST" if request.path.ends_with("/channels/4444/messages") => {
            ScriptedResponse::json(200, json!({"id": "9001"}))
        }
        "PUT" if request.path == "/api/v10/applications/1111/guilds/2222/commands" => {
            if failures.publish.load(Ordering::SeqCst) {
                return ScriptedResponse::status(403);
            }
            let mut receipt: Value =
                serde_json::from_slice(&request.body).expect("publication JSON");
            for (index, row) in receipt
                .as_array_mut()
                .expect("full-set publication")
                .iter_mut()
                .enumerate()
            {
                row["id"] = json!((8000 + index).to_string());
                row["application_id"] = json!("1111");
                row["version"] = json!("1");
                row["type"] = json!(1);
            }
            ScriptedResponse::json(200, receipt)
        }
        _ => ScriptedResponse::status(403),
    }
}

struct Fixture {
    db: TestDatabase,
    mock: MockRest,
    executor: ActionExecutor,
    runtime: CustomCommandRuntime,
    #[allow(dead_code)]
    failures: Arc<WireFailures>,
}

impl Fixture {
    async fn new(enabled: bool) -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("explicit disposable test bootstrap required");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("isolated migrated fixture, never application credentials");
        seed(db.pool(), "2222", "faq", "!faq", TEMPLATE, enabled).await;
        seed(
            db.pool(),
            "2222",
            "other",
            "!other",
            "Other saved response",
            true,
        )
        .await;
        seed(
            db.pool(),
            "9999",
            "faq",
            "!faq",
            "Foreign private definition",
            true,
        )
        .await;
        let failures = Arc::new(WireFailures::default());
        let policy = Arc::clone(&failures);
        let mock = MockRest::with_responder(move |request| reply_to(request, &policy)).await;
        let executor = ActionExecutor::with_proxy("toggle-fixture".to_owned(), Some(mock.origin()))
            .expect("loopback-only executor");
        let runtime = runtime(db.pool().clone(), executor.clone(), true);
        Self {
            db,
            mock,
            executor,
            runtime,
            failures,
        }
    }

    async fn observe(&self, input: &Interaction) -> Observed {
        observe(&self.runtime, &self.mock, input).await
    }

    #[allow(dead_code)]
    async fn text(&self, id: u64, actor: u64) -> Result<TextCommandOutcome, CustomCommandError> {
        self.runtime
            .handle_message(
                &prefix(id, actor),
                AutomationMessageAcceptance::Unmatched,
                true,
                Some("Test guild"),
            )
            .await
    }

    async fn close(self) {
        drop(self.runtime);
        drop(self.executor);
        self.mock.shutdown().await;
        self.db
            .close()
            .await
            .expect("drop only the owned test database");
    }
}

async fn seed(
    pool: &PgPool,
    guild: &str,
    name: &str,
    trigger: &str,
    template: &str,
    enabled: bool,
) {
    store::put_command(
        pool,
        &StoredCommand {
            guild_id: guild.to_owned(),
            name: name.to_owned(),
            description: "Saved description".to_owned(),
            template: template.to_owned(),
            text_trigger: Some(trigger.to_owned()),
            enabled,
        },
        "66",
        "67",
        AT,
        AT,
    )
    .await
    .expect("seed through the real store");
}

async fn definitions(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar("SELECT to_jsonb(c) FROM automation_commands c ORDER BY guild_id, name")
        .fetch_all(pool)
        .await
        .expect("all fields, including creator and timestamps")
}

async fn facts(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar("SELECT to_jsonb(a) FROM automation_audit_log a ORDER BY id")
        .fetch_all(pool)
        .await
        .expect("all immutable audit facts")
}

fn row(rows: &[Value]) -> &Value {
    rows.iter()
        .find(|row| row["guild_id"] == "2222" && row["name"] == "faq")
        .expect("paused is saved, not deleted")
}

struct Observed {
    result: Result<bool, CustomCommandError>,
    requests: Vec<RestRequest>,
    id: u64,
}

async fn observe(runtime: &CustomCommandRuntime, mock: &MockRest, input: &Interaction) -> Observed {
    let start = mock.requests().len();
    let result = runtime.handle_interaction(input, Some("Test guild")).await;
    Observed {
        result,
        requests: mock.requests()[start..].to_vec(),
        id: input.id.get(),
    }
}

fn body(request: &RestRequest) -> Value {
    serde_json::from_slice(&request.body).expect("captured wire JSON")
}

fn no_mentions(value: &Value) {
    assert_eq!(value["allowed_mentions"]["parse"], json!([]));
    for kind in ["users", "roles"] {
        assert!(
            value["allowed_mentions"][kind].is_null()
                || value["allowed_mentions"][kind] == json!([])
        );
    }
    assert_ne!(value["allowed_mentions"]["replied_user"], true);
}

fn private_reply(observed: &Observed) -> String {
    assert!(
        matches!(observed.result, Ok(true)),
        "management must own the request: {:?}",
        observed.result
    );
    let callback = format!(
        "/interactions/{}/toggle-fixture-{}/callback",
        observed.id, observed.id
    );
    let edit = format!(
        "/webhooks/1111/toggle-fixture-{}/messages/@original",
        observed.id
    );
    let mut replies = Vec::new();
    for request in &observed.requests {
        if request.method == "PUT" {
            assert_eq!(
                request.path, "/api/v10/applications/1111/guilds/2222/commands",
                "only full guild replacement is permitted"
            );
        } else {
            assert!(
                (request.method == "POST" && request.path.ends_with(&callback))
                    || (request.method == "PATCH" && request.path.ends_with(&edit)),
                "no channel send, delete, DM or second owner: {request:?}"
            );
            replies.push(request);
        }
    }
    let first = replies.first().expect("one private acknowledgement");
    assert_eq!(first.method, "POST");
    let initial = body(first);
    assert_eq!(
        initial["data"]["flags"].as_u64().unwrap_or(0) & 64,
        64,
        "management is private"
    );
    no_mentions(&initial["data"]);
    let content = if initial["type"] == 5 {
        assert_eq!(replies.len(), 2, "defer then exactly one completion");
        assert_eq!(replies[1].method, "PATCH");
        let completion = body(replies[1]);
        no_mentions(&completion);
        completion["content"]
            .as_str()
            .expect("completion text")
            .to_owned()
    } else {
        assert_eq!(initial["type"], 4);
        assert_eq!(replies.len(), 1);
        initial["data"]["content"]
            .as_str()
            .expect("refusal text")
            .to_owned()
    };
    assert!(!content.is_empty());
    assert!(content.encode_utf16().count() <= 2000);
    content
}

fn publications(requests: &[RestRequest]) -> Vec<Value> {
    requests
        .iter()
        .filter(|r| r.method == "PUT")
        .map(body)
        .collect()
}

fn published_names(set: &Value) -> Vec<&str> {
    set.as_array()
        .expect("whole registry")
        .iter()
        .map(|r| r["name"].as_str().expect("command name"))
        .collect()
}

fn assert_full_set(set: &Value, enabled: bool) {
    let names = published_names(set);
    assert_eq!(
        names.iter().filter(|&&name| name == "faq").count(),
        usize::from(enabled)
    );
    assert_eq!(names.iter().filter(|&&name| name == "other").count(), 1);
    for builtin in InteractionRouter::new(gates(true))
        .publish_set(&[])
        .expect("gated builtins")
    {
        assert_eq!(
            names.iter().filter(|&&name| name == builtin.name).count(),
            1,
            "retain builtin /{}",
            builtin.name
        );
    }
    assert!(!names.contains(&"foreign"));
    assert!(names.len() <= 100);
}

fn changed_reply(observed: &Observed, enabled: bool) {
    changed_named_reply(observed, enabled, "faq");
}

fn changed_named_reply(observed: &Observed, enabled: bool, name: &str) {
    let text = private_reply(observed).to_ascii_lowercase();
    assert!(text.contains(name), "saved command name: {text}");
    assert!(
        text.contains(if enabled { "enabled" } else { "disabled" }),
        "name saved state: {text}"
    );
    assert!(
        !text.contains("removed") && !text.contains("deleted"),
        "pausing is not removal: {text}"
    );
}

#[tokio::test]
async fn toggle_refuses_authority_and_feature_gates_before_store_access() {
    let pool = PgPoolOptions::new().connect_lazy_with(
        PgConnectOptions::new()
            .host("agent-testdb")
            .username("agent_test")
            .password(""),
    );
    pool.close().await;
    let mock = MockRest::with_responder(|r| reply_to(r, &WireFailures::default())).await;
    let executor = ActionExecutor::with_proxy("toggle-fixture".to_owned(), Some(mock.origin()))
        .expect("loopback executor");
    for (index, command) in [DISABLE, ENABLE].iter().enumerate() {
        for (enabled, permissions, expected) in [
            (true, 0, MANAGE_SERVER_REQUIRED),
            (false, 32, AUTOMATIONS_DISABLED_REPLY),
        ] {
            let service = runtime(pool.clone(), executor.clone(), enabled);
            let input = interaction(
                100 + index as u64,
                command,
                permissions,
                vec![option("name", "faq")],
            );
            let observed = observe(&service, &mock, &input).await;
            assert_eq!(
                private_reply(&observed),
                expected,
                "permission/gate precedes name validation, SQL and publication"
            );
            assert!(publications(&observed.requests).is_empty());
        }
    }
    mock.shutdown().await;
}

#[tokio::test]
async fn toggle_invalid_missing_and_forged_options_never_reactivate_or_create_a_definition() {
    let f = Fixture::new(false).await;
    let before = definitions(f.db.pool()).await;
    let audit_before = facts(f.db.pool()).await;
    seed(
        f.db.pool(),
        "9999",
        "foreign_only",
        "!foreign_only",
        "Foreign secret",
        true,
    )
    .await;
    let with_foreign = definitions(f.db.pool()).await;
    let invalid = vec![
        vec![],
        vec![option("name", "")],
        vec![option("name", " ")],
        vec![option("name", "missing")],
        vec![option("name", "foreign_only")],
        vec![option("name", "!faq")],
        vec![option("name", "bad name")],
        vec![option("name", &"x".repeat(33))],
        vec![option("name", &"😀".repeat(17))],
        vec![json!({"name":"name", "type":4, "value":1})],
        vec![option("name", "faq"), option("name", "other")],
        vec![
            option("name", "faq"),
            json!({"name":"name", "type":5, "value":true}),
        ],
        vec![
            option("name", "faq"),
            option("template", "Injected replacement"),
        ],
        vec![option("name", "faq"), option("text-trigger", "!stolen")],
    ];
    let mut seen = Vec::new();
    for (index, options) in invalid.into_iter().enumerate() {
        for command in [ENABLE, DISABLE] {
            seen.push(
                f.observe(&interaction(
                    400 + index as u64,
                    command,
                    32,
                    options.clone(),
                ))
                .await,
            );
        }
    }
    let after = definitions(f.db.pool()).await;
    let audit_after = facts(f.db.pool()).await;
    f.close().await;
    assert_eq!(row(&before)["enabled"], false);
    assert_eq!(
        with_foreign, after,
        "refusals are zero-write, including foreign rows and timestamps"
    );
    assert_eq!(
        audit_before, audit_after,
        "no mutation/run facts for malformed or missing targets"
    );
    for observed in seen {
        let text = private_reply(&observed).to_ascii_lowercase();
        assert!(publications(&observed.requests).is_empty());
        assert!(
            !text.contains("saved /")
                && !text.contains("removed /")
                && !text.starts_with("enabled /")
        );
        assert!(
            text.contains("name")
                || text.contains("option")
                || text.contains("found")
                || text.contains("invalid"),
            "actionable refusal: {text}"
        );
        assert!(!text.contains("Foreign secret") && !text.contains("Injected replacement"));
    }
}

#[tokio::test]
async fn toggle_paused_trigger_remains_owned_and_existing_replacement_semantics_stay_live() {
    let f = Fixture::new(true).await;
    let disabled = f.observe(&toggle(601, false, "faq")).await;
    let paused = definitions(f.db.pool()).await;
    let conflict = service::put(
        f.db.pool(),
        true,
        "2222",
        "3333",
        &PutCommandInput {
            name: "rival".to_owned(),
            description: "Rival".to_owned(),
            template: "Rival body".to_owned(),
            text_trigger: Some("!faq".to_owned()),
        },
        "rival-conflict",
        AT,
    )
    .await;
    let after_conflict = definitions(f.db.pool()).await;
    let replaced = f
        .observe(&interaction(
            602,
            "command",
            32,
            vec![
                option("name", "faq"),
                option("template", "Explicit replacement"),
                option("description", "Replacement description"),
                option("text-trigger", "!replacement"),
            ],
        ))
        .await;
    let after_replace = definitions(f.db.pool()).await;
    f.close().await;
    changed_reply(&disabled, false);
    assert!(
        matches!(conflict, Err(service::ServiceError::TriggerInUse)),
        "pause cannot free a stored trigger for a rival"
    );
    assert_eq!(paused, after_conflict);
    assert_eq!(
        private_reply(&replaced),
        "Saved /faq.",
        "the separate replacement command is not redesigned"
    );
    assert_eq!(row(&after_replace)["enabled"], true);
    assert_eq!(row(&after_replace)["template"], "Explicit replacement");
    assert_eq!(
        row(&after_replace)["description"],
        "Replacement description"
    );
    assert_eq!(row(&after_replace)["text_trigger"], "!replacement");
    assert_eq!(row(&after_replace)["created_by"], "66");
    assert_eq!(
        row(&after_replace)["created_at"],
        row(&paused)["created_at"]
    );
}

#[tokio::test]
async fn toggle_audit_failure_rolls_back_state_and_never_publishes() {
    for enabled in [false, true] {
        let f = Fixture::new(!enabled).await;
        sqlx::raw_sql("CREATE FUNCTION refuse_toggle_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture audit refusal'; END; $$; CREATE TRIGGER refuse_toggle_audit BEFORE INSERT ON automation_audit_log FOR EACH ROW EXECUTE FUNCTION refuse_toggle_audit();")
            .execute(f.db.pool()).await.expect("test-owned audit-failure injection");
        let before = definitions(f.db.pool()).await;
        let observed = f.observe(&toggle(901, enabled, "faq")).await;
        let after = definitions(f.db.pool()).await;
        let audit = facts(f.db.pool()).await;
        f.close().await;
        assert!(
            matches!(observed.result, Err(CustomCommandError::Storage)),
            "required audit is atomic with the transition: {:?}",
            observed.result
        );
        assert_eq!(before, after);
        assert!(audit.is_empty());
        assert!(publications(&observed.requests).is_empty());
        assert_eq!(
            observed.requests.len(),
            2,
            "ack then one safe completion, not a stranded defer"
        );
        let text = body(&observed.requests[1])["content"]
            .as_str()
            .expect("failure reply")
            .to_owned();
        assert!(
            !text.contains("fixture audit refusal")
                && !text.contains("Removed")
                && !text.contains("Saved /")
        );
        no_mentions(&body(&observed.requests[1]));
    }
}

#[tokio::test]
async fn toggle_failed_acknowledgement_never_changes_or_reactivates_saved_state() {
    for enabled in [false, true] {
        let f = Fixture::new(!enabled).await;
        let before = definitions(f.db.pool()).await;
        f.failures.ack.store(true, Ordering::SeqCst);
        let observed = f.observe(&toggle(1001, enabled, "faq")).await;
        let after = definitions(f.db.pool()).await;
        let audit = facts(f.db.pool()).await;
        f.close().await;
        assert!(matches!(observed.result, Err(CustomCommandError::Delivery)));
        assert_eq!(before, after);
        assert!(audit.is_empty());
        assert_eq!(
            observed.requests.len(),
            1,
            "one refused defer, no retry/publication/completion"
        );
        assert!(observed.requests[0].path.ends_with("/callback"));
    }
}

#[tokio::test]
async fn toggle_committed_disable_blocks_stale_invocations_while_publication_is_in_flight() {
    let f = Fixture::new(true).await;
    // Gate the transition's PUT, not a guessed sleep. The prior registry really
    // contains faq; release it only after checking invocation against saved state.
    let initial = InteractionRouter::new(gates(true))
        .publish_set(&[
            StoredCommand {
                guild_id: "2222".to_owned(),
                name: "faq".to_owned(),
                description: "Saved description".to_owned(),
                template: TEMPLATE.to_owned(),
                text_trigger: Some("!faq".to_owned()),
                enabled: true,
            }
            .registry_entry(),
            StoredCommand {
                guild_id: "2222".to_owned(),
                name: "other".to_owned(),
                description: "Saved description".to_owned(),
                template: "Other saved response".to_owned(),
                text_trigger: Some("!other".to_owned()),
                enabled: true,
            }
            .registry_entry(),
        ])
        .expect("initial registry");
    let receipt = |count: usize| {
        ScriptedResponse::json(200, Value::Array((0..count).map(|i| json!({"id": (8000+i).to_string(), "application_id":"1111", "version":"1", "type":1, "name":format!("receipt-{i}"), "description":"fixture"})).collect()))
    };
    let (mock, gate) = MockRest::start_gated_at(
        vec![
            receipt(initial.len()),
            ScriptedResponse::status(204),
            ScriptedResponse::status(403),
        ],
        ScriptedResponse::json(200, json!({"id":"9000"})),
        2,
    )
    .await;
    let executor = ActionExecutor::with_proxy("toggle-fixture".to_owned(), Some(mock.origin()))
        .expect("loopback executor");
    let service = runtime(f.db.pool().clone(), executor, true);
    service
        .sync_registry()
        .await
        .expect("confirmed pre-disable picker");
    let task_runtime = service.clone();
    let task = tokio::spawn(async move {
        task_runtime
            .handle_interaction(&toggle(1301, false, "faq"), Some("Test guild"))
            .await
    });
    let reached = tokio::time::timeout(Duration::from_secs(3), gate.wait_for_request())
        .await
        .is_ok();
    let during = definitions(f.db.pool()).await;
    let before_invocation = facts(f.db.pool()).await;
    let start = mock.requests().len();
    let invocations = if reached {
        Some(
            tokio::time::timeout(Duration::from_secs(2), async {
                let slash = interaction(1302, "faq", 0, vec![]);
                let prefix = prefix(1303, 3334);
                tokio::join!(
                    service.handle_interaction(&slash, Some("Test guild")),
                    service.handle_message(
                        &prefix,
                        AutomationMessageAcceptance::Unmatched,
                        true,
                        Some("Test guild")
                    )
                )
            })
            .await,
        )
    } else {
        None
    };
    let invocation_requests = mock.requests()[start..].to_vec();
    let after_invocation = facts(f.db.pool()).await;
    gate.release();
    let result = task.await.expect("disable task completes");
    let requests = mock.requests();
    mock.shutdown().await;
    drop(service);
    f.close().await;
    assert!(
        reached,
        "disable must reach full-set publication after committing"
    );
    assert_eq!(row(&during)["enabled"], false);
    assert!(matches!(invocations, Some(Ok((Ok(false), Ok(TextCommandOutcome::Ignored))))), "both stale invocation surfaces settle without REST even while publication is held: {invocations:?}");
    assert!(
        invocation_requests.is_empty(),
        "stale picker cannot bypass persisted pause during PUT"
    );
    assert_eq!(
        before_invocation, after_invocation,
        "no stale run or replay claim"
    );
    assert!(matches!(result, Ok(true)));
    assert_full_set(&publications(&requests)[1], false);
}

// Capacity pins: the parser envelope is the guild ceiling (100); the planner
// and PUT path refuse only past it, with a no-growth exception for rows
// saved under an older budget. Publication withholds excess customs instead
// of failing. The live custom budget derives from the publishable set via
// `max_custom_commands` (squatted-but-unpublished names hold no slots), so
// a new builtin never silently strands a catalog; the fixed 33-row catalog
// below exercises the stranded-over-budget path.
const STRANDED_CATALOG_ROWS: usize = 33;
const STRANDED_CATALOG_PLUS_ONE: usize = 34;

fn bulk_name(index: usize) -> String {
    format!("zzbulk{index:02}")
}

fn bulk_stored(index: usize) -> StoredCommand {
    let name = bulk_name(index);
    StoredCommand {
        guild_id: "2222".to_owned(),
        name: name.clone(),
        description: format!("Bulk {index}"),
        template: format!("Bulk reply {index} {{username}}"),
        text_trigger: Some(format!("!{name}")),
        enabled: true,
    }
}

fn bulk_import_body(count: usize) -> Value {
    let commands: Vec<Value> = (0..count)
        .map(|index| {
            let name = bulk_name(index);
            json!({
                "name": name,
                "description": format!("Bulk {index}"),
                "template": format!("Bulk reply {index} {{username}}"),
                "text_trigger": format!("!{name}"),
            })
        })
        .collect();
    json!({"version": 1, "commands": commands})
}

fn bulk_update_body(count: usize) -> Value {
    let commands: Vec<Value> = (0..count)
        .map(|index| {
            let name = bulk_name(index);
            json!({
                "name": name,
                "description": format!("Bulk updated {index}"),
                "template": format!("Updated {index} {{username}} in {{server}}"),
                "text_trigger": format!("!{name}"),
            })
        })
        .collect();
    json!({
        "version": 1,
        "overwrite": true,
        "commands": commands,
    })
}

#[test]
fn custom_catalog_33_row_export_parses_and_diffs_without_growth() {
    let reserved = reserved_command_names();
    for index in 0..STRANDED_CATALOG_PLUS_ONE {
        let name = bulk_name(index);
        assert!(
            !reserved.contains(&name),
            "bulk catalog must not collide: {name}"
        );
        assert!(!builtin_command_names().contains(&name));
    }
    let rows: Vec<StoredCommand> = (0..STRANDED_CATALOG_ROWS).map(bulk_stored).collect();
    let document = transfer::export_document(&rows);
    assert_eq!(document.version, 1);
    assert_eq!(document.commands.len(), 33);
    let names: Vec<&str> = document
        .commands
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "export is stable sorted");
    let body = serde_json::to_value(&document).expect("export serializes");
    let parsed = transfer::parse_import_document(&body, 33).expect("33-row catalog parses");
    assert_eq!(parsed.entries.len(), 33);
    assert_eq!(parsed.invalid_entries, 0);
    assert!(!parsed.overwrite);
    // The planner budget follows the live publishable set; fresh growth
    // past it is refused even though the envelope allows the parse.
    let budget = max_custom_commands(publishable_builtin_names().len());
    assert_eq!(
        transfer::diff_import(&[], &parsed, &reserved, false),
        Err(CommandError::OverCapacity(budget)),
        "33 fresh customs exceed the live budget"
    );
    // The parser envelope is the guild ceiling; the per-guild custom budget
    // is enforced in planning, where stored rows are known.
    assert_eq!(
        transfer::max_import_entries(),
        100,
        "parser envelope is the guild ceiling"
    );
    assert!(
        transfer::max_import_entries() > budget,
        "envelope stays above the planner budget"
    );
    let overflow_body = bulk_import_body(101);
    let parser_overflow =
        transfer::parse_import_document(&overflow_body, transfer::max_import_entries());
    assert!(
        matches!(
            parser_overflow,
            Err(transfer::ImportParseError::TooManyEntries {
                count: 101,
                max: 100
            })
        ),
        "parser refuses past the ceiling: {parser_overflow:?}"
    );
    let parsed_loose =
        transfer::parse_import_document(&overflow_body, 101).expect("loose parse reaches planner");
    assert_eq!(
        transfer::diff_import(&[], &parsed_loose, &reserved, true),
        Err(CommandError::OverCapacity(budget)),
        "101-row union overflows the planner budget"
    );
    // ...while a full-ceiling catalog still re-imports unchanged.
    let stranded: Vec<StoredCommand> = (0..100).map(bulk_stored).collect();
    let stranded_body =
        serde_json::to_value(transfer::export_document(&stranded)).expect("export serializes");
    let stranded_parsed =
        transfer::parse_import_document(&stranded_body, transfer::max_import_entries())
            .expect("full-ceiling catalog parses");
    let stranded_diff =
        transfer::diff_import(&stranded, &stranded_parsed, &reserved, false).expect("no growth");
    assert_eq!(stranded_diff.unchanged.len(), 100);
    let updates = transfer::parse_import_document(&bulk_update_body(STRANDED_CATALOG_ROWS), 33)
        .expect("no-growth bulk updates parse");
    let planned = transfer::diff_import(&rows, &updates, &reserved, true).expect("no-growth plans");
    assert_eq!(planned.to_update.len(), 33);
    assert!(planned.to_create.is_empty());
    assert!(planned.rejected.is_empty());
    let same = transfer::parse_import_document(&body, 33).expect("same content parses");
    let converged =
        transfer::diff_import(&rows, &same, &reserved, false).expect("same content converges");
    assert_eq!(converged.unchanged.len(), 33);
    assert_eq!(converged.accepted_entry_indices.len(), 33);
}
