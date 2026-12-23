#![cfg(test)]
//! F2 boot-registry ownership + F5 mixed RSVP/custom contention, governed.
//!
//! Real shard + real runtimes; loopback REST and the parent's guarded,
//! isolated TestDb only. No live Discord, no production/staging stores.
//!
//! F2: a seeded custom slash row survives the boot replacement on both the
//! fresh READY and the persisted-session RESUMED acceptance path: the
//! actual PUT body and the final registry contain it exactly once, and the
//! boot emits exactly one PUT (READY/RESUMED republishes nothing).
//!
//! A pending registry-resync marker is the one reconnect-time exception: with
//! the marker set, READY/RESUMED republishes the full set once through the
//! same production route and clears the marker.
//!
//! F5: an RSVP lookup holds the shared durable lane briefly while a custom
//! slash command is received. The custom defer retries provably pre-wire
//! Blocked contention inside the receipt-relative budget: exactly one
//! timely callback reaches the wire, one custom effect commits, and one
//! final edit lands, while the RSVP side still executes once.
use super::*;

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use serde_json::{json, Value};
use twilight_model::gateway::event::Event;
use two_bot_core::{
    send_admission::{PgSendAdmission, SendAdmission},
    ClassifierConfig, InteractionRouter, RouterGates,
};
use two_bot_discord::{interactions::InteractionRuntime, ActionExecutor};

use crate::discord_test_common::{MockRest, ScriptedResponse};
use crate::gateway_commands::GatewayCommandConfig;

const EVENT: &str = "1546451670500642999";
/// Retention refuses an ID that is too short for Discord, such as [`GUILD`].
const REMOVED_GUILD: &str = "222222222222222222";

fn vars() -> HashMap<String, String> {
    HashMap::from([
        ("TWO_AUTOMATIONS".into(), "1".into()),
        ("TWO_TEXT_COMMANDS".into(), "1".into()),
    ])
}

fn gates() -> RouterGates {
    gates_for(GUILD)
}

fn gates_for(guild: &str) -> RouterGates {
    RouterGates {
        configured_guild: Some(guild.parse().unwrap()),
        announcements: true,
        scorecard: true,
        automations: true,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

/// Route-aware mock: identity/guild reads, full-registry PUT, interaction
/// callbacks (204) and deferred edits (ID-bearing 200 receipts). The first
/// scheduled-events GET holds the single-flight lane for `hold` to model
/// brief contention (`seen` fires when the hold starts); later reads pass
/// through immediately.
async fn composition_rest(seen: Arc<AtomicBool>, hold: Duration) -> MockRest {
    let held = Arc::new(AtomicBool::new(false));
    MockRest::with_responder(move |request| {
        if request.method == "GET" && request.path.contains("/members/") {
            let user = request.path.rsplit('/').next().unwrap_or("77");
            let user = user.split('?').next().unwrap_or("77");
            return ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}));
        }
        if request.method == "GET" && request.path.contains("scheduled-events") {
            seen.store(true, Ordering::Release);
            if !held.swap(true, Ordering::AcqRel) {
                return ScriptedResponse::json(
                    200,
                    json!({"id":EVENT,"guild_id":GUILD,"status":1}),
                )
                .delayed(hold);
            }
            return ScriptedResponse::json(200, json!({"id":EVENT,"guild_id":GUILD,"status":1}));
        }
        if request.method == "GET" && request.path.ends_with("/applications/@me") {
            return ScriptedResponse::json(200, json!({"id":"1111"}));
        }
        if request.method == "GET" {
            if request.path.contains("/members/") {
                let user = request.path.rsplit('/').next().unwrap_or_default();
                return ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}));
            }
            return ScriptedResponse::json(200, json!({"id":GUILD,"name":"Bootstrap guild"}));
        }
        if request.method == "PUT" {
            return ScriptedResponse::status(200);
        }
        if request.path.ends_with("/callback") {
            return ScriptedResponse::status(204);
        }
        ScriptedResponse::json(200, json!({"id":"99"}))
    })
    .await
}

async fn seed_faq(db: &TestDb) {
    seed_faq_for(GUILD, db).await;
}

async fn seed_faq_for(guild: &str, db: &TestDb) {
    two_bot_core::custom_command_service::put(
        &db.pool,
        true,
        guild,
        "3333",
        &two_bot_core::custom_commands::PutCommandInput {
            name: "faq".into(),
            description: "FAQ".into(),
            template: "Hi {user} {username} in {server} {channel}".into(),
            text_trigger: Some("!faq".into()),
        },
        "seed-faq",
        &two_bot_core::now_iso(),
    )
    .await
    .expect("seed custom command");
}

