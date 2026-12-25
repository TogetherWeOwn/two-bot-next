#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use common::{aged_message_id, fresh_message_id, MockRest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sqlx::PgPool;
use twilight_model::application::interaction::Interaction;
use two_bot_core::{
    ChannelClaim, ChannelModerationStore, HandlerId, InteractionRouter, ModerationAction,
    RouterGates,
};
use two_bot_discord::{
    register_channel_handlers, ActionExecutor, ChannelModerationRuntime, ChannelResponseError,
};

const GUILD: &str = "111111111111111111";
const CHANNEL: &str = "222222222222222222";
const ACTOR: &str = "333333333333333333";
const PERMISSIONS: u64 = (1 << 4) | (1 << 13);

struct Database {
    store: ChannelModerationStore,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("explicit isolated test service required");
        let ci = std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true");
        let host = if url == "postgres://agent_test@agent-testdb:5432/agent_test"
            || url == "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci"
        {
            "agent-testdb"
        } else if ci
            && (url == "postgres://agent_test@127.0.0.1:5432/agent_test"
                || url == "postgres://agent_test:@127.0.0.1:5432/two_bot_test_ci")
        {
            "127.0.0.1"
        } else {
            panic!("non-test database refused")
        };
        assert!(std::env::var_os("PGOPTIONS").is_none());
        let options = PgConnectOptions::new_without_pgpass()
            .host(host)
            .port(5432)
            .username("agent_test")
            .password("")
            .database("agent_test")
            .ssl_mode(PgSslMode::Disable);
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let schema = format!(
            "cm_runtime_{}_{}_{}",
            std::process::id(),
            nonce,
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.options([("search_path", schema.clone())]))
            .await
            .unwrap();
        let store = ChannelModerationStore::from_pool(pool);
        store.migrate().await.unwrap();
        Self {
            store,
            admin,
            schema,
        }
    }
    async fn count(&self, table: &str) -> i64 {
        assert!([
            "moderation_audit",
            "moderation_idempotency",
            "moderation_channel_executions",
            "moderation_lockdowns"
        ]
        .contains(&table));
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(self.store.pool())
            .await
            .unwrap()
    }
    async fn close(self) {
        self.store.pool().close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }
}

fn router(enabled: bool) -> InteractionRouter {
    let mut router = InteractionRouter::new(RouterGates {
        configured_guild: Some(GUILD.parse().unwrap()),
        moderation: enabled,
        voice: false,
        voice_assistant: false,
        scorecard: false,
        automations: false,
        announcements: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    });
    register_channel_handlers(&mut router);
    router
}

fn interaction(id: u64, action: &str, options: Value, permissions: u64) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "444444444444444444", "type": 2,
        "guild_id": GUILD, "channel": {"id": CHANNEL, "type": 0, "permissions": permissions.to_string()},
        "data": {"id": "555555555555555555", "type": 1, "name": action, "options": options},
        "member": {"user": {"id": ACTOR, "username": "test-member", "discriminator": "0", "avatar": null},
                   "roles": [], "flags": 0, "deaf": false, "mute": false, "permissions": permissions.to_string()},
        "token": "synthetic-interaction-token", "version": 1, "attachment_size_limit": 10485760, "locale": "en-US", "guild_locale": "en-US",
        "authorizing_integration_owners": {"0": GUILD}, "entitlements": []
    })).expect("synthetic Twilight interaction")
}

fn options(numeric: Option<(&str, i64)>) -> Value {
    let mut options = vec![json!({"name":"reason", "type":3, "value":"mock audit reason"})];
    if let Some((name, number)) = numeric {
        options.push(json!({"name":name, "type":4, "value":number}));
    }
    json!(options)
}

fn runtime(db: &Database, mock: &MockRest) -> ChannelModerationRuntime {
    ChannelModerationRuntime::new(
        db.store.clone(),
        ActionExecutor::with_proxy("synthetic-test-token".to_owned(), Some(mock.origin())).unwrap(),
    )
}

fn overwrite(allow: &str, deny: &str) -> ScriptedResponse {
    ScriptedResponse::json(
        200,
        json!({"permission_overwrites":[{"id":GUILD,"type":0,"allow":allow,"deny":deny}]}),
    )
}

/// PATCH mutations (slowmode channel PATCH, `@original` response edit) require
/// a validated message/channel id receipt under main's durable send admission;
/// a bare 200 with an empty body is `Unavailable`, not success.
fn patched() -> ScriptedResponse {
    ScriptedResponse::json(200, json!({"id": CHANNEL}))
}

