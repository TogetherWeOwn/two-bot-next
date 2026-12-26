//! Containment runtime acceptance against the mock Discord double. The worker
//! tests run only on agent-testdb / the CI service container.

#[path = "containment_tuning_refusal_acceptance_tests.rs"]
mod tuning_refusal_acceptance;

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
async fn containment_worker_armed_removes_in_snapshot_order() {
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord(Fixture::Open).await;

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
async fn containment_worker_armed_partial_failure_is_uncertain_and_blocks() {
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord_partial().await;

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

enum DeliveryEntry {
    Recorded(AuditLogObservation),
    Unrecorded {
        observation: AuditLogObservation,
        executor_on_record: bool,
    },
}

fn entry_id_at(at_ms: i64) -> u64 {
    date_to_snowflake(at_ms as u64)
        .parse()
        .expect("snowflakes are numeric")
}

fn ban_entry(entry_id: u64, executor_id: u64, target_id: u64) -> AuditLogObservation {
    AuditLogObservation {
        guild_id: GUILD,
        entry_id,
        action: AuditLogEventType::MemberBanAdd,
        executor_id: Some(executor_id),
        target_id: Some(target_id),
    }
}

async fn run_mixed(
    source: impl containment_runtime::CheckedSettingsSource,
    store: ContainmentStore,
    mock: &MockRest,
    entries: impl IntoIterator<Item = DeliveryEntry>,
    armed: bool,
) {
    let (runtime, worker) = containment_runtime::start(
        GUILD,
        source,
        store,
        executor(mock),
        HashSet::new(),
        HashSet::new(),
        armed,
    );
    for item in entries {
        match item {
            DeliveryEntry::Recorded(observation) => runtime.observe_audit_entry(observation),
            DeliveryEntry::Unrecorded {
                observation,
                executor_on_record,
            } => runtime.observe_unrecorded_audit_entry(observation, executor_on_record),
        }
    }
    drop(runtime);
    worker.await.expect("worker ends cleanly");
}

#[tokio::test]
async fn containment_worker_counts_late_unrecorded_bans_after_newer_entry() {
    const OTHER_MODERATOR: u64 = EXECUTOR + 1;
    let base = now_ms();
    let burst: Vec<AuditLogObservation> = (0_u32..6)
        .map(|i| {
            ban_entry(
                entry_id_at(base - 90_000 + i64::from(i) * 400),
                EXECUTOR,
                6100 + u64::from(i),
            )
        })
        .collect();
    let newer = ban_entry(entry_id_at(base - 20_000), OTHER_MODERATOR, 6200);
    let unrecorded = |observation: &AuditLogObservation| DeliveryEntry::Unrecorded {
        observation: observation.clone(),
        executor_on_record: false,
    };
    let cases = [
        (
            "chronological control",
            burst
                .iter()
                .map(unrecorded)
                .chain(std::iter::once(DeliveryEntry::Recorded(newer.clone())))
                .collect::<Vec<_>>(),
        ),
        (
            "interrupted by newer recorded ban",
            burst[..3]
                .iter()
                .map(unrecorded)
                .chain(std::iter::once(DeliveryEntry::Recorded(newer.clone())))
                .chain(burst[3..].iter().map(unrecorded))
                .collect::<Vec<_>>(),
        ),
        (
            "interrupted by newer unrecorded ban",
            burst[..3]
                .iter()
                .map(unrecorded)
                .chain(std::iter::once(unrecorded(&newer)))
                .chain(burst[3..].iter().map(unrecorded))
                .collect::<Vec<_>>(),
        ),
    ];
    let policy_settings = ContainmentSettings {
        window_ms: 60_000,
        max_age_ms: 120_000,
        heat_threshold: 6,
        staff_channel: Some(CHANNEL.to_owned()),
    };
    for (label, entries) in cases {
        let db = TestSchema::new().await;
        let store = ContainmentStore::from_pool(db.pool.clone());
        let mock = discord(Fixture::Open).await;
        run_mixed(
            Scripted(policy_settings.clone()),
            store,
            &mock,
            entries,
            true,
        )
        .await;
        let removed = deletes(&mock);
        assert_eq!(removed.len(), 1, "{label}: one DELETE for dangerous role");
        assert!(
            removed[0]
                .path
                .ends_with("/guilds/22/members/5001/roles/77"),
            "{label}: unexpected DELETE path: {}",
            removed[0].path
        );
        let bodies = posted_contents(&mock);
        assert_eq!(bodies.len(), 1, "{label}: one contained staff post");
        assert!(bodies[0].contains("contained"), "{label}: {bodies:?}");
        assert!(bodies[0].contains("heat 6/6"), "{label}: {bodies:?}");
        assert!(
            bodies[0].contains("Executor: `unknown`"),
            "{label}: {bodies:?}"
        );
        let stored_for_bot: i64 =
            sqlx::query_scalar("SELECT count(*) FROM containment_events WHERE executor_id = $1")
                .bind(EXECUTOR.to_string())
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(stored_for_bot, 0, "{label}: unrecorded bot not stored");
        mock.shutdown().await;
        db.close().await;
    }
}

#[tokio::test]
async fn containment_worker_excludes_retained_unrecorded_bans_outside_window() {
    let base = now_ms();
    let older_half = (0_u32..3).map(|i| DeliveryEntry::Unrecorded {
        observation: ban_entry(
            entry_id_at(base - 110_000 + i64::from(i) * 400),
            EXECUTOR,
            6300 + u64::from(i),
        ),
        executor_on_record: false,
    });
    let newer_half = (0_u32..3).map(|i| DeliveryEntry::Unrecorded {
        observation: ban_entry(
            entry_id_at(base - 40_000 + i64::from(i) * 400),
            EXECUTOR,
            6310 + u64::from(i),
        ),
        executor_on_record: false,
    });
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord(Fixture::Open).await;
    run_mixed(
        Scripted(ContainmentSettings {
            window_ms: 60_000,
            max_age_ms: 120_000,
            heat_threshold: 5,
            staff_channel: Some(CHANNEL.to_owned()),
        }),
        store,
        &mock,
        older_half.chain(newer_half),
        true,
    )
    .await;
    assert!(
        deletes(&mock).is_empty(),
        "bans 70s apart must not count in a 60s window"
    );
    assert!(
        posts(&mock).is_empty(),
        "bans outside window must not alert"
    );
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn containment_worker_counts_late_recorded_bans_with_retained_unrecorded_bans() {
    const OTHER_MODERATOR: u64 = EXECUTOR + 1;
    let base = now_ms();
    let first_three = (0_u32..3).map(|i| DeliveryEntry::Unrecorded {
        observation: ban_entry(
            entry_id_at(base - 90_000 + i64::from(i) * 400),
            EXECUTOR,
            6400 + u64::from(i),
        ),
        executor_on_record: true,
    });
    let newer =
        DeliveryEntry::Recorded(ban_entry(entry_id_at(base - 20_000), OTHER_MODERATOR, 6410));
    let last_three = (3_u32..6).map(|i| {
        DeliveryEntry::Recorded(ban_entry(
            entry_id_at(base - 90_000 + i64::from(i) * 400),
            EXECUTOR,
            6400 + u64::from(i),
        ))
    });
    let db = TestSchema::new().await;
    let store = ContainmentStore::from_pool(db.pool.clone());
    let mock = discord(Fixture::Open).await;
    run_mixed(
        Scripted(ContainmentSettings {
            window_ms: 60_000,
            max_age_ms: 120_000,
            heat_threshold: 6,
            staff_channel: Some(CHANNEL.to_owned()),
        }),
        store,
        &mock,
        first_three.chain(std::iter::once(newer)).chain(last_three),
        true,
    )
    .await;
    let removed = deletes(&mock);
    assert_eq!(removed.len(), 1, "mixed late burst removes dangerous role");
    let bodies = posted_contents(&mock);
    assert_eq!(bodies.len(), 1, "one contained staff post");
    assert!(bodies[0].contains("contained"), "{bodies:?}");
    assert!(bodies[0].contains("heat 6/6"), "{bodies:?}");
    assert!(
        bodies[0].contains(&format!("Executor: `{EXECUTOR}`")),
        "{bodies:?}"
    );
    let stored_for_bot: i64 =
        sqlx::query_scalar("SELECT count(*) FROM containment_events WHERE executor_id = $1")
            .bind(EXECUTOR.to_string())
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored_for_bot, 3, "only the three recorded bans are stored");
    mock.shutdown().await;
    db.close().await;
}

#[tokio::test]
async fn containment_worker_late_ban_only_quarantines_an_unhandled_burst() {
    struct DelayedDelivery {
        delivered: usize,
        schedule: Vec<(usize, i64)>,
        window_ms: i64,
    }

    impl containment_runtime::CheckedSettingsSource for DelayedDelivery {
        fn test_now_ms(&self) -> Option<i64> {
            self.schedule
                .iter()
                .find(|(through, _)| self.delivered <= *through)
                .map(|&(_, time)| time)
        }

        async fn try_current(
            &mut self,
        ) -> Result<ContainmentSettings, containment_runtime::ContainmentTuningRefusal> {
            self.delivered += 1;
            Ok(ContainmentSettings {
                window_ms: self.window_ms,
                max_age_ms: 120_000,
                ..settings(Some(CHANNEL))
            })
        }
    }

    for (prompt, delayed, mixed, expected) in [
        (vec![0, 1, 2, 3], vec![4], false, 1),
        (vec![0, 1, 2, 3, 4], vec![5], false, 1),
        (vec![0, 1, 2, 3, 4], vec![5], true, 1),
        ((0..10).collect(), vec![], false, 1),
        ((0..9).collect(), vec![9], false, 1),
        ((0..9).collect(), vec![9], true, 1),
        (vec![0, 1, 2, 3, 4], vec![61, 62, 63, 64], true, 1),
        (vec![0, 1, 2, 3, 4], vec![61, 62, 63, 64, 65], false, 2),
        (vec![0, 1, 2, 3, 4], vec![65, 64, 63, 62, 61], false, 2),
        (vec![0, 1, 2, 3, 4], vec![62, 63, 64, 65, 61], false, 2),
        (vec![0, 1, 2, 3, 4], vec![62, 63, 64, 65, 61], true, 2),
        (vec![2, 3, 4, 5, 0, 61], vec![62, 63, 64, 65], false, 2),
        (vec![2, 3, 4, 5, 61, 0], vec![62, 63, 64, 65], false, 2),
        (vec![2, 3, 4, 5, 0, 61], vec![62, 63, 64, 65], true, 2),
        (vec![2, 3, 4, 5, 61, 0], vec![62, 63, 64, 65], true, 2),
    ] {
        let db = TestSchema::new().await;
        let mock = discord(Fixture::Open).await;
        let base = now_ms() - 1_000;
        let ban = |offset, executor| {
            let observation = ban_entry(entry_id_at(base + offset), executor, 6100 + offset as u64);
            if mixed && offset % 2 == 0 {
                DeliveryEntry::Recorded(observation)
            } else {
                DeliveryEntry::Unrecorded {
                    observation,
                    executor_on_record: false,
                }
            }
        };
        let delay_after = if delayed.is_empty() {
            prompt.len()
        } else {
            prompt.len() + 1
        };
        let entries = prompt
            .iter()
            .map(|&i| ban(i, EXECUTOR))
            .chain([ban(70, EXECUTOR + 1)])
            .chain(delayed.iter().map(|&offset| ban(offset, EXECUTOR)));
        run_mixed(
            DelayedDelivery {
                delivered: 0,
                schedule: vec![(delay_after, base + 1_000), (usize::MAX, base + 1_062)],
                window_ms: 60,
            },
            ContainmentStore::from_pool(db.pool.clone()),
            &mock,
            entries,
            true,
        )
        .await;
        let counts = (posts(&mock).len(), deletes(&mock).len());
        mock.shutdown().await;
        db.close().await;
        assert_eq!(
            counts,
            (expected, expected),
            "{prompt:?} prompt bans then {delayed:?}, mixed={mixed}, role 77 restored"
        );
    }

    for (first, second, window_ms, initial, later) in [
        (
            5_000,
            70_000,
            60_000,
            0,
            [4_500, 20_000, 21_000, 22_000, 23_000, 24_000],
        ),
        (
            5_000,
            70_000,
            60_000,
            0,
            [20_000, 21_000, 22_000, 23_000, 24_000, 4_500],
        ),
        (
            40_000,
            71_000,
            30_000,
            0,
            [5_000, 26_500, 27_500, 28_500, 29_500, 30_500],
        ),
        (
            40_000,
            71_000,
            30_000,
            1,
            [26_500, 27_500, 28_500, 29_500, 30_500, 0],
        ),
    ] {
        let db = TestSchema::new().await;
        let mock = discord(Fixture::Open).await;
        let base = now_ms() - second;
        let ban = |offset, executor| DeliveryEntry::Unrecorded {
            observation: ban_entry(entry_id_at(base + offset), executor, 6100 + offset as u64),
            executor_on_record: false,
        };
        let entries = (initial..initial + 5)
            .map(|i| ban(i * 1_000, EXECUTOR))
            .chain([ban(second, EXECUTOR + 1)])
            .chain(later.into_iter().map(|at| ban(at, EXECUTOR)));
        run_mixed(
            DelayedDelivery {
                delivered: 0,
                schedule: vec![(5, base + first), (usize::MAX, base + second)],
                window_ms,
            },
            ContainmentStore::from_pool(db.pool.clone()),
            &mock,
            entries,
            true,
        )
        .await;
        let counts = (posts(&mock).len(), deletes(&mock).len());
        mock.shutdown().await;
        db.close().await;
        assert_eq!(counts, (2, 2), "later {later:?}, role 77 restored");
    }

    for latest in [41_000, 40_500, 40_499, 40_000] {
        for (initial, later) in [
            (0, [5_000, 16_500, 17_500, 18_500, 19_500, 20_500]),
            (1, [16_500, 17_500, 18_500, 19_500, 20_500, 0]),
        ] {
            let db = TestSchema::new().await;
            let mock = discord(Fixture::Open).await;
            let base = now_ms() - 84_000;
            let ban = |offset, executor| DeliveryEntry::Unrecorded {
                observation: ban_entry(entry_id_at(base + offset), executor, 6100 + offset as u64),
                executor_on_record: false,
            };
            let entries = (0..5)
                .map(|i| ban(latest + i * 100, EXECUTOR))
                .chain([ban(63_000, EXECUTOR + 1)])
                .chain((initial..initial + 5).map(|i| ban(i * 1_000, EXECUTOR)))
                .chain([ban(84_000, EXECUTOR + 1)])
                .chain(later.into_iter().map(|at| ban(at, EXECUTOR)));
            run_mixed(
                DelayedDelivery {
                    delivered: 0,
                    schedule: vec![(5, base + 42_000), (11, base + 63_000), (18, base + 84_000)],
                    window_ms: 20_000,
                },
                ContainmentStore::from_pool(db.pool.clone()),
                &mock,
                entries,
                true,
            )
            .await;
            let counts = (posts(&mock).len(), deletes(&mock).len());
            mock.shutdown().await;
            db.close().await;
            assert_eq!(
                counts,
                (3, 3),
                "latest={latest}, later {later:?}, role 77 restored"
            );
        }
    }
}