/// Governed composition under test: the ordered RSVP runtime and the
/// detached command runtime (with initialized custom commands) send through
/// the same durable single-flight lane. One admission row per test token.
async fn spawn_governed_with_commands(
    db: &TestDb,
    url: &str,
    rest: &MockRest,
    token: &str,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
) -> JoinHandle<Result<(), sqlx::Error>> {
    let state = Arc::new(RwLock::new(GatewayState::Armed)).into();
    spawn_governed_for(GUILD, db, url, rest, token, shutdown, state).await
}

async fn spawn_governed_for(
    guild: &str,
    db: &TestDb,
    url: &str,
    rest: &MockRest,
    token: &str,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    state: crate::gateway::ShardState,
) -> JoinHandle<Result<(), sqlx::Error>> {
    ensure_crypto_provider();
    let admission: Arc<dyn SendAdmission> =
        Arc::new(PgSendAdmission::new(db.pool.clone(), token).unwrap());
    let ordered = Arc::new(InteractionRuntime::with_router(
        InteractionRouter::new(gates_for(guild)),
        db.pool.clone(),
        ActionExecutor::with_admission(token.into(), Some(rest.origin()), Arc::clone(&admission))
            .unwrap(),
        0,
        ClassifierConfig::default(),
    ));
    let commands = crate::command_runtime::CommandRuntime::new(
        db.pool.clone(),
        ActionExecutor::with_admission(token.into(), Some(rest.origin()), admission).unwrap(),
        crate::command_runtime::router_with_commands(gates_for(guild)),
        guild.parse().unwrap(),
        true,
    );
    commands
        .initialize_custom_commands(
            GatewayCommandConfig::from_map_for_activation(guild.parse().unwrap(), &vars(), true)
                .unwrap(),
        )
        .await
        .expect("custom-command bootstrap");
    let saved = load_boot_session(&db.store).await.unwrap();
    let shard =
        crate::gateway::build_shard(TOKEN.into(), Intents::empty(), saved.as_ref(), Some(url));
    tokio::spawn(run_shard(
        shard,
        Arc::new(build_pipeline(db.store.milestones().await.unwrap(), None)),
        state,
        db.store.clone(),
        Some(ordered),
        None,
        Some(commands),
        None,
        None,
        async move {
            match shutdown {
                Some(receiver) => crate::server::shutdown_requested(receiver).await,
                None => std::future::pending().await,
            }
        },
    ))
}

fn published_names(body: &[u8]) -> Vec<String> {
    serde_json::from_slice::<Vec<Value>>(body)
        .expect("registry body")
        .iter()
        .map(|command| command["name"].as_str().expect("command name").to_owned())
        .collect()
}

/// The single serialized boot replacement carries the seeded custom row
/// exactly once alongside every constrained builtin, exactly once each.
fn assert_merged_registry(body: &[u8]) {
    let names = published_names(body);
    for name in [
        "faq",
        "rank",
        "leaderboard",
        "attendance",
        "rsvp",
        "rsvp-attendance",
    ] {
        assert_eq!(
            names
                .iter()
                .filter(|published| published.as_str() == name)
                .count(),
            1,
            "boot must publish the merged registry with {name} exactly once"
        );
    }
}

