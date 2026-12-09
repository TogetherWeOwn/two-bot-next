//! Containment runtime acceptance against the mock Discord double. The worker
//! tests are ignored and run only on agent-testdb / the CI service container.

#[path = "containment_tuning_refusal_acceptance_tests.rs"]
mod tuning_refusal_acceptance;

// Protected fail-open acceptance lives in its own file: a dropped
// quarantine outcome must surface as outcome-unknown with a metric. The
// implementation change must not edit the protected file.
#[path = "fail_open_containment_acceptance_tests.rs"]
mod fail_open_containment_acceptance;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use twilight_model::guild::audit_log::AuditLogEventType;
use two_bot_core::backup::guild_config::STAGING_BOT_APPLICATION_ID;
use two_bot_core::containment_store::ContainmentStore;
use two_bot_cutover::parse::date_to_snowflake;
use two_bot_discord::{ActionExecutor, AuditEntryObserver, AuditLogObservation};

use crate::containment_runtime::{self, ContainmentSettings, SettingsSource};
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use crate::gateway::ensure_crypto_provider;

const GUILD: u64 = 22;
const CHANNEL: &str = "12";
const EXECUTOR: u64 = 5001;
const TEST_DATABASE: &str = "postgres://agent_test@agent-testdb:5432/postgres";

/// Real processing time, so occurrence freshness never depends on a constant.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall clock")
        .as_millis() as i64
}

fn fresh_entry_id(offset_ms: i64) -> u64 {
    date_to_snowflake((now_ms() + offset_ms) as u64)
        .parse()
        .expect("snowflakes are numeric")
}

#[derive(Clone, Copy)]
enum Fixture {
    /// The bot may View and Send in the staff channel.
    Open,
    /// The bot may View but not Send.
    #[allow(dead_code)]
    ViewOnly,
}

async fn discord(fixture: Fixture) -> MockRest {
    MockRest::with_responder(move |request: &RestRequest| {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        match (request.method.as_str(), path) {
            ("GET", "/users/@me") => {
                ScriptedResponse::json(200, json!({"id":"999","bot":true,"username":"bot"}))
            }
            ("GET", "/applications/@me") => {
                ScriptedResponse::json(200, json!({"id": STAGING_BOT_APPLICATION_ID}))
            }
            ("GET", "/guilds/22") => {
                ScriptedResponse::json(200, json!({"id":"22","owner_id":"888"}))
            }
            ("GET", "/guilds/22/roles") => {
                let bits = if matches!(fixture, Fixture::ViewOnly) {
                    "1024"
                } else {
                    "3072"
                };
                ScriptedResponse::json(
                    200,
                    json!([
                        {"id":"22","permissions":bits,"position":0,"managed":false},
                        {"id":"77","permissions":"8","position":1,"managed":false},
                        {"id":"88","permissions":"0","position":5,"managed":false},
                    ]),
                )
            }
            ("GET", "/guilds/22/members/999") => {
                ScriptedResponse::json(200, json!({"user":{"id":"999"},"roles":["88"]}))
            }
            ("GET", "/guilds/22/members/5001") => {
                ScriptedResponse::json(200, json!({"user":{"id":"5001"},"roles":["77"]}))
            }
            ("GET", "/channels/12") => ScriptedResponse::json(
                200,
                json!({"id":"12","guild_id":"22","type":0,"permission_overwrites":[]}),
            ),
            ("POST", "/channels/12/messages") => ScriptedResponse::json(201, json!({"id":"99"})),
            ("DELETE", path) if path.starts_with("/guilds/22/members/5001/roles/") => {
                ScriptedResponse::status(204)
            }
            _ => panic!("unexpected mock Discord route: {} {}", request.method, path),
        }
    })
    .await
}

fn executor(mock: &MockRest) -> ActionExecutor {
    ensure_crypto_provider();
    ActionExecutor::with_proxy("containment-test-only-token".into(), Some(mock.origin())).unwrap()
}

struct Scripted(ContainmentSettings);

impl SettingsSource for Scripted {
    async fn current(&mut self) -> ContainmentSettings {
        self.0.clone()
    }
}

