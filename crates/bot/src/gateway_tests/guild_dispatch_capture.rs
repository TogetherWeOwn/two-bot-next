//! Real websocket acceptance for the guild dispatch collectors: a malformed
//! frame only holds the resume cursor when the typed parser or the gateway
//! header refuses it (docs/event-store.md#malformed-frames-and-the-resume-cursor).
use super::*;
use crate::gateway::{DispatchCapture, ShardState};

fn dispatch(sequence: u64, kind: &str, data: Value) -> Value {
    json!({"op":0,"s":sequence,"t":kind,"d":data})
}

/// A valid collector-only frame (Twilight does not type it). It names no
/// member: the isolated schema lacks `public.privacy_opt_outs` for attributed writes.
fn status_update(sequence: u64) -> Value {
    let data = json!({"guild_id":GUILD,"id":"4"});
    dispatch(sequence, "VOICE_CHANNEL_STATUS_UPDATE", data)
}

/// Runs the gateway with every collector on. The mock gateway sends READY at
/// sequence 1 and a member leave at 2, then the scripted dispatches.
async fn spawn_capturing(db: &TestDb, url: &str) -> JoinHandle<Result<(), sqlx::Error>> {
    ensure_crypto_provider();
    let saved = load_boot_session(&db.store).await.expect("boot session");
    let shard = transport::test_shard(saved.as_ref(), url, None).expect("loopback transport");
    let milestones = db.store.milestones().await.expect("milestones");
    let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
    state.guild_dispatch_capture = DispatchCapture::all(GUILD.parse().unwrap());
    tokio::spawn(run_shard(
        shard,
        Arc::new(build_pipeline(milestones, None)),
        state,
        db.store.clone(),
        None,
        None,
        None,
        None,
        None,
        std::future::pending(),
    ))
}

async fn stored(db: &TestDb) -> Vec<String> {
    sqlx::query_scalar("SELECT event_type FROM event_store ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

/// Waits for the saved cursor to reach `sequence`, naming the cursor and the
/// runner outcome when it does not.
async fn reaches(db: &TestDb, runner: &mut JoinHandle<Result<(), sqlx::Error>>, sequence: u64) {
    let saved = || async { db.store.load().await.unwrap().map(|saved| saved.sequence) };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while saved().await != Some(sequence) {
        if runner.is_finished() {
            let result = runner.await;
            panic!("runner stopped at {:?}: {result:?}", saved().await);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cursor stuck at {:?}",
            saved().await
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn malformed_collector_frames_are_dropped_without_holding_the_cursor() {
    let db = TestDb::new().await;
    let guild = json!({"guild_id": GUILD});
    // Collector-only kinds Twilight never types, a typed kind the projection
    // reads more strictly than Twilight, and the batched activity kinds all
    // skip the capture row; none of them stops the runner.
    let mut mock = MockGateway::scripted_with_dispatches(
        false,
        false,
        None,
        false,
        vec![
            dispatch(3, "VOICE_CHANNEL_EFFECT_SEND", json!({})),
            dispatch(4, "AUTO_MODERATION_ACTION_EXECUTION", guild),
            dispatch(5, "CHANNEL_PINS_UPDATE", json!({"channel_id":"4"})),
            dispatch(6, "MESSAGE_POLL_VOTE_ADD", json!({})),
            status_update(7),
        ],
    )
    .await;
    let mut runner = spawn_capturing(&db, &mock.url).await;
    assert_eq!(mock.authentication().await["op"], 2);
    reaches(&db, &mut runner, 7).await;
    assert!(
        !runner.is_finished(),
        "a dropped frame never stops the runner"
    );
    assert_eq!(stored(&db).await, ["VOICE_CHANNEL_STATUS_UPDATE"]);
    runner.abort();
    let _ = runner.await;
    mock.task.abort();
    db.close().await;
}

#[tokio::test]
async fn malformed_typed_dispatch_holds_the_cursor_and_stops_the_runner() {
    let db = TestDb::new().await;
    // Twilight types WEBHOOKS_UPDATE and refuses this payload, so the frame
    // fails the runner before any capture or checkpoint write.
    let bad = dispatch(
        4,
        "WEBHOOKS_UPDATE",
        json!({"guild_id":GUILD,"channel_id":true}),
    );
    let mut mock = MockGateway::scripted_with_dispatches(
        false,
        false,
        None,
        false,
        vec![status_update(3), bad, status_update(5)],
    )
    .await;
    let runner = spawn_capturing(&db, &mock.url).await;
    assert_eq!(mock.authentication().await["op"], 2);
    let error = tokio::time::timeout(Duration::from_secs(15), runner)
        .await
        .expect("a parse failure stops the runner")
        .unwrap()
        .unwrap_err();
    // The worker records the parse failure; the supervisor may report it as a
    // stopped worker. Either way the cursor below proves where it stopped.
    let error = error.to_string();
    assert!(
        error.contains("gateway dispatch parse failed") || error.contains("dispatch worker failed"),
        "{error}"
    );
    assert_eq!(db.store.load().await.unwrap().unwrap().sequence, 3);
    assert_eq!(stored(&db).await, ["VOICE_CHANNEL_STATUS_UPDATE"]);
    mock.task.abort();
    db.close().await;
}

/// The Worker suite proves its config builder passes each case's `env` to the
/// container unchanged. Here a child process boots the gate from that `env`.
#[test]
fn poll_capture_gate_follows_the_deployment_config() {
    const CHILD: &str = "POLL_CAPTURE_CONFIG_CHILD";
    const NAME: &str =
        "gateway_tests::guild_dispatch_capture::poll_capture_gate_follows_the_deployment_config";
    if let Ok(polls) = std::env::var(CHILD) {
        let config = two_bot_core::Config::from_env().expect("synthetic config parses");
        let mut state = ShardState::from(Arc::new(RwLock::new(GatewayState::Armed)));
        if let Ok((_, _, guild)) = crate::gateway_prerequisites(&config) {
            state.guild_dispatch_capture = DispatchCapture::from_env(guild);
        }
        let expected = if polls == "true" {
            Intents::GUILD_MESSAGE_POLLS
        } else {
            Intents::empty()
        };
        assert_eq!(state.intents(Intents::empty()), expected);
        return;
    }

    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../wrangler/test/fixtures/event-store-polls.json"
    ))
    .expect("poll config fixture");
    for on in [false, true] {
        assert!(cases.iter().any(|case| case["polls"] == on), "polls {on}");
    }
    for case in &cases {
        let env = case["env"].as_object().expect("case env");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture"])
            .env_clear()
            .env(CHILD, case["polls"].to_string())
            .envs(
                env.iter()
                    .map(|(name, value)| (name, value.as_str().unwrap())),
            )
            .output()
            .expect("run the isolated config probe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{}: {stdout}{stderr}",
            case["name"]
        );
    }
}
