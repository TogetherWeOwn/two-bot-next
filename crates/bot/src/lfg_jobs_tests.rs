#![cfg(test)]
//! Registration and error-contract tests for the supervised LFG sweep.
//!
//! The protected jobs-seam acceptance suite proves the sweep does real work
//! under `jobs::supervise`; these tests pin the registration fence (the env
//! gates narrowed by boot identity, never widened) and the job's error
//! contract (database failures stay database failures, identity failures
//! stay REST). Same offline doubles as the dispatch tests (mock REST with a
//! lazy refused pool), so only the pilot sweep needs a database server.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::json;
use two_bot_core::automation_quota::QuotaWriteError;
use two_bot_core::lfg::{iso_millis_utc, LfgPost, LfgRole, LfgStatus};
use two_bot_core::{lfg_store, FeatureGates};
use two_bot_discord::executor::ActionExecutor;
use two_bot_discord::lfg_interactions::{LfgError, LfgInteractions, LFG_SWEEP_MAX_EDITS};
use two_bot_testsupport::TestDatabase;

use crate::{
    activation::{fixtures, BootActivation},
    discord_test_common::{MockRest, RestRequest, ScriptedResponse},
    gateway::ensure_crypto_provider,
    jobs::ErrorClass,
    lfg_jobs::{register_fenced, NAME},
    website_jobs::{refused_admission_pool, Context},
};

const GUILD: &str = "2222";
const BOT: u64 = 1111;
const PILOT_CHANNEL: &str = "3333";
const OFFLINE_URL: &str = "postgres://fixture:fixture-password@127.0.0.1:1/fixture?sslmode=disable";

fn gates(announcements: Option<&str>) -> FeatureGates {
    let mut vars = HashMap::new();
    if let Some(value) = announcements {
        vars.insert("TWO_ANNOUNCEMENTS".to_owned(), value.to_owned());
    }
    FeatureGates::from_map(&vars).expect("fixed gate fixtures parse")
}

fn executor(mock: &MockRest) -> ActionExecutor {
    ensure_crypto_provider();
    ActionExecutor::with_proxy("lfg-jobs-test-token".to_owned(), Some(mock.origin()))
        .expect("loopback executor builds")
}

fn offline_pool() -> sqlx::PgPool {
    refused_admission_pool(OFFLINE_URL).expect("lazy refused pool builds")
}

fn wired_context(mock: &MockRest) -> Context {
    Context::for_tests(
        OFFLINE_URL.to_owned(),
        offline_pool(),
        executor(mock),
        GUILD.to_owned(),
    )
}

#[tokio::test]
async fn registration_parks_without_announcements_and_registers_with_them() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!([]))).await;
    let context = Arc::new(wired_context(&mock));
    assert!(register_fenced(gates(None), None, context.clone(), &fixtures::staging()).is_none());
    assert!(register_fenced(
        gates(Some("0")),
        None,
        context.clone(),
        &fixtures::staging()
    )
    .is_none());
    let job = register_fenced(
        gates(Some("1")),
        None,
        context.clone(),
        &fixtures::staging(),
    );
    assert_eq!(job.as_ref().map(|job| job.name), Some(NAME));
    for (_label, activation) in fixtures::refused() {
        let parked = register_fenced(gates(Some("1")), None, context.clone(), &activation);
        assert!(parked.is_none());
    }
    mock.shutdown().await;
}

/// The pilot opens the sweep on the staging and live pairs only, and only with a
/// channel the router accepts. Announcements alone never open it on the live pair.
#[tokio::test]
async fn registration_follows_the_lfg_pilot() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!([]))).await;
    let context = Arc::new(wired_context(&mock));
    let registers = |announcements, channel, activation: &BootActivation| {
        register_fenced(gates(announcements), channel, context.clone(), activation).is_some()
    };
    let mut identities = fixtures::refused();
    identities.push(("staging pair", fixtures::staging()));
    for (label, activation) in &identities {
        let pilot = ["live pair", "staging pair"].contains(label);
        for announcements in [None, Some("1")] {
            assert_eq!(
                registers(announcements, Some(PILOT_CHANNEL), activation),
                pilot,
                "{label}, announcements {announcements:?}"
            );
        }
        for channel in [None, Some(""), Some("0"), Some("general")] {
            assert!(
                !registers(None, channel, activation),
                "{label}, {channel:?}"
            );
        }
    }
    assert!(!registers(Some("1"), None, &fixtures::live()));
    mock.shutdown().await;
}

