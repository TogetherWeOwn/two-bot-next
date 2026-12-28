//! A worker can claim an onboarding choice as soon as its job is committed, before the
//! writer has registered the reply token (#3695). Real writer, worker, queue and storage.

use super::*;
use crate::discord_test_common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::json;
use two_bot_core::onboarding::{EVENT_GAME_ROLES_SELECTED, GAME_PICKS, GAME_SELECT_ID};
use two_bot_testsupport::TestDatabase;

const DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);
const POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// A server that shows every channel to the member and allows every role change.
fn answer(request: &RestRequest) -> ScriptedResponse {
    let path = request.path.strip_prefix("/api/v10").expect("API path");
    let body = match (request.method.as_str(), path) {
        ("PUT", _) => return ScriptedResponse::status(204),
        ("PATCH", _) => json!({"id":"98"}),
        ("GET", "/guilds/22") => json!({"id":"22","owner_id":"888"}),
        ("GET", "/guilds/22/roles") => json!([
            {"id":"22","permissions":"1051648"},
            {"id":GAME_PICKS[0].role_id,"permissions":"0"}
        ]),
        ("GET", "/guilds/22/members/44") => json!({"user":{"id":"44"},"roles":[]}),
        ("GET", path) if path.starts_with("/channels/") => {
            let id = path.strip_prefix("/channels/");
            json!({"id":id,"guild_id":"22","type":0,"permission_overwrites":[]})
        }
        _ => panic!("unexpected request: {} {path}", request.method),
    };
    ScriptedResponse::json(200, body)
}

fn choice() -> Event {
    let interaction = serde_json::from_value(json!({
        "application_id":"111","authorizing_integration_owners":{"0":"22"},
        "id":"333","token":"mock-callback","type":3,"version":1,"guild_id":"22",
        "attachment_size_limit":10485760,
        "member":{"user":{"id":"44","username":"member","discriminator":"0"},
            "roles":[],"deaf":false,"mute":false,"flags":0},
        "data":{"custom_id":GAME_SELECT_ID,"component_type":3,"values":[GAME_PICKS[0].key]}
    }))
    .expect("choice");
    Event::InteractionCreate(Box::new(
        twilight_model::gateway::payload::incoming::InteractionCreate(interaction),
    ))
}