#[tokio::test]
async fn defer_precedes_sql_and_effect_then_edits_original_with_no_mentions() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204).delayed(std::time::Duration::from_millis(300)),
            patched(),
            patched(),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let request = interaction(900, "slowmode", options(Some(("seconds", 0))), PERMISSIONS);
    let worker = tokio::spawn({
        let runtime = runtime.clone();
        let request = request.clone();
        async move { runtime.respond(&router(true), &request).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while mock.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!worker.is_finished());
    assert_eq!(db.count("moderation_idempotency").await, 0);
    assert_eq!(db.count("moderation_audit").await, 0);
    assert_eq!(worker.await.unwrap(), Ok(true));
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "POST");
    assert!(requests[0].path.ends_with("/callback"));
    let defer: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(defer["type"], 5);
    assert_eq!(defer["data"]["flags"], 64);
    assert_eq!(requests[1].path, format!("/api/v10/channels/{CHANNEL}"));
    assert_eq!(requests[2].method, "PATCH");
    assert_eq!(
        requests[2].path,
        "/api/v10/webhooks/444444444444444444/synthetic-interaction-token/messages/@original"
    );
    let edit: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(
        edit["content"],
        "Moderation action completed: slowmode_updated."
    );
    assert_eq!(edit["allowed_mentions"]["parse"], json!([]));
    assert_eq!(db.count("moderation_audit").await, 1);
    assert!(
        runtime
            .execute(&router(true), &request)
            .await
            .unwrap()
            .unwrap()
            .replayed
    );
    assert_eq!(mock.requests().len(), 3);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn rejected_or_ambiguous_defer_never_claims_or_mutates() {
    let db = Database::open().await;
    for response in [
        ScriptedResponse::status(403),
        ScriptedResponse::status(503),
        ScriptedResponse::status(429),
        ScriptedResponse::status(204).delayed(std::time::Duration::from_millis(2200)),
    ] {
        let mock = MockRest::start(vec![response], ScriptedResponse::status(200)).await;
        let runtime = runtime(&db, &mock);
        assert_eq!(
            runtime
                .respond(
                    &router(true),
                    &interaction(901, "lockdown", options(None), PERMISSIONS)
                )
                .await,
            Err(ChannelResponseError::Defer)
        );
        assert_eq!(mock.requests().len(), 1);
        assert_eq!(db.count("moderation_idempotency").await, 0);
        assert_eq!(db.count("moderation_lockdowns").await, 0);
        assert_eq!(db.count("moderation_audit").await, 0);
        mock.shutdown().await;
    }
    db.close().await;
}

#[tokio::test]
async fn failed_result_edit_never_repeats_a_completed_effect() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            patched(),
            ScriptedResponse::status(503),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let request = interaction(902, "slowmode", options(Some(("seconds", 1))), PERMISSIONS);
    assert_eq!(
        runtime.respond(&router(true), &request).await,
        Err(ChannelResponseError::Edit)
    );
    assert!(
        runtime
            .execute(&router(true), &request)
            .await
            .unwrap()
            .unwrap()
            .replayed
    );
    assert_eq!(mock.requests().len(), 3);
    assert_eq!(db.count("moderation_audit").await, 1);
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn persistence_failure_edits_safe_reconciliation_reply_and_keeps_lane() {
    let db = Database::open().await;
    sqlx::query("ALTER TABLE moderation_audit ADD CONSTRAINT reject_success CHECK (outcome <> 'slowmode_updated')").execute(db.store.pool()).await.unwrap();
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204), patched(), patched()],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let request = interaction(903, "slowmode", options(Some(("seconds", 1))), PERMISSIONS);
    assert_eq!(
        runtime.respond(&router(true), &request).await,
        Err(ChannelResponseError::Persistence)
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let edit: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(
        edit["content"],
        "The channel action requires reconciliation; do not repeat it."
    );
    assert_eq!(edit["allowed_mentions"]["parse"], json!([]));
    assert_eq!(db.count("moderation_channel_executions").await, 1);
    assert_eq!(
        runtime
            .execute(&router(true), &request)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "in_progress"
    );
    assert_eq!(mock.requests().len(), 3);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn disabled_command_uses_ephemeral_lifecycle_and_other_slices_are_untouched() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204), patched()],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    assert_eq!(
        runtime
            .respond(
                &router(false),
                &interaction(904, "purge", options(Some(("count", 1))), PERMISSIONS)
            )
            .await,
        Ok(true)
    );
    assert_eq!(mock.requests().len(), 2);
    assert_eq!(db.count("moderation_audit").await, 1);
    assert_eq!(db.count("moderation_idempotency").await, 0);
    assert_eq!(
        runtime
            .respond(
                &router(true),
                &interaction(905, "ban", options(None), PERMISSIONS)
            )
            .await,
        Ok(false)
    );
    assert_eq!(mock.requests().len(), 2);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn shared_router_gates_bounds_and_required_reason_refuse_without_http() {
    let db = Database::open().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(&db, &mock);
    let on = router(true);
    for action in [
        ModerationAction::Purge,
        ModerationAction::Slowmode,
        ModerationAction::Lockdown,
        ModerationAction::Unlock,
    ] {
        assert!(on.handler_for(&HandlerId::Moderation(action)).is_some());
    }
    let mut cases = vec![
        (
            router(false),
            interaction(1, "lockdown", options(None), PERMISSIONS),
        ),
        (
            router(true),
            interaction(2, "purge", options(Some(("count", 1))), 0),
        ),
        (
            router(true),
            interaction(3, "slowmode", options(Some(("seconds", 0))), 1 << 13),
        ),
        (
            router(true),
            interaction(4, "purge", options(Some(("count", 0))), PERMISSIONS),
        ),
        (
            router(true),
            interaction(5, "purge", options(Some(("count", 101))), PERMISSIONS),
        ),
        (
            router(true),
            interaction(
                6,
                "slowmode",
                options(Some(("seconds", 21601))),
                PERMISSIONS,
            ),
        ),
        (
            router(true),
            interaction(7, "slowmode", options(Some(("seconds", -1))), PERMISSIONS),
        ),
        (
            router(true),
            interaction(8, "lockdown", json!([]), PERMISSIONS),
        ),
        (
            router(true),
            interaction(
                9,
                "unlock",
                json!([{"name":"reason","type":3,"value":" "}]),
                PERMISSIONS,
            ),
        ),
    ];
    let mut wrong_guild = interaction(10, "lockdown", options(None), PERMISSIONS);
    wrong_guild.guild_id = Some(twilight_model::id::Id::new(999));
    cases.push((router(true), wrong_guild));
    for (router, request) in &cases {
        assert_eq!(
            runtime
                .execute(router, request)
                .await
                .unwrap()
                .unwrap()
                .outcome,
            "refused"
        );
    }
    assert!(mock.requests().is_empty());
    assert_eq!(db.count("moderation_audit").await, cases.len() as i64);
    assert_eq!(db.count("moderation_idempotency").await, 0);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn purge_and_slowmode_success_audit_and_replay_without_repeating_effects() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(
                200,
                json!([
                    {"id":fresh_message_id(1),"author":{"bot":false}},
                    {"id":fresh_message_id(2),"author":{"bot":false}}
                ]),
            ),
            ScriptedResponse::status(204),
            patched(),
            patched(),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let purge = interaction(20, "purge", options(Some(("count", 100))), PERMISSIONS);
    let result = runtime.execute(&router, &purge).await.unwrap().unwrap();
    assert_eq!(result.outcome, "purged");
    assert!(result.text.contains("(2)"));
    let replay = runtime.execute(&router, &purge).await.unwrap().unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.text, result.text);
    for (id, seconds) in [(21, 0), (22, 21600)] {
        assert_eq!(
            runtime
                .execute(
                    &router,
                    &interaction(
                        id,
                        "slowmode",
                        options(Some(("seconds", seconds))),
                        PERMISSIONS
                    )
                )
                .await
                .unwrap()
                .unwrap()
                .outcome,
            "slowmode_updated"
        );
    }
    let metadata: String =
        sqlx::query_scalar("SELECT metadata_json FROM moderation_audit WHERE request_id = '20'")
            .fetch_one(db.store.pool())
            .await
            .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&metadata).unwrap(),
        json!({"count":100,"affected":2})
    );
    assert_eq!(mock.requests().len(), 4);
    assert_eq!(db.count("moderation_audit").await, 3);
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    mock.shutdown().await;
    db.close().await;
}

