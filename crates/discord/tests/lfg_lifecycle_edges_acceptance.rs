//! Protected acceptance extension: the Builder must not edit this file.
//! Test Author-owned lifecycle edge cases; preserve the original corpus verbatim.
//! Real disposable Postgres and real service/HTTP executor; Discord alone is doubled.
#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use std::sync::Arc;
use time::{Duration, OffsetDateTime};
use two_bot_core::{
    lfg::{self, LfgPost, LfgSignup, LfgStatus},
    lfg_store as store,
};
use two_bot_discord::{
    interactions::InteractionRuntime,
    lfg_interactions::{LfgError, LfgInteractions},
    ActionExecutor,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "2222";
const CHANNEL: &str = "4444";
const BOT: u64 = 1111;
const OWNER: &str = "3333";
const OLD: &str = "2000-01-01T00:00:00.000Z";
const FUTURE: &str = "2199-01-01T00:00:00.000Z";

trait MissingLifecycleSweep {
    async fn sweep_lifecycle(
        &self,
        executor: &ActionExecutor,
        guild_id: &str,
        bot_user_id: u64,
        now: OffsetDateTime,
        limit: usize,
    ) -> Result<usize, LfgError>;
}
impl MissingLifecycleSweep for LfgInteractions {
    async fn sweep_lifecycle(
        &self,
        _executor: &ActionExecutor,
        _guild_id: &str,
        _bot_user_id: u64,
        _now: OffsetDateTime,
        _limit: usize,
    ) -> Result<usize, LfgError> {
        Ok(0)
    }
}

fn clock() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(4_102_444_800).expect("2100-01-01 UTC")
}

fn post(id: &str, starts_at: &str, message: Option<&str>, created_at: &str) -> LfgPost {
    LfgPost {
        id: id.into(),
        guild_id: GUILD.into(),
        channel_id: CHANNEL.into(),
        message_id: message.map(str::to_owned),
        title: "Offline raid".into(),
        starts_at: starts_at.into(),
        status: LfgStatus::Open,
        created_by: OWNER.into(),
        created_at: created_at.into(),
        closed_at: None,
    }
}

fn ok_rest(request: &RestRequest) -> ScriptedResponse {
    if request.method == "GET" {
        ScriptedResponse::json(200, json!([]))
    } else {
        ScriptedResponse::json(200, json!({"id": "9000"}))
    }
}

struct Fixture {
    db: TestDatabase,
    service: Arc<LfgInteractions>,
    executor: ActionExecutor,
    rest: MockRest,
}
impl Fixture {
    async fn new(
        responder: impl Fn(&RestRequest) -> ScriptedResponse + Send + Sync + 'static,
    ) -> Self {
        let url =
            std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("create migrated disposable fixture");
        let rest = MockRest::with_responder(responder).await;
        let executor =
            ActionExecutor::with_proxy("offline-lfg-edge-test-token".into(), Some(rest.origin()))
                .expect("loopback executor");
        let service = Arc::new(LfgInteractions::new(db.pool().clone()));
        Self {
            db,
            service,
            executor,
            rest,
        }
    }

    async fn seed(&self, row: &LfgPost) {
        let roles = lfg::spec_roles(
            &row.id,
            &lfg::parse_role_spec("tank:Tank:1").expect("roles"),
        );
        store::put_lfg(self.db.pool(), row, &roles, true)
            .await
            .expect("seed LFG");
    }

    async fn saved(&self, id: &str) -> LfgPost {
        store::get_lfg(self.db.pool(), GUILD, id)
            .await
            .expect("read LFG")
            .expect("retained row")
    }

    /// Three sweeps whose reads do not say whether the message is there. An empty or
    /// broken history is also what a bot without permission gets. The next one counts.
    async fn unclear_sweeps(&self, id: &str) {
        for hour in 0..3 {
            let at = clock() + Duration::hours(hour);
            assert_eq!(self.sweep(BOT, at, 20).await.expect("unclear sweep"), 1);
            assert_eq!(self.saved(id).await.status, LfgStatus::Open);
            sqlx::raw_sql(
                "UPDATE automation_audit_log SET created_at = created_at - interval '1 hour'",
            )
            .execute(self.db.pool())
            .await
            .expect("the last read was long ago");
        }
    }