fn settings(channel: Option<&str>) -> ContainmentSettings {
    ContainmentSettings {
        window_ms: 60_000,
        max_age_ms: 3_600_000,
        heat_threshold: 5,
        staff_channel: channel.map(str::to_owned),
    }
}

fn entry(entry_id: u64) -> AuditLogObservation {
    AuditLogObservation {
        guild_id: GUILD,
        entry_id,
        action: AuditLogEventType::ChannelDelete,
        executor_id: Some(EXECUTOR),
        target_id: Some(6001),
    }
}

/// Feed `entries` through a started runtime, then drain it deterministically:
/// dropping the only sender lets the worker finish its queue and exit.
async fn run(
    source: impl SettingsSource,
    store: ContainmentStore,
    mock: &MockRest,
    entries: impl IntoIterator<Item = AuditLogObservation>,
    armed: bool,
) {
    run_with(source, store, executor(mock), entries, armed).await;
}

async fn run_with(
    source: impl SettingsSource,
    store: ContainmentStore,
    rest: ActionExecutor,
    entries: impl IntoIterator<Item = AuditLogObservation>,
    armed: bool,
) {
    let (runtime, worker) = containment_runtime::start(
        GUILD,
        source,
        store,
        rest,
        HashSet::new(),
        HashSet::new(),
        armed,
    );
    for observation in entries {
        runtime.observe_audit_entry(observation);
    }
    drop(runtime);
    worker.await.expect("worker ends cleanly");
}

fn posts(mock: &MockRest) -> Vec<RestRequest> {
    mock.requests()
        .into_iter()
        .filter(|request| request.method == "POST")
        .collect()
}