async fn wait_put(rest: &MockRest) -> Vec<crate::discord_test_common::RestRequest> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let puts: Vec<_> = rest
                .requests()
                .into_iter()
                .filter(|request| {
                    request.method == "PUT"
                        && request.path == "/api/v10/applications/1111/guilds/2222/commands"
                })
                .collect();
            if !puts.is_empty() {
                return puts;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("boot registry PUT deadline")
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn boot_registry_keeps_seeded_custom_row_on_fresh_ready() {
    let db = TestDb::new().await;
    seed_faq(&db).await;
    let rest = composition_rest(Arc::new(AtomicBool::new(false)), Duration::ZERO).await;
    let mut gateway = MockGateway::new(false, false).await;
    let runner =
        spawn_governed_with_commands(&db, &gateway.url, &rest, "mock-token-custom-fresh", None)
            .await;
    assert_eq!(gateway.authentication().await["op"], 2);
    wait_sequence(&db.store, 2).await;
    let puts = wait_put(&rest).await;
    assert_eq!(
        puts.len(),
        1,
        "one serialized boot owner; READY republishes nothing"
    );
    assert_merged_registry(&puts[0].body);
    let row = two_bot_core::custom_command_store::get_command(&db.pool, GUILD, "faq")
        .await
        .expect("custom row read")
        .expect("seeded custom row");
    assert!(row.enabled);
    runner.abort();
    let _ = runner.await;
    gateway.task.abort();
    rest.shutdown().await;
    db.close().await;
}

/// Governed command runtime without the shard: the gateway routes reconnects
/// to `dispatch_remaining` exactly when the ordered runtime exists, so driving
/// that entrypoint directly pins the production reconnect path.
async fn resync_commands(
    db: &TestDb,
    rest: &MockRest,
    token: &str,
) -> Arc<crate::command_runtime::CommandRuntime> {
    ensure_crypto_provider();
    let admission: Arc<dyn SendAdmission> =
        Arc::new(PgSendAdmission::new(db.pool.clone(), token).unwrap());
    let commands = crate::command_runtime::CommandRuntime::new(
        db.pool.clone(),
        ActionExecutor::with_admission(token.into(), Some(rest.origin()), admission).unwrap(),
        crate::command_runtime::router_with_commands(gates()),
        GUILD.parse().unwrap(),
        true,
    );
    commands
        .initialize_custom_commands(
            GatewayCommandConfig::from_map_for_activation(2222, &vars(), true).unwrap(),
        )
        .await
        .expect("custom-command bootstrap");
    commands
}

fn registry_puts(rest: &MockRest) -> Vec<crate::discord_test_common::RestRequest> {
    rest.requests()
        .into_iter()
        .filter(|request| {
            request.method == "PUT"
                && [GUILD, REMOVED_GUILD].into_iter().any(|guild| {
                    request.path == format!("/api/v10/applications/1111/guilds/{guild}/commands")
                })
        })
        .collect()
}

async fn wait_put_count(rest: &MockRest, count: usize) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if registry_puts(rest).len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("registry PUT deadline");
}

async fn pending_markers(db: &TestDb) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM automation_command_registry_resync")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// Boot publishes once, then a failed management publish leaves its durable
/// marker (that failure-to-marker half is pinned by the resync acceptance
/// suite; the trigger under test reads only the marker row).
async fn boot_then_pending_marker(
    db: &TestDb,
    rest: &MockRest,
    token: &str,
) -> Arc<crate::command_runtime::CommandRuntime> {
    let commands = resync_commands(db, rest, token).await;
    commands
        .publish_registry_checked(Some(1111))
        .await
        .expect("boot publish");
    assert_eq!(registry_puts(rest).len(), 1, "boot emits exactly one PUT");
    two_bot_core::custom_command_store::mark_registry_resync_pending(
        &db.pool,
        GUILD,
        &two_bot_core::now_iso(),
    )
    .await
    .expect("seed pending marker");
    commands
}

async fn assert_one_retry_then_clear(db: &TestDb, rest: &MockRest) {
    wait_put_count(rest, 2).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let puts = registry_puts(rest);
    assert_eq!(puts.len(), 2, "one reconnect retry, no duplicate");
    assert_merged_registry(&puts[1].body);
    assert_eq!(
        pending_markers(db).await,
        0,
        "confirmed retry clears the marker"
    );
}

#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn resumed_republishes_full_set_when_registry_resync_pending() {
    let db = TestDb::new().await;
    seed_faq(&db).await;
    let rest = composition_rest(Arc::new(AtomicBool::new(false)), Duration::ZERO).await;
    let commands = boot_then_pending_marker(&db, &rest, "mock-token-resync-resumed").await;
    commands.dispatch_remaining(&Event::Resumed);
    assert_one_retry_then_clear(&db, &rest).await;
    rest.shutdown().await;
    db.close().await;
}

