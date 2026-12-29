use super::*;
use crate::discord_test_common::{MockRest, ScriptedResponse};
use serde_json::json;
use std::sync::Arc;
use two_bot_discord::ratelimit_guard::{GuardConfig, RateLimitGuard};

const VIEW: u64 = Permissions::VIEW_CHANNEL.bits();
const COMMANDS: u64 = Permissions::USE_SLASH_COMMANDS.bits();

pub(in crate::member_runtime) fn evidence() -> [Value; 5] {
    [
        json!({"id":"22","owner_id":"55","roles":[
            {"id":"22","position":0,"permissions":VIEW.to_string()},
            {"id":"33","position":1,"permissions":(PERM_MODERATE_MEMBERS | COMMANDS).to_string()},
            {"id":"34","position":2,"permissions":"0"}
        ]}),
        json!({"user":{"id":"44"},"roles":["33","34"],"communication_disabled_until":null}),
        json!({"id":"99","bot":true}),
        json!({"user":{"id":"99","bot":true},"roles":[]}),
        json!({"id":"77","guild_id":"22","type":0,"parent_id":"66","permission_overwrites":[]}),
    ]
}

pub(in crate::member_runtime) fn overwrite(id: &str, kind: u8, allow: u64, deny: u64) -> Value {
    json!({"id":id,"type":kind,"allow":allow.to_string(),"deny":deny.to_string()})
}

pub(in crate::member_runtime) fn executor(rest: &MockRest) -> ActionExecutor {
    let guard = Arc::new(RateLimitGuard::new(GuardConfig::default()).unwrap());
    ActionExecutor::with_proxy_and_guard("fixture-only".into(), Some(rest.origin()), guard).unwrap()
}

async fn refresh(
    rest: &MockRest,
    guild: Option<Id<GuildMarker>>,
    target: u64,
    deadline: Instant,
) -> Result<(), Refusal> {
    authorize(
        &executor(rest),
        Id::new(22),
        guild,
        Id::new(77),
        Id::new(44),
        Id::new(target),
        deadline,
    )
    .await
}

pub(in crate::member_runtime) fn assert_reads(rest: &MockRest, batches: &[usize]) {
    assert_scope_reads(rest, batches, 44, 77);
}

pub(in crate::member_runtime) fn assert_scope_reads(
    rest: &MockRest,
    batches: &[usize],
    actor: u64,
    channel: u64,
) {
    let actor_path = format!("/api/v10/guilds/22/members/{actor}");
    let channel_path = format!("/api/v10/channels/{channel}");
    let paths = [
        "/api/v10/guilds/22",
        actor_path.as_str(),
        "/api/v10/users/@me",
        "/api/v10/guilds/22/members/99",
        channel_path.as_str(),
    ];
    let requests = rest.requests();
    assert_eq!(requests.len(), batches.iter().sum::<usize>());
    let paths = batches
        .iter()
        .flat_map(|&count| paths[..count].iter().copied());
    for (request, path) in requests.iter().zip(paths) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, path);
        assert!(request.body.is_empty());
    }
}

async fn check(docs: [Value; 5], expected: Result<(), Refusal>, reads: usize) {
    let responses = Vec::from(docs.map(|doc| ScriptedResponse::json(200, doc)));
    let rest = MockRest::start(responses, ScriptedResponse::status(500)).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    let decision = refresh(&rest, Some(Id::new(22)), 88, deadline).await;
    assert_eq!(decision, expected);
    assert_reads(&rest, &[reads]);
}

#[tokio::test]
async fn channel_read_distinguishes_discord_missing_access() {
    use two_bot_discord::ChannelReadError;

    for (status, code) in [(403, 50001), (403, 50013), (404, 50001), (200, 0)] {
        let response = ScriptedResponse::json(status, json!({"code": code}));
        let rest = MockRest::start(vec![response], ScriptedResponse::status(500)).await;
        let result = executor(&rest)
            .get_channel_json_until(Id::new(77), Instant::now() + Duration::from_secs(5))
            .await;
        match (status, code) {
            (403, 50001) => assert!(matches!(result, Err(ChannelReadError::MissingAccess))),
            (403, _) => assert!(matches!(result, Err(ChannelReadError::Discord(_)))),
            (404, _) => assert!(matches!(result, Ok(None))),
            _ => assert!(matches!(result, Ok(Some(_)))),
        }
        assert_eq!(rest.requests()[0].path, "/api/v10/channels/77");
    }
}

#[tokio::test]
async fn admits_current_staff_with_discord_overwrite_precedence() {
    let mut docs = evidence();
    docs[4]["permission_overwrites"] = json!([
        overwrite("22", 0, 0, VIEW | COMMANDS),
        overwrite("33", 0, 0, VIEW),
        overwrite("34", 0, VIEW, 0),
        overwrite("44", 1, COMMANDS, 0),
        overwrite("99", 1, VIEW, 0),
    ]);
    check(docs.clone(), Ok(()), 5).await;
    docs[4]["permission_overwrites"][3] = overwrite("44", 1, COMMANDS, VIEW);
    check(docs.clone(), Err(Refusal::Denied), 5).await;
    docs[0]["owner_id"] = json!("44");
    docs[1]["roles"] = json!([]);
    check(docs.clone(), Ok(()), 5).await;
    docs[0]["owner_id"] = json!("55");
    docs[0]["roles"][1]["permissions"] = json!("8");
    docs[1]["roles"] = json!(["33"]);
    check(docs, Ok(()), 5).await;
}

#[tokio::test]
async fn wrong_scope_and_expired_budget_never_fetch_and_failed_reads_never_retry() {
    let rest = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let now = Instant::now();
    let later = now + Duration::from_secs(5);
    for (guild, target) in [(None, 88), (Some(Id::new(23)), 88), (Some(Id::new(22)), 44)] {
        assert_eq!(
            refresh(&rest, guild, target, later).await,
            Err(Refusal::Denied)
        );
    }
    assert_eq!(
        refresh(&rest, Some(Id::new(22)), 88, now).await,
        Err(Refusal::Unavailable)
    );
    assert_reads(&rest, &[]);
    for status in [403, 404, 429, 503] {
        let rest = MockRest::start(vec![], ScriptedResponse::status(status)).await;
        // Each status models a separate interaction. An expired deadline would skip
        // the first request and never exercise the no-retry path.
        let deadline = Instant::now() + Duration::from_secs(5);
        let decision = refresh(&rest, Some(Id::new(22)), 88, deadline).await;
        assert_eq!(decision, Err(Refusal::Unavailable));
        assert_reads(&rest, &[1]);
    }
}