/// Saves the open post `lfg-<n>`, whose message is `5000 + n`.
async fn save(
    pool: &sqlx::PgPool,
    guild: &str,
    n: u64,
    starts_at: time::OffsetDateTime,
) -> Result<(), QuotaWriteError> {
    let post = LfgPost {
        id: format!("lfg-{n}"),
        guild_id: guild.to_owned(),
        channel_id: PILOT_CHANNEL.to_owned(),
        message_id: Some((5000 + n).to_string()),
        title: format!("Raid {n}"),
        starts_at: iso_millis_utc(starts_at),
        status: LfgStatus::Open,
        created_by: "77".to_owned(),
        created_at: iso_millis_utc(starts_at - time::Duration::hours(1)),
        closed_at: None,
    };
    let role = LfgRole {
        lfg_id: post.id.clone(),
        role_key: "tank".to_owned(),
        label: "Tank".to_owned(),
        slots: 2,
        position: 0,
    };
    lfg_store::put_lfg(pool, &post, &[role], true).await
}

/// 18 games are long over, one started 10 minutes ago and one is tomorrow.
#[tokio::test]
async fn pilot_sweep_closes_started_games_and_frees_the_open_limit() {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("TWO_TEST_DATABASE_URL must name the disposable test bootstrap; never skip");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("isolated migrated disposable DB");
    let pool = db.pool();
    let mock = MockRest::with_responder(|request: &RestRequest| {
        ScriptedResponse::json(
            200,
            if request.path.ends_with("/users/@me") {
                json!({"id": BOT.to_string(), "bot": true})
            } else {
                json!({"id": request.path.rsplit('/').next()})
            },
        )
    })
    .await;
    let activation = fixtures::live();
    let guild = fixtures::LIVE_GUILD.to_string();
    let now = time::OffsetDateTime::now_utc();
    for n in 0..18 {
        let started = now - time::Duration::hours(2);
        save(pool, &guild, n, started).await.unwrap();
    }
    let running = now - time::Duration::minutes(10);
    save(pool, &guild, 18, running).await.unwrap();
    let tomorrow = now + time::Duration::days(1);
    save(pool, &guild, 19, tomorrow).await.unwrap();
    let refused = save(pool, &guild, 20, tomorrow).await.unwrap_err();
    assert!(matches!(refused, QuotaWriteError::Capacity(_)), "{refused}");

    let context = Context::for_tests(url, pool.clone(), executor(&mock), guild.clone());
    let job = register_fenced(
        gates(None),
        Some(PILOT_CHANNEL),
        Arc::new(context),
        &activation,
    )
    .expect("the pilot registers the sweep");
    assert_eq!((job.action)().await, Ok(()));

    let open: Vec<String> =
        sqlx::query_scalar("SELECT id FROM lfg_posts WHERE status = 'open' ORDER BY message_id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(open, ["lfg-18", "lfg-19"]);
    // Tick 1 closes every started post immediately, freeing the open limit,
    // while spreading its message edits across ticks.
    let first_writes = mock
        .requests()
        .iter()
        .filter(|request| request.method != "GET")
        .count();
    assert_eq!(first_writes, LFG_SWEEP_MAX_EDITS);
    save(pool, &guild, 20, tomorrow)
        .await
        .expect("a new group fits again");
    let remaining_ticks = 18_usize.div_ceil(LFG_SWEEP_MAX_EDITS) - 1;
    let mut prev_writes = first_writes;
    for _ in 0..remaining_ticks {
        assert_eq!((job.action)().await, Ok(()));
        let now_writes = mock
            .requests()
            .iter()
            .filter(|request| request.method != "GET")
            .count();
        assert!(now_writes - prev_writes <= LFG_SWEEP_MAX_EDITS);
        prev_writes = now_writes;
    }
    // The bot edits the messages of the closed posts and writes nothing else.
    let mut writes: Vec<String> = mock
        .requests()
        .iter()
        .filter(|request| request.method != "GET")
        .map(|request| format!("{} {}", request.method, request.path))
        .collect();
    writes.sort();
    let expected: Vec<String> = (5000..5018)
        .map(|id| format!("PATCH /api/v10/channels/{PILOT_CHANNEL}/messages/{id}"))
        .collect();
    assert_eq!(writes, expected);
    mock.shutdown().await;
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn action_reports_identity_failures_as_rest_errors() {
    let mock = MockRest::with_responder(|request: &RestRequest| {
        let _ = request;
        ScriptedResponse::json(200, json!({"unusable": true}))
    })
    .await;
    let context = Arc::new(wired_context(&mock));
    let job = register_fenced(gates(Some("1")), None, context, &fixtures::staging())
        .expect("staging registers the sweep");
    assert_eq!((job.action)().await, Err(ErrorClass::Rest));
    mock.shutdown().await;
}

#[tokio::test]
async fn sweep_rejects_unusable_batches_without_touching_the_database() {
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!([]))).await;
    let service = LfgInteractions::new(offline_pool());
    let now = time::OffsetDateTime::now_utc();
    let processed = service
        .sweep_lifecycle(&executor(&mock), GUILD, BOT, now, 0)
        .await;
    assert_eq!(processed.expect("an empty batch is not an error"), 0);
    let refused = service
        .sweep_lifecycle(&executor(&mock), GUILD, 0, now, 3)
        .await;
    assert!(matches!(refused, Err(LfgError::Uncertain)));
    assert!(mock.requests().is_empty());
    mock.shutdown().await;
}