/// A quiet channel holds only messages older than 14 days. Discord answers a
/// bulk delete of those with a 400, which used to surface as "Discord refused
/// the channel action". They are deleted one by one instead.
#[tokio::test]
async fn purge_of_messages_older_than_fourteen_days_deletes_them_singly() {
    let db = Database::open().await;
    let (old_a, old_b) = (aged_message_id(1), aged_message_id(2));
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(
                200,
                json!([
                    {"id": old_a, "author": {"bot": false}},
                    {"id": old_b, "author": {"bot": false}}
                ]),
            ),
            ScriptedResponse::status(204),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(400),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let purge = interaction(80, "purge", options(Some(("count", 2))), PERMISSIONS);
    let result = runtime.execute(&router, &purge).await.unwrap().unwrap();
    assert_eq!(result.outcome, "purged");
    assert!(result.text.contains("(2)"), "{}", result.text);
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[1..].iter().all(|r| r.method == "DELETE"));
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn repeated_lockdown_keeps_first_seed_and_unlock_restores_exact_masks() {
    let db = Database::open().await;
    let locked_deny = (8192 | two_bot_core::LOCKDOWN_BITS).to_string();
    let mock = MockRest::start(
        vec![
            overwrite("3072", "8192"),
            ScriptedResponse::status(204),
            overwrite("1024", &locked_deny),
            ScriptedResponse::status(204),
            overwrite("1024", &locked_deny),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    for id in [30, 31] {
        assert_eq!(
            runtime
                .execute(
                    &router,
                    &interaction(id, "lockdown", options(None), PERMISSIONS)
                )
                .await
                .unwrap()
                .unwrap()
                .outcome,
            "locked_down"
        );
        let rec = db.store.get_lockdown(CHANNEL).await.unwrap().unwrap();
        assert_eq!(
            (rec.prior_allow.as_str(), rec.prior_deny.as_str()),
            ("3072", "8192")
        );
    }
    assert_eq!(
        runtime
            .execute(
                &router,
                &interaction(32, "unlock", options(None), PERMISSIONS)
            )
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "unlocked"
    );
    assert!(db.store.get_lockdown(CHANNEL).await.unwrap().is_none());
    let requests = mock.requests();
    let first: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(requests[4].method, "GET", "unlock must read live masks");
    let restored: Value = serde_json::from_slice(&requests[5].body).unwrap();
    assert_eq!(
        (first["allow"].as_str(), first["deny"].as_str()),
        (Some("1024"), Some(locked_deny.as_str()))
    );
    assert_eq!(
        (restored["allow"].as_str(), restored["deny"].as_str()),
        (Some("3072"), Some("8192"))
    );
    assert!(requests
        .iter()
        .filter(|r| r.method == "PUT")
        .all(|r| r.path.ends_with(&format!("/permissions/{GUILD}"))));
    assert_eq!(
        runtime
            .execute(
                &router,
                &interaction(33, "unlock", options(None), PERMISSIONS)
            )
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "refused"
    );
    assert_eq!(
        mock.requests().len(),
        6,
        "untracked manual deny must not be cleared"
    );
    assert_eq!(db.count("moderation_audit").await, 4);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn initially_absent_overwrite_is_deleted_only_after_recorded_lockdown() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, json!({"permission_overwrites":[]})),
            ScriptedResponse::status(204),
            overwrite("0", "2048"),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    runtime
        .execute(
            &router,
            &interaction(40, "lockdown", options(None), PERMISSIONS),
        )
        .await
        .unwrap();
    assert!(
        !db.store
            .get_lockdown(CHANNEL)
            .await
            .unwrap()
            .unwrap()
            .prior_exists
    );
    runtime
        .execute(
            &router,
            &interaction(41, "unlock", options(None), PERMISSIONS),
        )
        .await
        .unwrap();
    let requests = mock.requests();
    assert_eq!(requests[2].method, "GET");
    assert_eq!(requests[3].method, "DELETE");
    assert!(requests[3].path.ends_with(&format!("/permissions/{GUILD}")));
    assert_eq!(db.count("moderation_lockdowns").await, 0);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn unlock_preserves_access_restrictions_added_after_lockdown() {
    for existed in [false, true] {
        let db = Database::open().await;
        let prior = if existed {
            overwrite("3072", "8192")
        } else {
            ScriptedResponse::json(200, json!({"permission_overwrites":[]}))
        };
        let mock = MockRest::start(
            vec![
                prior,
                ScriptedResponse::status(204),
                overwrite("16384", "3072"),
                ScriptedResponse::status(204),
            ],
            ScriptedResponse::status(500),
        )
        .await;
        let runtime = runtime(&db, &mock);
        for (id, verb) in [(200, "lockdown"), (201, "unlock")] {
            assert_eq!(
                runtime
                    .execute(
                        &router(true),
                        &interaction(id, verb, options(None), PERMISSIONS)
                    )
                    .await
                    .unwrap()
                    .unwrap()
                    .outcome,
                if verb == "lockdown" {
                    "locked_down"
                } else {
                    "unlocked"
                }
            );
        }
        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[2].method, "GET");
        assert_eq!(
            requests[3].method, "PUT",
            "new access restrictions must not be deleted"
        );
        let restored: Value = serde_json::from_slice(&requests[3].body).unwrap();
        assert_eq!(restored["allow"], if existed { "18432" } else { "16384" });
        assert_eq!(restored["deny"], "1024", "VIEW_CHANNEL deny survives");
        assert_eq!(db.count("moderation_lockdowns").await, 0);
        mock.shutdown().await;
        db.close().await;
    }
}

#[tokio::test]
async fn unlock_drift_and_read_failure_refuse_without_mutation_or_recovery_loss() {
    for live in [
        overwrite("0", "1024"),
        overwrite("2048", "3072"),
        ScriptedResponse::json(200, json!({"permission_overwrites":[]})),
        ScriptedResponse::json(200, json!({})),
        overwrite("bad", "2048"),
        ScriptedResponse::status(503),
    ] {
        let db = Database::open().await;
        let mock = MockRest::start(
            vec![
                overwrite("3072", "8192"),
                ScriptedResponse::status(204),
                live,
            ],
            ScriptedResponse::status(500),
        )
        .await;
        let runtime = runtime(&db, &mock);
        runtime
            .execute(
                &router(true),
                &interaction(210, "lockdown", options(None), PERMISSIONS),
            )
            .await
            .unwrap();
        let seed = db.store.get_lockdown(CHANNEL).await.unwrap();
        let unlock = interaction(211, "unlock", options(None), PERMISSIONS);
        let reply = runtime
            .execute(&router(true), &unlock)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.outcome, "refused");
        assert!(reply.text.contains("no mutation attempted"));
        assert_eq!(mock.requests().len(), 3);
        assert_eq!(mock.requests()[2].method, "GET");
        assert_eq!(db.store.get_lockdown(CHANNEL).await.unwrap(), seed);
        assert_eq!(db.count("moderation_channel_executions").await, 0);
        assert!(
            runtime
                .execute(&router(true), &unlock)
                .await
                .unwrap()
                .unwrap()
                .replayed
        );
        assert_eq!(mock.requests().len(), 3);
        mock.shutdown().await;
        db.close().await;
    }
}

