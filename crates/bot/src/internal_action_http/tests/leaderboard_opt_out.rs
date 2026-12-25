#![cfg(test)]
use super::*;
use two_bot_core::voice_seeding_store::{leaderboard_opted_out, HideSource};

const MEMBER: u64 = 123456789012345678;

fn payload(opted_out: bool) -> Value {
    json!({"action": LEADERBOARD_OPT_OUT_ACTION, "guild_id": staging_guild(), "discord_id": MEMBER.to_string(), "opted_out": opted_out})
}

fn app(db: &TestDatabase, enabled: bool) -> Router {
    let mut vars = config_vars("127.0.0.1:8091");
    vars.insert("GUILD_ID".into(), staging_guild().into());
    if enabled {
        vars.insert("TWO_INTERNAL_ALLOW_LEADERBOARD_OPT_OUT".into(), "1".into());
    }
    let effect = Arc::new(MockEffect::new(MockOutcome::Success));
    let mut receiver = state(db.pool().clone(), effect);
    Arc::get_mut(&mut receiver).unwrap().config =
        InternalActionConfig::from_map(&vars).unwrap().unwrap();
    router(receiver)
}

async fn preference(db: &TestDatabase) -> bool {
    let guild = staging_guild().parse().unwrap();
    leaderboard_opted_out(db.pool(), guild, MEMBER, HideSource::Web)
        .await
        .unwrap()
}

#[tokio::test]
async fn leaderboard_opt_out_replays_first_result_after_opt_in() {
    let Some(db) = database().await else { return };
    let app = app(&db, true);
    let out = payload(true).to_string();
    let opt_in = payload(false).to_string();
    let (status, _, first) = answer(app.clone(), signed(&out, "old", "first-opt-out")).await;
    assert_eq!(status, StatusCode::OK);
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
    // A clear can arrive late, after the member hid again, so a hide stays
    // until the website's next full list leaves the member out.
    assert!(preference(&db).await);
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
    let (status, headers, _) = answer(app, signed(&raw, "new", "retry-write")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("idempotent-replay"));
    assert!(preference(&db).await);
    db.close().await.unwrap();
}

#[tokio::test]
async fn hides_sync_replaces_the_list_retries_safely_and_refuses_bad_scope() {
    let Some(db) = database().await else { return };
    let enabled = app(&db, true);
    let disabled = app(&db, false);
    let now = now_ms() as i64;
    let body = |age_ms: i64, members: Value| {
        json!({"action": LEADERBOARD_HIDES_SYNC_ACTION, "guild_id": staging_guild(),
               "as_of": two_bot_core::format_iso_millis(now - age_ms), "member_ids": members})
    };
    let listed = json!([MEMBER.to_string()]);
    let send = async |app: &Router, body: &Value| {
        answer(app.clone(), signed_read(&body.to_string(), "old")).await
    };

    let mut other_guild = body(9_000, listed.clone());
    other_guild["guild_id"] = json!(MEMBER.to_string());
    let mut bad_time = body(9_000, listed.clone());
    bad_time["as_of"] = json!("2026-12-19T00:00:00.000.extraZ");
    for (app, refused, code) in [
        (
            &disabled,
            body(9_000, listed.clone()),
            ErrorCode::ActionNotAllowed,
        ),
        (&enabled, other_guild, ErrorCode::ActionNotAllowed),
        (&enabled, bad_time, ErrorCode::Malformed),
        (
            &enabled,
            body(9_000, json!([MEMBER.to_string(), "not-an-id"])),
            ErrorCode::Malformed,
        ),
        (&enabled, body(9_000, json!(null)), ErrorCode::Malformed),
    ] {
        let (status, _, answer) = send(app, &refused).await;
        assert_eq!(status.as_u16(), code.status());
        assert_eq!(answer["error"]["code"], code.as_str());
    }
    assert!(!preference(&db).await);

    // A failure after the timestamp moves must roll it back, or the boards
    // would treat a list that never landed as current.
    sqlx::query("ALTER TABLE leaderboard_hides ADD CONSTRAINT reject_web CHECK (source <> 'web')")
        .execute(db.pool())
        .await
        .unwrap();
    let hide = body(5_000, listed.clone());
    let (status, _, _) = send(&enabled, &hide).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let synced: bool =
        sqlx::query_scalar("SELECT web_hides_synced_at IS NOT NULL FROM web_contract_meta")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(!synced);
    sqlx::query("ALTER TABLE leaderboard_hides DROP CONSTRAINT reject_web")
        .execute(db.pool())
        .await
        .unwrap();

    // A retry or a late older list is skipped, never applied, and does not page.
    let superseded = json!({"applied": false, "skipped": "superseded"});
    for (body, result, hidden) in [
        (&hide, json!({"applied": true}), true),
        (&hide, superseded.clone(), true),
        (&body(8_000, json!([])), superseded, true),
        (&body(1_000, json!([])), json!({"applied": true}), false),
    ] {
        let (status, _, answer) = send(&enabled, body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["result"], result);
        assert_eq!(preference(&db).await, hidden);
    }

    // After a purge of this server no list or single hide stores its member IDs.
    sqlx::query("UPDATE web_contract_meta SET purged_guild_ids = ARRAY[$1]")
        .bind(staging_guild())
        .execute(db.pool())
        .await
        .unwrap();
    let purged = json!({"applied": false, "skipped": "guild_purged"});
    for age_ms in [500, 1_000, 9_000] {
        let (status, _, answer) = send(&enabled, &body(age_ms, listed.clone())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["result"], purged);
    }
    let out = payload(true).to_string();
    for _ in 0..2 {
        let (status, _, reply) = answer(enabled.clone(), signed(&out, "old", "purged-hide")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            reply["result"],
            json!({"opted_out": false, "skipped": "guild_purged"})
        );
    }
    assert!(!preference(&db).await);
    let kept: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM internal_idempotency WHERE target_id = $1)
              + (SELECT count(*) FROM internal_action_log WHERE target_id = $1)",
    )
    .bind(MEMBER.to_string())
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(kept, 0, "no claim or audit names the member");
    db.close().await.unwrap();
}