    async fn sweep(&self, bot: u64, now: OffsetDateTime, limit: usize) -> Result<usize, LfgError> {
        let _baseline_entrypoint = <LfgInteractions as MissingLifecycleSweep>::sweep_lifecycle;
        self.service
            .sweep_lifecycle(&self.executor, GUILD, bot, now, limit)
            .await
    }

    async fn finish(self) -> Vec<RestRequest> {
        let requests = self.rest.requests();
        self.rest.shutdown().await;
        drop(self.service);
        drop(self.executor);
        self.db.close().await.expect("fixture teardown");
        requests
    }
}

#[tokio::test]
async fn an_expired_recovered_orphan_is_edited_closed_instead_of_reposted() {
    let nonce = lfg::lfg_nonce("lfg-expired-recovered");
    let f = Fixture::new(move |r| {
        if r.method == "GET" {
            ScriptedResponse::json(
                200,
                json!([{
                    "id": "6001", "channel_id": CHANNEL,
                    "author": {"id": "1111", "bot": true}, "nonce": nonce,
                }]),
            )
        } else {
            ok_rest(r)
        }
    })
    .await;
    f.seed(&post("lfg-expired-recovered", OLD, None, OLD)).await;
    let count = f.sweep(BOT, clock(), 20).await;
    let saved = f.saved("lfg-expired-recovered").await;
    let requests = f.finish().await;
    assert_eq!(count.expect("recover expired orphan"), 1);
    assert_eq!(saved.message_id.as_deref(), Some("6001"));
    assert_eq!(saved.status, LfgStatus::Closed);
    let edits: Vec<_> = requests.iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(edits.len(), 1);
    assert!(edits[0].path.ends_with("/messages/6001"));
    let payload: Value = serde_json::from_slice(&edits[0].body).expect("edit JSON");
    assert_eq!(payload["components"], json!([]));
    assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
    assert!(payload["content"]
        .as_str()
        .expect("content")
        .to_lowercase()
        .contains("closed"));
    assert!(!requests.iter().any(|r| r.method == "POST"));
}

#[tokio::test]
async fn zero_bot_identity_refuses_without_database_or_discord_mutation() {
    let f = Fixture::new(ok_rest).await;
    let row = post("lfg-zero-bot", OLD, None, OLD);
    f.seed(&row).await;
    let result = f.sweep(0, clock(), 20).await;
    let saved = f.saved(&row.id).await;
    let requests = f.finish().await;
    assert!(
        result.is_err(),
        "no authoritative bot identity must fail closed"
    );
    assert_eq!(saved, row);
    assert!(requests.is_empty());
}

#[test]
fn the_close_identifier_survives_a_full_roster_at_the_message_limit() {
    let row = post("lfg-full-roster", FUTURE, Some("5001"), OLD);
    let roles = lfg::spec_roles(
        &row.id,
        &lfg::parse_role_spec("squad:Squad:99").expect("roles"),
    );
    let signups: Vec<_> = (0..99)
        .map(|n| LfgSignup {
            lfg_id: row.id.clone(),
            user_id: (10_000_000_000_000_000_000_u64 + n).to_string(),
            role_key: "squad".into(),
            joined_at: OLD.into(),
        })
        .collect();
    let content = lfg::lfg_content(&row, &roles, &signups);
    assert!(content.chars().count() <= 2000, "Discord message bound");
    assert!(
        content.contains(&row.id),
        "roster truncation must not strand the close identifier"
    );
}