#[tokio::test]
async fn lockdown_after_an_external_unlock_refreshes_seed_and_fences_old_cleanup() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            overwrite("3072", "8192"),
            ScriptedResponse::status(204),
            overwrite("0", "1024"),
            ScriptedResponse::status(204),
            overwrite("0", "3072"),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    runtime
        .execute(
            &router(true),
            &interaction(220, "lockdown", options(None), PERMISSIONS),
        )
        .await
        .unwrap();
    let old = db.store.get_lockdown(CHANNEL).await.unwrap().unwrap();
    runtime
        .execute(
            &router(true),
            &interaction(221, "lockdown", options(None), PERMISSIONS),
        )
        .await
        .unwrap();
    let new = db.store.get_lockdown(CHANNEL).await.unwrap().unwrap();
    assert_eq!((&new.prior_allow[..], &new.prior_deny[..]), ("0", "1024"));
    assert_ne!(old.recovery_generation, new.recovery_generation);
    assert!(!db
        .store
        .clear_lockdown(CHANNEL, &old.recovery_generation)
        .await
        .unwrap());
    assert_eq!(
        runtime
            .execute(
                &router(true),
                &interaction(222, "unlock", options(None), PERMISSIONS)
            )
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "unlocked"
    );
    let requests = mock.requests();
    let restored: Value = serde_json::from_slice(&requests[5].body).unwrap();
    assert_eq!(
        restored["allow"], "0",
        "stale SEND_MESSAGES allow must not return"
    );
    assert_eq!(restored["deny"], "1024");
    assert_eq!(db.count("moderation_lockdowns").await, 0);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn ambiguous_unlock_retains_recovery_and_both_claims_across_all_keys() {
    for failure in [
        ScriptedResponse::status(503),
        ScriptedResponse::status(204).delayed(std::time::Duration::from_millis(5200)),
    ] {
        let db = Database::open().await;
        let mock = MockRest::start(
            vec![
                overwrite("3072", "8192"),
                ScriptedResponse::status(204),
                overwrite("1024", "10240"),
                failure,
            ],
            ScriptedResponse::status(500),
        )
        .await;
        let runtime = runtime(&db, &mock);
        let router = router(true);
        runtime
            .execute(
                &router,
                &interaction(50, "lockdown", options(None), PERMISSIONS),
            )
            .await
            .unwrap();
        let rec = db.store.get_lockdown(CHANNEL).await.unwrap().unwrap();
        let unlock = interaction(51, "unlock", options(None), PERMISSIONS);
        assert_eq!(
            runtime
                .execute(&router, &unlock)
                .await
                .unwrap()
                .unwrap()
                .outcome,
            "in_progress"
        );
        assert_eq!(
            runtime
                .execute(&router, &unlock)
                .await
                .unwrap()
                .unwrap()
                .outcome,
            "in_progress"
        );
        assert_eq!(
            runtime
                .execute(
                    &router,
                    &interaction(52, "lockdown", options(None), PERMISSIONS)
                )
                .await
                .unwrap()
                .unwrap()
                .outcome,
            "in_progress"
        );
        assert_eq!(
            mock.requests().len(),
            4,
            "no automatic retry or competing-key mutation"
        );
        assert_eq!(db.store.get_lockdown(CHANNEL).await.unwrap(), Some(rec));
        assert_eq!(db.count("moderation_channel_executions").await, 1);
        mock.shutdown().await;
        db.close().await;
    }
}