/// The bot was removed from its configured server and starts again. Discord refuses
/// everything that the start asks about that server. Only a connection can tell where the
/// bot is, so the start must get that far.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_bot_outside_its_configured_server_still_connects_and_can_return() {
    for (status, code) in [(403, 50001), (404, 10004)] {
        let mut db = TestDb::new().await;
        db.store = GatewaySessionStore::new(db.pool.clone(), REMOVED_GUILD.to_owned(), 0);
        seed_faq_for(REMOVED_GUILD, &db).await;
        let inside = Arc::new(AtomicBool::new(false));
        let answers = Arc::clone(&inside);
        let rest = MockRest::with_responder(move |request| {
            if request.path.ends_with("/applications/@me") {
                ScriptedResponse::json(200, json!({"id":"1111"}))
            } else if !answers.load(Ordering::Acquire) {
                ScriptedResponse::json(status, json!({"code":code,"message":"synthetic"}))
            } else if request.method == "PUT" {
                ScriptedResponse::status(200)
            } else {
                ScriptedResponse::json(200, json!({"id":REMOVED_GUILD,"name":"Bootstrap guild"}))
            }
        })
        .await;
        let mut gateway = super::commands::CommandGateway::start(45000).await;
        let membership = Arc::new(crate::membership::Membership::default());
        let readiness = Arc::new(RwLock::new(GatewayState::Armed));
        let mut state = crate::gateway::ShardState::from(Arc::clone(&readiness));
        state.membership = Some(Arc::clone(&membership));
        let confirmed = || {
            !membership
                .confirmed_absent(&[REMOVED_GUILD.to_owned()])
                .is_empty()
        };

        let token = format!("mock-token-outside-{status}");
        let url = &gateway.url;
        let runner = spawn_governed_for(REMOVED_GUILD, &db, url, &rest, &token, None, state).await;
        assert_eq!(gateway.authentication().await["op"], 2);
        assert!(!confirmed(), "a refusal does not say where the bot is");
        gateway.send(ready(&gateway.url, "outside")).await;
        wait_connected(&readiness).await;
        assert!(confirmed(), "READY names every server the bot is in");

        // One at boot, and one that READY repeats.
        let refused = 2;
        wait_put_count(&rest, refused).await;
        inside.store(true, Ordering::Release);
        let guild = include_str!("../../tests/fixtures/voice_guild.json")
            .replace("\"100\"", &format!("\"{REMOVED_GUILD}\""));
        let guild: Value = serde_json::from_str(&guild).unwrap();
        gateway
            .send(json!({"op":0,"s":2,"t":"GUILD_CREATE","d":guild}))
            .await;
        wait_put_count(&rest, refused + 1).await;
        assert!(!confirmed(), "it is back");
        assert_merged_registry(&registry_puts(&rest)[refused].body);
        wait_sequence(&db.store, 2).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(registry_puts(&rest).len(), refused + 1, "published once");
        assert_eq!(pending_markers(&db).await, 0);
        runner.abort();
        let _ = runner.await;
        gateway.stop().await;
        rest.shutdown().await;
        db.close().await;
    }
}

/// Discord still refuses the publication that READY repeats when the bot comes back. The
/// one for the return has to wait for it, not be dropped.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn a_return_during_a_refused_publication_still_publishes() {
    let db = TestDb::new().await;
    seed_faq(&db).await;
    let inside = Arc::new(AtomicBool::new(false));
    let answers = Arc::clone(&inside);
    let rest = MockRest::with_responder(move |request| {
        if request.path.ends_with("/applications/@me") {
            ScriptedResponse::json(200, json!({"id":"1111"}))
        } else if request.method != "PUT" {
            ScriptedResponse::json(200, json!({"id":GUILD,"name":"Bootstrap guild"}))
        } else if answers.load(Ordering::Acquire) {
            ScriptedResponse::status(200)
        } else {
            ScriptedResponse::json(403, json!({"code":50001,"message":"synthetic"}))
                .delayed(Duration::from_millis(300))
        }
    })
    .await;
    let commands = resync_commands(&db, &rest, "mock-token-return-waits").await;
    commands
        .publish_registry_checked(Some(1111))
        .await
        .expect_err("the bot is out");
    let event = |packet: Value| -> Event {
        twilight_gateway::parse(packet.to_string(), twilight_gateway::EventTypeFlags::all())
            .unwrap()
            .unwrap()
            .into()
    };
    let guild = include_str!("../../tests/fixtures/voice_guild.json")
        .replace("\"100\"", &format!("\"{GUILD}\""));
    let guild: Value = serde_json::from_str(&guild).unwrap();
    let back = event(json!({"op":0,"s":2,"t":"GUILD_CREATE","d":guild}));

    commands.dispatch_remaining(&event(ready("ws://127.0.0.1", "outside")));
    wait_put_count(&rest, 2).await;
    inside.store(true, Ordering::Release);
    commands.dispatch_remaining(&back);
    wait_put_count(&rest, 3).await;
    assert_merged_registry(&registry_puts(&rest)[2].body);
    until_no_marker(&db).await;
    commands.dispatch_remaining(&back);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(registry_puts(&rest).len(), 3, "published once");
    rest.shutdown().await;
    db.close().await;
}

async fn until_no_marker(db: &TestDb) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while pending_markers(db).await != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the publication clears the marker");
}