#[tokio::test]
async fn runtime_create_replay_of_a_swept_orphan_replies_without_reposting_or_mutating() {
    let f = Fixture::new(|request| {
        if request.path.starts_with("/api/v10/interactions/") {
            ScriptedResponse::status(204)
        } else {
            ok_rest(request)
        }
    })
    .await;
    f.seed(&post("lfg-48002", FUTURE, None, OLD)).await;
    f.unclear_sweeps("lfg-48002").await;
    let swept = f.sweep(BOT, clock() + Duration::hours(3), 20).await;
    let before = f.saved("lfg-48002").await;
    let roles_before = store::list_lfg_roles(f.db.pool(), &before.id)
        .await
        .expect("roles before");
    let signups_before = store::list_lfg_signups(f.db.pool(), &before.id)
        .await
        .expect("signups before");
    let request_count = f.rest.requests().len();
    let runtime = replay_runtime(&f);
    let replay = runtime.handle(&create_replay(48002)).await;
    let after = f.saved("lfg-48002").await;
    let roles_after = store::list_lfg_roles(f.db.pool(), &before.id)
        .await
        .expect("roles after");
    let signups_after = store::list_lfg_signups(f.db.pool(), &before.id)
        .await
        .expect("signups after");
    drop(runtime);
    let requests = f.finish().await;

    assert_eq!(swept.expect("close orphan"), 1);
    assert_eq!(before.status, LfgStatus::Closed);
    assert_eq!(before.message_id, None, "history proved nonce absent");
    assert!(
        matches!(replay, Ok(true)),
        "Create replay must succeed, not fail receipt validation: {replay:?}"
    );
    assert_eq!(after, before, "terminal post must remain byte-identical");
    assert_eq!(roles_after, roles_before);
    assert_eq!(signups_after, signups_before);
    let replay_requests = &requests[request_count..];
    assert!(
        !replay_requests
            .iter()
            .any(|r| { r.method == "POST" && r.path.starts_with("/api/v10/channels/") }),
        "terminal Create replay must never repost"
    );
    assert_eq!(
        replay_requests
            .iter()
            .filter(|r| { r.method == "POST" && r.path.starts_with("/api/v10/interactions/") })
            .count(),
        1,
        "acknowledge the replay once"
    );
    let replies: Vec<_> = replay_requests
        .iter()
        .filter(|r| r.method == "PATCH" && r.path.starts_with("/api/v10/webhooks/"))
        .collect();
    assert_eq!(
        replies.len(),
        1,
        "finish the deferred interaction successfully"
    );
    let reply: Value = serde_json::from_slice(&replies[0].body).expect("reply JSON");
    let content = reply["content"].as_str().expect("reply content");
    assert!(!content.is_empty(), "a successful replay must have a reply");
    assert!(!content.contains("invalid mutation receipt"), "{content}");
}

fn replay_runtime(f: &Fixture) -> InteractionRuntime {
    InteractionRuntime::new(
        two_bot_core::RouterGates {
            configured_guild: Some(2222),
            announcements: true,
            scorecard: false,
            automations: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: false,
            onboarding_picker: false,
            session_picker: false,
        },
        f.db.pool().clone(),
        f.executor.clone(),
        BOT,
        two_bot_core::ClassifierConfig::default(),
    )
}

fn create_replay(id: u64) -> twilight_model::application::interaction::Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": BOT.to_string(), "type": 2,
        "guild_id": GUILD, "channel": {"id": CHANNEL, "type": 0},
        "member": {
            "user": {"id": OWNER, "username": "member", "discriminator": "0", "avatar": null},
            "roles": [], "joined_at": null, "deaf": false, "mute": false, "flags": 0,
            "permissions": two_bot_core::commands::PERM_MANAGE_EVENTS.to_string()
        },
        "token": "offline-lfg-replay-token", "version": 1, "entitlements": [], "attachment_size_limit": 10485760,
        "authorizing_integration_owners": {},
        "data": {"id": "1", "name": "lfg", "type": 1, "options": [
            {"type": 3, "name": "title", "value": "Offline raid"},
            {"type": 3, "name": "starts-at", "value": FUTURE},
            {"type": 3, "name": "roles", "value": "tank:Tank:1"}
        ]}
    }))
    .expect("wire Create replay")
}