/// Lock the channel, run a purge whose history read fails, then prove the
/// lane is free: /unlock restores the exact original masks.
async fn assert_unlock_proceeds_after_failed_history_read(history: ScriptedResponse) {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            overwrite("3072", "8192"),
            ScriptedResponse::status(204),
            history,
            overwrite("1024", "10240"),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let outcome = |id, action, numeric| {
        let request = interaction(id, action, options(numeric), PERMISSIONS);
        let runtime = &runtime;
        let router = &router;
        async move {
            runtime
                .execute(router, &request)
                .await
                .unwrap()
                .unwrap()
                .outcome
        }
    };
    assert_eq!(outcome(60, "lockdown", None).await, "locked_down");
    let purge = outcome(61, "purge", Some(("count", 5))).await;
    assert_eq!(purge, "refused", "a failed history read proves no delete");
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    assert_eq!(mock.requests().len(), 3, "no delete after a failed read");
    assert_eq!(outcome(62, "unlock", None).await, "unlocked");
    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[3].method, "GET", "unlock reads the live masks");
    assert_eq!(requests[4].method, "PUT");
    assert!(requests[4].path.contains("/permissions/"));
    let restored: Value = serde_json::from_slice(&requests[4].body).unwrap();
    assert_eq!(
        (restored["allow"].as_str(), restored["deny"].as_str()),
        (Some("3072"), Some("8192")),
        "unlock restores the original send bits"
    );
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    assert!(db.store.get_lockdown(CHANNEL).await.unwrap().is_none());
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn unlock_proceeds_after_purge_history_unavailable() {
    assert_unlock_proceeds_after_failed_history_read(ScriptedResponse::status(503)).await;
}