fn posted_contents(mock: &MockRest) -> Vec<String> {
    posts(mock)
        .into_iter()
        .map(|request| {
            let body: Value =
                serde_json::from_slice(&request.body).expect("staff posts carry JSON");
            body.get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

fn schema_name_at(nanos: u128) -> String {
    format!(
        "tog10430_contain_{}_{}_{}",
        std::process::id(),
        NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed),
        nanos
    )
}

struct TestSchema {
    pool: PgPool,
    schema: String,
}

impl TestSchema {
    async fn new() -> Self {
        // PID + counter + nanos: wall-clock nanos can repeat across parallel
        // tests on a coarse clock (run 39175965289 attempt 1: duplicate
        // schema `tog10430_*` -> 23505). The counter keeps same-tick
        // names distinct, the PID separates test binaries, and nanos keeps a
        // leaked schema plus PID reuse from ever repeating a name.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let schema = schema_name_at(nanos);
        let mut admin = PgConnection::connect(TEST_DATABASE)
            .await
            .expect("only agent-testdb, agent_test, empty password");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&mut admin)
            .await
            .unwrap();
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(TEST_DATABASE)
            .await
            .expect("only agent-testdb");
        sqlx::raw_sql(include_str!(
            "../../cutover/migrations/0370_containment_claims.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        Self { pool, schema }
    }

    async fn close(self) {
        self.pool.close().await;
        let mut admin = PgConnection::connect(TEST_DATABASE).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&mut admin)
        .await
        .unwrap();
    }
}

fn deletes(mock: &MockRest) -> Vec<RestRequest> {
    mock.requests()
        .into_iter()
        .filter(|request| request.method == "DELETE")
        .collect()
}

fn other_guild_entry(entry_id: u64) -> AuditLogObservation {
    AuditLogObservation {
        guild_id: GUILD + 77,
        entry_id,
        action: AuditLogEventType::ChannelDelete,
        executor_id: Some(EXECUTOR),
        target_id: Some(6001),
    }
}

/// Only the two verified-identity reads; anything else panics so a test
/// proves no claim, snapshot, removal or post ran past the fence.
async fn discord_identity_only(wrong_app: bool) -> MockRest {
    MockRest::with_responder(move |request: &RestRequest| {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        match (request.method.as_str(), path) {
            ("GET", "/users/@me") => {
                ScriptedResponse::json(200, json!({"id":"999","bot":true,"username":"bot"}))
            }
            ("GET", "/applications/@me") => {
                let id = if wrong_app {
                    "1"
                } else {
                    STAGING_BOT_APPLICATION_ID
                };
                ScriptedResponse::json(200, json!({"id": id}))
            }
            _ => panic!(
                "no REST beyond the identity reads: {} {}",
                request.method, path
            ),
        }
    })
    .await
}

/// Three removable roles in snapshot order; the second DELETE fails with a
/// 500 (uncertain) and the third must never run.
async fn discord_partial() -> MockRest {
    MockRest::with_responder(|request: &RestRequest| {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        match (request.method.as_str(), path) {
            ("GET", "/users/@me") => {
                ScriptedResponse::json(200, json!({"id":"999","bot":true,"username":"bot"}))
            }
            ("GET", "/applications/@me") => {
                ScriptedResponse::json(200, json!({"id": STAGING_BOT_APPLICATION_ID}))
            }
            ("GET", "/guilds/22") => {
                ScriptedResponse::json(200, json!({"id":"22","owner_id":"888"}))
            }
            ("GET", "/guilds/22/roles") => ScriptedResponse::json(
                200,
                json!([
                    {"id":"22","permissions":"3072","position":0,"managed":false},
                    {"id":"77","permissions":"8","position":1,"managed":false},
                    {"id":"79","permissions":"8","position":2,"managed":false},
                    {"id":"80","permissions":"8","position":3,"managed":false},
                    {"id":"88","permissions":"8","position":5,"managed":false},
                ]),
            ),
            ("GET", "/guilds/22/members/999") => {
                ScriptedResponse::json(200, json!({"user":{"id":"999"},"roles":["88"]}))
            }
            ("GET", "/guilds/22/members/5001") => {
                ScriptedResponse::json(200, json!({"user":{"id":"5001"},"roles":["77","79","80"]}))
            }
            ("GET", "/channels/12") => ScriptedResponse::json(
                200,
                json!({"id":"12","guild_id":"22","type":0,"permission_overwrites":[]}),
            ),
            ("POST", "/channels/12/messages") => ScriptedResponse::json(201, json!({"id":"99"})),
            ("DELETE", "/guilds/22/members/5001/roles/77") => ScriptedResponse::status(204),
            ("DELETE", "/guilds/22/members/5001/roles/79") => {
                ScriptedResponse::json(500, json!({"message": "upstream"}))
            }
            ("DELETE", path) if path.starts_with("/guilds/22/members/5001/roles/") => {
                panic!("no third removal after the failure: {path}")
            }
            _ => panic!("unexpected mock Discord route: {} {}", request.method, path),
        }
    })
    .await
}

/// The executor's only dangerous role is managed: the whole plan is refused
/// and no DELETE may run.
async fn discord_managed() -> MockRest {
    MockRest::with_responder(|request: &RestRequest| {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        match (request.method.as_str(), path) {
            ("GET", "/users/@me") => {
                ScriptedResponse::json(200, json!({"id":"999","bot":true,"username":"bot"}))
            }
            ("GET", "/applications/@me") => {
                ScriptedResponse::json(200, json!({"id": STAGING_BOT_APPLICATION_ID}))
            }
            ("GET", "/guilds/22") => {
                ScriptedResponse::json(200, json!({"id":"22","owner_id":"888"}))
            }
            ("GET", "/guilds/22/roles") => ScriptedResponse::json(
                200,
                json!([
                    {"id":"22","permissions":"3072","position":0,"managed":false},
                    {"id":"77","permissions":"8","position":1,"managed":true},
                    {"id":"88","permissions":"8","position":5,"managed":false},
                ]),
            ),
            ("GET", "/guilds/22/members/999") => {
                ScriptedResponse::json(200, json!({"user":{"id":"999"},"roles":["88"]}))
            }
            ("GET", "/guilds/22/members/5001") => {
                ScriptedResponse::json(200, json!({"user":{"id":"5001"},"roles":["77"]}))
            }
            ("GET", "/channels/12") => ScriptedResponse::json(
                200,
                json!({"id":"12","guild_id":"22","type":0,"permission_overwrites":[]}),
            ),
            ("POST", "/channels/12/messages") => ScriptedResponse::json(201, json!({"id":"99"})),
            ("DELETE", path) if path.starts_with("/guilds/22/members/") => {
                panic!("refused plans never DELETE: {path}")
            }
            _ => panic!("unexpected mock Discord route: {} {}", request.method, path),
        }
    })
    .await
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn containment_worker_armed_removes_in_snapshot_order() {
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord(Fixture::Open).await;

    // Two channel deletes reach heat 6 over threshold 5: the armed worker
    // removes role 77 once, in snapshot order, and reports contained.
    run(
        Scripted(settings(Some(CHANNEL))),
        store,
        &mock,
        [entry(fresh_entry_id(0)), entry(fresh_entry_id(1_000))],
        true,
    )
    .await;
    let removed = deletes(&mock);
    assert_eq!(removed.len(), 1, "one DELETE for the dangerous role");
    assert!(
        removed[0]
            .path
            .ends_with("/guilds/22/members/5001/roles/77"),
        "unexpected DELETE path: {}",
        removed[0].path
    );
    let bodies = posted_contents(&mock);
    assert_eq!(bodies.len(), 1, "one contained staff post");
    assert!(bodies[0].contains("contained"), "{bodies:?}");
    assert!(bodies[0].contains("`77`"), "{bodies:?}");
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn containment_worker_armed_partial_failure_is_uncertain_and_blocks() {
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord_partial().await;

    // The second DELETE fails with a 500: the first role stays removed, no
    // third call runs, the outcome is uncertain, and the next entry is
    // blocked (uncertain never releases), so only one staff post exists.
    run(
        Scripted(settings(Some(CHANNEL))),
        store,
        &mock,
        [
            entry(fresh_entry_id(0)),
            entry(fresh_entry_id(1_000)),
            entry(fresh_entry_id(2_000)),
        ],
        true,
    )
    .await;
    let removed = deletes(&mock);
    assert_eq!(removed.len(), 2, "stop after the first failure");
    assert!(
        removed[0].path.ends_with("/members/5001/roles/77"),
        "snapshot order first: {}",
        removed[0].path
    );
    assert!(
        removed[1].path.ends_with("/members/5001/roles/79"),
        "failing removal second: {}",
        removed[1].path
    );
    let bodies = posted_contents(&mock);
    assert_eq!(
        bodies.len(),
        1,
        "uncertain alert once, then cooldown silence"
    );
    assert!(bodies[0].contains("uncertain"), "{bodies:?}");
    assert!(bodies[0].contains("`77`"), "{bodies:?}");
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn containment_worker_armed_managed_role_refuses_without_delete() {
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord_managed().await;

    run(
        Scripted(settings(Some(CHANNEL))),
        store,
        &mock,
        [entry(fresh_entry_id(0)), entry(fresh_entry_id(1_000))],
        true,
    )
    .await;
    assert!(deletes(&mock).is_empty(), "refused plans never DELETE");
    let bodies = posted_contents(&mock);
    assert_eq!(bodies.len(), 1, "one refused staff post");
    assert!(bodies[0].contains("refused"), "{bodies:?}");
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn containment_worker_wrong_application_id_claims_nothing() {
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord_identity_only(true).await;

    run(
        Scripted(settings(Some(CHANNEL))),
        store,
        &mock,
        [entry(fresh_entry_id(0)), entry(fresh_entry_id(1_000))],
        true,
    )
    .await;
    assert!(posts(&mock).is_empty(), "refused identity posts nothing");
    assert!(deletes(&mock).is_empty(), "refused identity never DELETEs");
    for request in mock.requests() {
        assert_eq!(request.method, "GET", "no REST beyond the identity reads");
        assert!(
            request.path == "/api/v10/users/@me" || request.path == "/api/v10/applications/@me",
            "identity read only: {}",
            request.path
        );
    }
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
#[ignore = "requires isolated agent-testdb; never live Discord or DATABASE_URL"]
async fn containment_worker_ignores_other_guild_entries() {
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord_identity_only(false).await;

    run(
        Scripted(settings(Some(CHANNEL))),
        store,
        &mock,
        [
            other_guild_entry(fresh_entry_id(0)),
            other_guild_entry(fresh_entry_id(1_000)),
        ],
        true,
    )
    .await;
    assert!(posts(&mock).is_empty(), "other guilds post nothing");
    assert!(deletes(&mock).is_empty(), "other guilds never DELETE");
    mock.shutdown().await;
    db.close().await;
}