/// Wait until `query` finds a row.
async fn found<T>(pool: &sqlx::PgPool, query: &'static str) -> T
where
    T: Send + Unpin + for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow>,
{
    loop {
        if let Some(row) = sqlx::query_as(query)
            .fetch_optional(pool)
            .await
            .expect("poll the fixture")
        {
            return row;
        }
        tokio::time::sleep(POLL).await;
    }
}

const SETTLED: &str = "SELECT state, attempts FROM gateway_onboarding_jobs
    WHERE state NOT IN ('pending', 'running')";

#[tokio::test]
async fn a_choice_claimed_before_its_reply_token_is_registered_is_answered_once() {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert!(
            std::env::var("GITHUB_ACTIONS").is_err(),
            "CI must supply the guarded test database"
        );
        eprintln!("SKIP early onboarding claim: TWO_TEST_DATABASE_URL is not set");
        return;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create migrated agent-testdb fixture");
    let mock = MockRest::with_responder(answer).await;
    ensure_crypto_provider();
    let settings = [
        ("DISCORD_GUILD_ID", "22"),
        ("TWO_ONBOARDING_MODE", "legacy"),
        ("TWO_ONBOARDING_DRY_RUN", "0"),
        ("DISCORD_LANDING_CHANNEL_IDS", "12"),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()));
    let executor =
        two_bot_discord::ActionExecutor::with_proxy("mock-token".into(), Some(mock.origin()))
            .expect("loopback-only executor");
    let runtime = Arc::new(
        crate::onboarding::OnboardingRuntime::new(
            db.pool().clone(),
            executor,
            &HashMap::from(settings),
            22,
            999,
        )
        .expect("onboarding runtime"),
    );
    let store = GatewaySessionStore::new(db.pool().clone(), "22".into(), 0);
    let live = LiveInteractions::default();
    let signal = Arc::new(tokio::sync::Notify::new());

    let (_open, opening_confirmed) = tokio::sync::watch::channel(true);
    let worker = tokio::spawn(onboarding_queue(
        Arc::clone(&runtime),
        store.clone(),
        Arc::new(RwLock::new(GatewayState::Connected)),
        Arc::default(),
        Arc::default(),
        Arc::clone(&live),
        OnboardingQueueSignals {
            signal: Arc::clone(&signal),
            generation_wake: Arc::default(),
            drain_began: DrainBegan::default(),
            drain_wake: Arc::default(),
            opening_confirmed,
        },
    ));

    tokio::time::timeout(DEADLINE, async {
        // The writer has begun its commit once it waits for this lock.
        let mut stall = db.pool().begin().await.expect("begin");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('gateway:22:0', 0))")
            .execute(&mut *stall)
            .await
            .expect("stall the commit");
        // A slow commit takes the state lock again before registration.
        // In the bot, the worker shares this lock.
        let writer_state = Arc::new(RwLock::new(GatewayState::Connected));
        let writer = {
            let (handle, state) = (tokio::runtime::Handle::current(), writer_state.clone());
            let (live, signal) = (Arc::clone(&live), Arc::clone(&signal));
            let (acknowledged, ticket) = tokio::sync::oneshot::channel();
            acknowledged.send(true).expect("Discord took the defer");
            tokio::task::spawn_blocking(move || {
                apply_dispatch(
                    &handle,
                    &state,
                    &AtomicU64::new(0),
                    &Default::default(),
                    &build_pipeline(vec![], None),
                    &store,
                    None,
                    None,
                    None,
                    Some(runtime),
                    live,
                    signal,
                    Some(Box::new(ReceivedDispatch::new(choice()))),
                    None,
                    None,
                    None,
                    GatewaySession {
                        session_id: "fixture-session".into(),
                        sequence: 1,
                        resume_url: "wss://gateway.discord.gg".into(),
                        updated_at_ms: 1_790_780_400_000,
                    },
                    CHECKPOINT_IO_MAX,
                    0,
                    Some(ticket),
                    None,
                    None,
                    None,
                )
            })
        };
        let _: (i32,) = found(
            db.pool(),
            "SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .await;
        while *writer_state.read().await != GatewayState::Armed {
            tokio::time::sleep(POLL).await;
        }
        let held = writer_state.read().await;
        stall.rollback().await.expect("let the commit through");
        let _: (i64,) = found(db.pool(), "SELECT id FROM gateway_onboarding_jobs").await;

        // An earlier job wakes the worker, which claims the choice.
        signal.notify_one();
        let _: (i64,) = found(
            db.pool(),
            "SELECT id FROM gateway_onboarding_jobs WHERE state <> 'pending'",
        )
        .await;
        // Long enough to look for the token.
        let early: Result<(String, i32), _> = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            found(db.pool(), SETTLED),
        )
        .await;
        drop(held);
        writer.await.expect("writer").expect("the choice is saved");

        let settled: (String, i32) = found(db.pool(), SETTLED).await;
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE event_type = $1")
            .bind(EVENT_GAME_ROLES_SELECTED)
            .fetch_one(db.pool())
            .await
            .expect("count selections");
        let sent = |method: &str| {
            let requests = mock.requests();
            requests.iter().filter(|it| it.method == method).count()
        };
        let cached = live.lock().await.entries.len();
        assert_eq!(
            (settled, sent("PATCH"), sent("PUT"), events, cached),
            (("completed".into(), 1), 1, 1, 1, 0),
            "(job, answers, role changes, selections, tokens left in the cache)"
        );
        assert!(
            early.is_err(),
            "nothing settles the choice without its token"
        );
    })
    .await
    .expect("early claim deadline");
    assert!(!worker.is_finished());
    worker.abort();
    mock.shutdown().await;
    db.close().await.expect("drop database");
}