#[tokio::test]
async fn unlock_proceeds_after_purge_history_rate_limited() {
    assert_unlock_proceeds_after_failed_history_read(ScriptedResponse::rate_limited(0.0, "0"))
        .await;
}

#[tokio::test]
async fn unlock_proceeds_after_purge_history_unreadable() {
    assert_unlock_proceeds_after_failed_history_read(ScriptedResponse::json(
        200,
        json!({"not": "a message list"}),
    ))
    .await;
}

#[tokio::test]
async fn unlock_proceeds_after_purge_history_timeout() {
    assert_unlock_proceeds_after_failed_history_read(
        ScriptedResponse::json(200, json!([])).delayed(std::time::Duration::from_millis(5200)),
    )
    .await;
}

#[tokio::test]
async fn purge_delete_failure_still_retains_the_lane() {
    for failure in [
        ScriptedResponse::status(503),
        ScriptedResponse::status(204).delayed(std::time::Duration::from_millis(5200)),
    ] {
        let db = Database::open().await;
        let mock = MockRest::start(
            vec![
                ScriptedResponse::json(
                    200,
                    json!([
                        {"id":"600000000000000001","author":{"bot":false}},
                        {"id":"600000000000000002","author":{"bot":false}}
                    ]),
                ),
                failure,
            ],
            ScriptedResponse::status(500),
        )
        .await;
        let runtime = runtime(&db, &mock);
        let router = router(true);
        for (id, action, numeric) in [(70, "purge", Some(("count", 5))), (71, "unlock", None)] {
            let request = interaction(id, action, options(numeric), PERMISSIONS);
            assert_eq!(
                runtime
                    .execute(&router, &request)
                    .await
                    .unwrap()
                    .unwrap()
                    .outcome,
                "in_progress",
                "a delete that may have applied keeps the lane"
            );
        }
        assert_eq!(mock.requests().len(), 2, "no retry, no competing mutation");
        assert_eq!(db.count("moderation_channel_executions").await, 1);
        mock.shutdown().await;
        db.close().await;
    }
}

#[tokio::test]
async fn rate_limited_mutation_proves_no_effect_and_frees_the_lane() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            overwrite("3072", "8192"),
            ScriptedResponse::status(204),
            overwrite("1024", "10240"),
            ScriptedResponse::rate_limited(0.0, "0"),
            overwrite("1024", "10240"),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let outcome = |id, action| {
        let request = interaction(id, action, options(None), PERMISSIONS);
        let runtime = &runtime;
        let router = &router;
        async move {
            runtime
                .execute(router, &request)
                .await
                .unwrap()
                .unwrap()
                .outcome
        }
    };
    assert_eq!(outcome(90, "lockdown").await, "locked_down");
    let rec = db.store.get_lockdown(CHANNEL).await.unwrap().unwrap();
    assert_eq!(
        outcome(91, "unlock").await,
        "refused",
        "429 was not applied"
    );
    assert_eq!(
        db.store.get_lockdown(CHANNEL).await.unwrap(),
        Some(rec),
        "the recovery seed survives a refused unlock"
    );
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    assert_eq!(outcome(92, "unlock").await, "unlocked");
    assert!(db.store.get_lockdown(CHANNEL).await.unwrap().is_none());
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn rejected_first_lock_retires_only_its_seed_and_finishes_refusal() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![overwrite("1024", "8192"), ScriptedResponse::status(403)],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let lock = interaction(60, "lockdown", options(None), PERMISSIONS);
    assert_eq!(
        runtime
            .execute(&router, &lock)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "refused"
    );
    assert!(
        runtime
            .execute(&router, &lock)
            .await
            .unwrap()
            .unwrap()
            .replayed
    );
    assert_eq!(db.count("moderation_lockdowns").await, 0);
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    assert_eq!(db.count("moderation_audit").await, 1);
    assert_eq!(mock.requests().len(), 2);
    mock.shutdown().await;
    db.close().await;
}

