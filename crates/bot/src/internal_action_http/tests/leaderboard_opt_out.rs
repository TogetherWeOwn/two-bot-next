use super::*;
use two_bot_core::voice_seeding_store::leaderboard_opted_out;

const MEMBER: u64 = 123456789012345678;

fn payload(opted_out: bool) -> Value {
    json!({"action": LEADERBOARD_OPT_OUT_ACTION, "guild_id": staging_guild(), "discord_id": MEMBER.to_string(), "opted_out": opted_out})
}

fn app(db: &TestDatabase, enabled: bool) -> Router {
    let mut vars = config_vars("127.0.0.1:8091");
    vars.insert("GUILD_ID".into(), staging_guild().into());
    vars.insert(
        "TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT".into(),
        u8::from(enabled).to_string(),
    );
    let effect = Arc::new(MockEffect::new(MockOutcome::Success));
    let mut receiver = state(db.pool().clone(), effect);
    Arc::get_mut(&mut receiver).unwrap().config =
        InternalActionConfig::from_map(&vars).unwrap().unwrap();
    router(receiver)
}

async fn preference(db: &TestDatabase) -> bool {
    let guild = staging_guild().parse().unwrap();
    leaderboard_opted_out(db.pool(), guild, MEMBER)
        .await
        .unwrap()
}

#[tokio::test]
async fn leaderboard_opt_out_replays_first_result_after_opt_in() {
    let Some(db) = database().await else { return };
    let app = app(&db, true);
    let out = payload(true).to_string();
    let opt_in = payload(false).to_string();
    let (status, headers, first) = answer(app.clone(), signed(&out, "old", "first-opt-out")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("idempotent-replay"));
    assert_eq!(first["result"], json!({"opted_out": true}));
    assert!(preference(&db).await);
    let (status, _, conflict) = answer(app.clone(), signed(&opt_in, "new", "first-opt-out")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"]["code"], "version_conflict");
    assert!(preference(&db).await);
    let (status, _, saved) = answer(app.clone(), signed(&opt_in, "old", "new-opt-in")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["result"], json!({"opted_out": false}));
    let (status, headers, replay) = answer(app, signed(&out, "new", "first-opt-out")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["idempotent-replay"], "true");
    assert_eq!(replay["result"], first["result"]);
    assert!(!preference(&db).await);
    db.close().await.unwrap();
}

#[tokio::test]
async fn leaderboard_opt_out_refuses_disabled_unscoped_and_malformed_requests() {
    let Some(db) = database().await else { return };
    let raw = payload(true).to_string();
    let enabled = app(&db, true);
    let disabled = app(&db, false);
    let mut forged = signed(&raw, "old", "forged-request");
    *forged.body_mut() = Body::from(payload(false).to_string());
    let invalid = |field: &str, value| {
        let mut body = payload(true);
        body[field] = value;
        signed(&body.to_string(), "old", "invalid-request")
    };
    for (app, request, code) in [
        (
            &disabled,
            signed(&raw, "old", "flag-disabled"),
            ErrorCode::ActionNotAllowed,
        ),
        (&enabled, forged, ErrorCode::Unauthorized),
        (&enabled, signed_read(&raw, "old"), ErrorCode::Malformed),
        (
            &enabled,
            invalid("opted_out", json!("true")),
            ErrorCode::Malformed,
        ),
        (
            &enabled,
            invalid("guild_id", json!(MEMBER.to_string())),
            ErrorCode::ActionNotAllowed,
        ),
    ] {
        let (status, _, body) = answer(app.clone(), request).await;
        assert_eq!(status.as_u16(), code.status());
        assert_eq!(body["error"]["code"], code.as_str());
    }
    assert!(!preference(&db).await);
    db.close().await.unwrap();
}

#[tokio::test]
async fn leaderboard_opt_out_rolls_back_when_receipt_fails() {
    let Some(db) = database().await else { return };
    let app = app(&db, true);
    sqlx::query("ALTER TABLE internal_action_log ADD CONSTRAINT reject_terminal CHECK (phase <> 'terminal')")
        .execute(db.pool()).await.unwrap();
    let raw = payload(true).to_string();
    let (status, _, body) = answer(app.clone(), signed(&raw, "old", "retry-write")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["code"], "internal");
    assert!(!preference(&db).await);
    sqlx::query("ALTER TABLE internal_action_log DROP CONSTRAINT reject_terminal")
        .execute(db.pool())
        .await
        .unwrap();
    let (status, headers, saved) = answer(app, signed(&raw, "new", "retry-write")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("idempotent-replay"));
    assert_eq!(saved["result"], json!({"opted_out": true}));
    assert!(preference(&db).await);
    db.close().await.unwrap();
}
