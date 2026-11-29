#![cfg(test)]
use super::*;

const MEMBER: &str = "111111111111111111";
const VERIFIED: &str = "222222222222222222";
const SUPPORTER: &str = "444444444444444444";
const FLAG: &str = "TWO_INTERNAL_SUPPORTER_ROLE_SYNC";

#[tokio::test]
async fn supporter_role_sync_authorizes_and_converges_with_private_audit() {
    let Some(db) = database().await else { return };
    let ok = |body| ScriptedEvent {
        status: StatusCode::OK,
        body,
    };
    let changed = || ScriptedEvent {
        status: StatusCode::NO_CONTENT,
        body: Value::Null,
    };
    let api = MockEventApi::start_scripted(vec![
        ok(json!({"roles":[]})),
        ok(json!({"roles":[VERIFIED]})),
        ok(json!({"id":SUPPORTER,"managed":false,"permissions":"8"})),
        ok(json!({"roles":[VERIFIED]})),
        ok(json!({"id":SUPPORTER,"managed":false,"permissions":"0"})),
        changed(),
        ok(json!({"roles":[VERIFIED,SUPPORTER]})),
        ok(json!({"roles":[SUPPORTER]})),
        changed(),
        ok(json!({"roles":[VERIFIED]})),
    ])
    .await;
    let mut vars = config_vars("127.0.0.1:8091");
    vars.insert("GUILD_ID".into(), staging_guild().into());
    let app = |vars: &HashMap<String, String>| {
        let mut receiver = state(
            db.pool().clone(),
            Arc::new(MockEffect::new(MockOutcome::Success)),
        );
        let state = Arc::get_mut(&mut receiver).unwrap();
        state.config = InternalActionConfig::from_map(vars).unwrap().unwrap();
        state.member = Arc::new(
            ActionExecutor::with_proxy("fixture-token".into(), Some(api.origin.clone())).unwrap(),
        );
        router(receiver)
    };
    let disabled = app(&vars);
    vars.insert(
        FLAG.into(),
        format!("website-staging:{VERIFIED}:{VERIFIED}"),
    );
    assert!(InternalActionConfig::from_map(&vars).is_err());
    vars.insert(
        FLAG.into(),
        format!("website-staging:{VERIFIED}:{SUPPORTER}"),
    );
    vars.insert(
        "TWO_INTERNAL_CALLERS".into(),
        "old:other-service,new:website-staging".into(),
    );
    let enabled = app(&vars);
    let payload = |key, present| json!({"action":SUPPORTER_ROLE_SYNC_ACTION,"guild_id":staging_guild(),"discord_id":MEMBER,"intent_id":key,"present":present});
    let request = |key, present| signed(&payload(key, present).to_string(), "new", key);
    let intent = "test-intent";
    let wire = payload(intent, true).to_string();
    let mut forged = request(intent, true);
    *forged.body_mut() = Body::from(payload(intent, false).to_string());
    let with_field = |field: &str, id| {
        let mut body = payload(intent, true);
        body[field] = json!(id);
        signed(&body.to_string(), "new", intent)
    };
    let forbidden = "action_not_allowed";
    for (app, request, code) in [
        (&disabled, request(intent, true), forbidden),
        (&enabled, forged, "unauthorized"),
        (&enabled, signed(&wire, "old", intent), forbidden),
        (&enabled, signed(&wire, "new", "other-intent"), "malformed"),
        (&enabled, with_field("guild_id", MEMBER), forbidden),
        (&enabled, with_field("role_id", VERIFIED), "malformed"),
    ] {
        let (_, _, body) = answer(app.clone(), request).await;
        assert_eq!(body["error"]["code"], code);
    }
    assert_eq!(api.count(), 0);
    for (key, present, field, value, calls) in [
        ("unverified", true, "code", "action_not_allowed", 1),
        ("unsafe-role", true, "code", "discord_rejected", 3),
        ("grant-role", true, "outcome", "changed", 6),
        ("already-held", true, "outcome", "unchanged", 7),
        ("revoke-role", false, "outcome", "changed", 9),
        ("already-absent", false, "outcome", "unchanged", 10),
    ] {
        let (_, _, body) = answer(enabled.clone(), request(key, present)).await;
        assert_eq!(
            body[if field == "code" { "error" } else { "result" }][field],
            value
        );
        assert_eq!(api.count(), calls);
    }
    let (_, headers, body) = answer(enabled, request("grant-role", true)).await;
    assert_eq!(headers["idempotent-replay"], "true");
    assert_eq!(body["result"]["outcome"], "changed");
    assert_eq!(api.count(), 10);
    let path = format!(
        "/api/v10/guilds/{}/members/{MEMBER}/roles/{SUPPORTER}",
        staging_guild()
    );
    {
        let calls = api.requests.lock().unwrap();
        assert_eq!(calls[5], json!({"method":"PUT","path":path,"body":null}));
        assert_eq!(calls[8], json!({"method":"DELETE","path":path,"body":null}));
    }
    let audit: (i64, i64) = sqlx::query_as("SELECT count(*), count(target_id) FROM internal_action_log WHERE action = 'supporter_role.sync'")
        .fetch_one(db.pool()).await.unwrap();
    assert_eq!(audit, (12, 0));
    db.close().await.unwrap();
}