/// Staff may retry a `/lockdown` or `/unlock` that stopped at the saved
/// permissions: nothing was sent to Discord, so the channel must not stay held.
#[tokio::test]
async fn failed_recovery_storage_leaves_the_channel_free_for_the_next_command() {
    let db = Database::open().await;
    let sql = |statement: &'static str| sqlx::raw_sql(statement).execute(db.store.pool());
    let locked = (1u64 << 11 | 1 << 35 | 1 << 36 | 1 << 38).to_string();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            patched(),
            overwrite("1024", "0"),
            overwrite("1024", "0"),
            ScriptedResponse::status(204),
            overwrite("1024", &locked),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let run = |id, verb| {
        let request = interaction(id, verb, options(None), PERMISSIONS);
        let (runtime, router) = (&runtime, &router);
        async move { runtime.execute(router, &request).await }
    };
    let hide = "ALTER TABLE moderation_lockdowns RENAME TO hidden_lockdowns";
    let show = "ALTER TABLE hidden_lockdowns RENAME TO moderation_lockdowns";

    sql(hide).await.unwrap();
    let first = interaction(61, "lockdown", options(None), PERMISSIONS);
    let unread_lock = runtime.respond(&router, &first).await;
    sql(show).await.unwrap();
    sql("ALTER TABLE moderation_lockdowns ADD CONSTRAINT refuse_seed CHECK (false) NOT VALID")
        .await
        .unwrap();
    let unsaved_lock = run(62, "lockdown").await;
    sql("ALTER TABLE moderation_lockdowns DROP CONSTRAINT refuse_seed")
        .await
        .unwrap();
    assert_eq!(
        run(63, "lockdown").await.unwrap().unwrap().outcome,
        "locked_down"
    );
    sql(hide).await.unwrap();
    let unread_unlock = run(64, "unlock").await;
    sql(show).await.unwrap();
    assert_eq!(
        run(65, "unlock").await.unwrap().unwrap().outcome,
        "unlocked"
    );

    assert_eq!(unread_lock, Err(ChannelResponseError::Persistence));
    let requests = mock.requests();
    let reply: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let text = reply["content"].as_str().unwrap();
    assert!(text.contains("Nothing was changed; try again"), "{text}");
    assert!(unsaved_lock.is_err() && unread_unlock.is_err());
    assert_eq!(db.count("moderation_audit").await, 5);
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    assert_eq!(db.count("moderation_lockdowns").await, 0);
    assert_eq!(requests.len(), 7);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn audit_failure_retries_only_finalization_not_a_successful_discord_effect() {
    let db = Database::open().await;
    sqlx::raw_sql("CREATE SEQUENCE audit_attempts;
        CREATE FUNCTION fail_first_audit() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF nextval('audit_attempts') = 1 THEN RAISE EXCEPTION 'injected audit failure'; END IF; RETURN NEW; END $$;
        CREATE TRIGGER fail_first BEFORE INSERT ON moderation_audit FOR EACH ROW EXECUTE FUNCTION fail_first_audit();")
        .execute(db.store.pool()).await.unwrap();
    let mock = MockRest::start(vec![patched()], ScriptedResponse::status(500)).await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let request = interaction(70, "slowmode", options(Some(("seconds", 10))), PERMISSIONS);
    assert_eq!(
        runtime
            .execute(&router, &request)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "slowmode_updated"
    );
    assert!(
        runtime
            .execute(&router, &request)
            .await
            .unwrap()
            .unwrap()
            .replayed
    );
    assert_eq!(db.count("moderation_audit").await, 1);
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    assert_eq!(mock.requests().len(), 1);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn first_seed_and_durable_lane_exist_before_lock_put_is_accepted() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            overwrite("3072", "8192"),
            ScriptedResponse::status(204).delayed(std::time::Duration::from_millis(400)),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let running = tokio::spawn(async move {
        runtime
            .execute(
                &router(true),
                &interaction(75, "lockdown", options(None), PERMISSIONS),
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while mock.requests().len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(!running.is_finished(), "PUT has not yet been accepted");
    let rec = db.store.get_lockdown(CHANNEL).await.unwrap().unwrap();
    assert_eq!(
        (rec.prior_allow.as_str(), rec.prior_deny.as_str()),
        ("3072", "8192")
    );
    assert_eq!(db.count("moderation_channel_executions").await, 1);
    assert_eq!(
        running.await.unwrap().unwrap().unwrap().outcome,
        "locked_down"
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn exhausted_audit_failure_retains_lane_and_cannot_redo_successful_effect() {
    let db = Database::open().await;
    sqlx::query("ALTER TABLE moderation_audit ADD CONSTRAINT deny_audit CHECK (outcome <> 'slowmode_updated')")
        .execute(db.store.pool()).await.unwrap();
    let mock = MockRest::start(vec![patched()], ScriptedResponse::status(500)).await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let request = interaction(76, "slowmode", options(Some(("seconds", 10))), PERMISSIONS);
    assert!(runtime.execute(&router, &request).await.is_err());
    assert_eq!(
        runtime
            .execute(&router, &request)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "in_progress"
    );
    assert_eq!(
        runtime
            .execute(
                &router,
                &interaction(77, "slowmode", options(Some(("seconds", 0))), PERMISSIONS)
            )
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "in_progress"
    );
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(db.count("moderation_channel_executions").await, 1);
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn stale_tickets_and_action_only_mismatch_never_admit_runtime_effects() {
    use sha2::{Digest, Sha256};
    let db = Database::open().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let request = interaction(80, "slowmode", options(Some(("seconds", 10))), PERMISSIONS);
    let canonical = json!([
        "moderation.slowmode",
        GUILD,
        ACTOR,
        CHANNEL,
        options(Some(("seconds", 10)))
    ])
    .to_string();
    let hash = hex::encode(Sha256::digest(canonical.as_bytes()));
    let ChannelClaim::Claimed { ticket: old } = db
        .store
        .claim(GUILD, "80", "moderation.slowmode", &hash, "now")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(db.store.release(&old).await.unwrap());
    let ChannelClaim::Claimed { ticket: new } = db
        .store
        .claim(GUILD, "80", "moderation.slowmode", &hash, "now")
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!db.store.release(&old).await.unwrap());
    assert!(!db.store.complete(&old, "stale", "{}", "now").await.unwrap());
    assert_eq!(
        runtime
            .execute(&router, &request)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "in_progress"
    );
    assert!(db.store.release(&new).await.unwrap());
    db.store
        .claim(GUILD, "80", "moderation.unlock", &hash, "now")
        .await
        .unwrap();
    assert_eq!(
        runtime
            .execute(&router, &request)
            .await
            .unwrap()
            .unwrap()
            .outcome,
        "refused"
    );
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
    db.close().await;
}

/// Acceptance: a purge Discord cuts short after one successful single
/// delete says so. The member reply and the audit metadata both carry the
/// fixed stop reason next to the count actually deleted, and a replay
/// returns the same reply without repeating any delete.
#[tokio::test]
async fn purge_stopped_early_reports_the_reason_in_the_reply_and_the_audit_row() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(
                200,
                json!([
                    {"id": aged_message_id(1), "author": {"bot": false}},
                    {"id": aged_message_id(2), "author": {"bot": false}},
                    {"id": aged_message_id(3), "author": {"bot": false}}
                ]),
            ),
            ScriptedResponse::status(204),
            ScriptedResponse::status(403),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let purge = interaction(90, "purge", options(Some(("count", 3))), PERMISSIONS);
    let result = runtime.execute(&router, &purge).await.unwrap().unwrap();
    assert_eq!(result.outcome, "purged");
    assert_eq!(
        result.text,
        "Moderation action completed: purged (1, stopped early: refused)."
    );
    let replay = runtime.execute(&router, &purge).await.unwrap().unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.text, result.text);
    let metadata: String =
        sqlx::query_scalar("SELECT metadata_json FROM moderation_audit WHERE request_id = '90'")
            .fetch_one(db.store.pool())
            .await
            .unwrap();
    assert_eq!(
        metadata,
        r#"{"count":3,"affected":1,"stop_reason":"refused"}"#
    );
    assert_eq!(
        mock.requests().len(),
        3,
        "list, one successful delete, the refused delete; the replay sent nothing"
    );
    assert_eq!(db.count("moderation_audit").await, 1);
    assert_eq!(db.count("moderation_channel_executions").await, 0);
    mock.shutdown().await;
    db.close().await;
}

/// Acceptance control: a purge that runs to completion keeps today's reply
/// text and audit metadata byte for byte, with no stop-reason key.
#[tokio::test]
async fn full_purge_reply_and_audit_metadata_are_byte_identical_to_before() {
    let db = Database::open().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(
                200,
                json!([
                    {"id": fresh_message_id(1), "author": {"bot": false}},
                    {"id": fresh_message_id(2), "author": {"bot": false}}
                ]),
            ),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let runtime = runtime(&db, &mock);
    let router = router(true);
    let purge = interaction(91, "purge", options(Some(("count", 2))), PERMISSIONS);
    let result = runtime.execute(&router, &purge).await.unwrap().unwrap();
    assert_eq!(result.outcome, "purged");
    assert_eq!(result.text, "Moderation action completed: purged (2).");
    let metadata: String =
        sqlx::query_scalar("SELECT metadata_json FROM moderation_audit WHERE request_id = '91'")
            .fetch_one(db.store.pool())
            .await
            .unwrap();
    assert_eq!(metadata, r#"{"count":2,"affected":2}"#);
    assert_eq!(mock.requests().len(), 2, "list, then one bulk delete");
    mock.shutdown().await;
    db.close().await;
}
