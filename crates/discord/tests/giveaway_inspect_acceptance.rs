//! Protected failing-first contract: saved giveaway inspection and static entry rules.
//! Builders consume this file unchanged; test defects return to its author.
//! `inspect id:<saved-id>` is the new explicit staff mode. No eligibility probe,
//! cross-channel resolver, background job, or new permission is part of this slice.
//! All SQL is confined to a TestDatabase fixture; Discord is loopback-only.
#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use common::{MockRest, RestRequest, ScriptedResponse};
use futures_util::{future::BoxFuture, FutureExt};
use serde_json::{json, Value};
use std::panic::AssertUnwindSafe;
use twilight_model::application::interaction::Interaction;
use two_bot_core::{commands::PERM_MANAGE_GUILD, ClassifierConfig, InteractionRouter, RouterGates};
use two_bot_discord::{interactions::InteractionRuntime, ActionExecutor};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "2222";
const CHANNEL: &str = "4444";
const ID: &str = "7001";
const DEADLINE: i64 = 4_071_006_245;
const NONCE: &str = "PRIVATE_DRAW_NONCE_DO_NOT_RENDER";
const CLAIM: &str = "PRIVATE_CLAIM_DO_NOT_RENDER";
const ENTRANT: &str = "12345678987654321";

fn gates() -> RouterGates {
    RouterGates {
        configured_guild: Some(2222),
        automations: true,
        announcements: true,
        scorecard: false,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

fn subcommand(name: &str, options: Value) -> Value {
    json!([{"name": name, "type": 1, "options": options}])
}

fn id_options(name: &str, id: &str) -> Value {
    subcommand(name, json!([{"name": "id", "type": 3, "value": id}]))
}

fn slash(id: u64, options: Value) -> Interaction {
    serde_json::from_value(json!({
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "guild_id": GUILD, "channel": {"id": CHANNEL, "type": 0},
        "member": {"user": {"id": "3333", "username": "staff", "discriminator": "0"},
            "roles": [], "deaf": false, "mute": false, "flags": 0,
            "permissions": PERM_MANAGE_GUILD.to_string()},
        "token": "giveaway-inspect-fixture", "version": 1, "attachment_size_limit": 10485760, "entitlements": [],
        "authorizing_integration_owners": {},
        "data": {"id": "1", "name": "giveaway", "type": 1, "options": options}
    }))
    .expect("synthetic giveaway interaction")
}

fn change(event: Interaction, key: &str, value: Value) -> Interaction {
    let mut wire = serde_json::to_value(event).expect("serialize fixture");
    wire[key] = value;
    serde_json::from_value(wire).expect("modified fixture")
}

fn runtime(pool: sqlx::PgPool, mock: &MockRest, gates: RouterGates) -> InteractionRuntime {
    InteractionRuntime::with_router(
        InteractionRouter::production_router(gates, false),
        pool,
        ActionExecutor::with_proxy(
            "giveaway-fixture-not-a-credential".into(),
            Some(mock.origin()),
        )
        .expect("loopback executor"),
        0,
        ClassifierConfig::default(),
    )
}

async fn mock() -> MockRest {
    MockRest::with_responder(|request| {
        if request.path.contains("/interactions/") {
            ScriptedResponse::status(204)
        } else if request.method == "GET" {
            // Any such read during inspection is a contract failure, even if
            // the implementation swallows the failure and still renders a reply.
            ScriptedResponse::json(500, json!({"message": "PRIVATE_PROVIDER_DETAIL"}))
        } else {
            ScriptedResponse::json(200, json!({"id": "8001"}))
        }
    })
    .await
}

async fn with_database<F>(case: F)
where
    F: for<'a> FnOnce(&'a sqlx::PgPool) -> BoxFuture<'a, ()>,
{
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database");
    let result = AssertUnwindSafe(case(db.pool())).catch_unwind().await;
    db.close().await.expect("explicit fixture teardown");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn seed(pool: &sqlx::PgPool, guild: &str, channel: &str, status: &str, requirements: Value) {
    sqlx::query(
        "INSERT INTO giveaways
         (guild_id,id,prize,channel_id,message_id,created_by,winners_count,ends_at,status,
          requirements_json,max_entries,draw_nonce,claim_token,created_at,updated_at)
         VALUES ($1,$2,'Saved reward',$3,'8001','3333',2,to_timestamp($4),$5,$6,100,$7,$8,
                 '2020-01-01T00:00:00Z','2020-01-01T00:00:00Z')",
    )
    .bind(guild)
    .bind(ID)
    .bind(channel)
    .bind(DEADLINE as f64)
    .bind(status)
    .bind(requirements)
    .bind(NONCE)
    .bind(CLAIM)
    .execute(pool)
    .await
    .expect("seed saved giveaway");
}

async fn entries(pool: &sqlx::PgPool, guild: &str) {
    for user in [ENTRANT, "12345678987654322", "12345678987654323"] {
        sqlx::query(
            "INSERT INTO giveaway_entries (guild_id,giveaway_id,user_id,weight,entered_at)
                     VALUES ($1,$2,$3,1,'2020-02-03T04:05:06Z')",
        )
        .bind(guild)
        .bind(ID)
        .bind(user)
        .execute(pool)
        .await
        .expect("seed private entrant");
    }
}

async fn snapshot(pool: &sqlx::PgPool) -> Value {
    // Include MVCC row versions: even UPDATE-to-the-same-value is an effect.
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
         'giveaways',(SELECT jsonb_agg(to_jsonb(g)||jsonb_build_object('_xmin',g.xmin::text) ORDER BY g.guild_id,g.id) FROM giveaways g),
         'entries',(SELECT jsonb_agg(to_jsonb(e)||jsonb_build_object('_xmin',e.xmin::text) ORDER BY e.guild_id,e.giveaway_id,e.user_id) FROM giveaway_entries e),
         'draws',(SELECT jsonb_agg(to_jsonb(d)||jsonb_build_object('_xmin',d.xmin::text) ORDER BY d.guild_id,d.giveaway_id,d.draw_no) FROM giveaway_draws d),
         'audit',(SELECT jsonb_agg(to_jsonb(a)||jsonb_build_object('_xmin',a.xmin::text) ORDER BY a.id) FROM automation_audit_log a))",
    ).fetch_one(pool).await.expect("snapshot read-only boundary")
}

fn body(request: &RestRequest) -> Value {
    serde_json::from_slice(&request.body).expect("Discord JSON")
}

fn content(requests: &[RestRequest]) -> String {
    requests
        .iter()
        .rev()
        .find_map(|request| {
            let payload = body(request);
            payload
                .get("content")
                .or_else(|| payload.get("data")?.get("content"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn assert_safe_text(text: &str) {
    assert!(
        !text.is_empty(),
        "inspection needs an explicit private result"
    );
    assert!(
        text.encode_utf16().count() <= 2000,
        "Discord UTF-16 framing exceeded"
    );
    for private in [
        NONCE,
        CLAIM,
        ENTRANT,
        "2020-02-03",
        "PRIVATE_PROVIDER_DETAIL",
        "sqlx::",
        "SELECT ",
        "postgres://",
    ] {
        assert!(!text.contains(private), "inspection leaked {private}");
    }
}

fn assert_private_only(requests: &[RestRequest], interaction: u64) -> String {
    assert!(
        !requests.is_empty() && requests.len() <= 2,
        "one private ack and optional edit only"
    );
    for (index, request) in requests.iter().enumerate() {
        let payload = body(request);
        if index == 0 {
            assert_eq!(request.method, "POST");
            assert!(request.path.ends_with(&format!(
                "/interactions/{interaction}/giveaway-inspect-fixture/callback"
            )));
            assert_eq!(
                payload["data"]["flags"].as_u64().unwrap_or(0) & 64,
                64,
                "staff response must be ephemeral"
            );
            if payload["type"] == 4 {
                assert_eq!(payload["data"]["allowed_mentions"]["parse"], json!([]));
            } else {
                assert_eq!(payload["type"], 5, "private response or private defer");
            }
        } else {
            assert_eq!(request.method, "PATCH");
            assert!(request
                .path
                .ends_with("/webhooks/1111/giveaway-inspect-fixture/messages/@original"));
            assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
        }
        assert!(
            !request.path.contains("/channels/") && !request.path.contains("/guilds/"),
            "inspection must not send/edit publicly or read member/channel profiles"
        );
    }
    let text = content(requests);
    assert_safe_text(&text);
    text
}

async fn inspect(pool: &sqlx::PgPool, options: Value, id: u64) -> String {
    let mock = mock().await;
    let rt = runtime(pool.clone(), &mock, gates());
    assert!(rt
        .handle(&slash(id, options))
        .await
        .expect("runtime response"));
    let requests = mock.requests();
    drop(rt);
    mock.shutdown().await;
    assert_private_only(&requests, id)
}

fn assert_labeled_number(text: &str, label: &str, number: u64) {
    assert!(
        text.lines().any(|line| {
            line.to_lowercase().contains(label)
                && line
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|n| n == number.to_string())
        }),
        "missing labeled {label} count {number}: {text}"
    );
}

fn requirements_line(text: &str) -> String {
    text.lines()
        .find(|line| line.to_lowercase().contains("requirements:"))
        .expect("compact labeled static requirements summary")
        .trim()
        .to_owned()
}

#[tokio::test]
async fn unknown_foreign_and_other_channel_ids_share_one_private_miss_before_counts() {
    with_database(|pool| {
        Box::pin(async move {
            seed(pool, GUILD, "5555", "open", json!({})).await;
            seed(pool, "9999", CHANNEL, "open", json!({})).await;
            entries(pool, GUILD).await;
            // A premature supplemental read cannot accidentally succeed. These
            // fixture-only renames leave get_giveaway available but count/draw reads fail.
            sqlx::query("ALTER TABLE giveaway_entries RENAME TO inspect_blocked_entries")
                .execute(pool)
                .await
                .expect("count-read tripwire");
            sqlx::query("ALTER TABLE giveaway_draws RENAME TO inspect_blocked_draws")
                .execute(pool)
                .await
                .expect("draw-read tripwire");
            let hidden = inspect(pool, id_options("inspect", ID), 9030).await;
            let unknown = inspect(pool, id_options("inspect", "7999"), 9031).await;
            // Renaming preserves the foreign key. Remove the fixture's child
            // rows before its parent so the foreign-only case reaches its oracle.
            sqlx::query("DELETE FROM inspect_blocked_entries WHERE guild_id=$1 AND giveaway_id=$2")
                .bind(GUILD)
                .bind(ID)
                .execute(pool)
                .await
                .expect("remove hidden fixture entries");
            sqlx::query("DELETE FROM giveaways WHERE guild_id=$1 AND id=$2")
                .bind(GUILD)
                .bind(ID)
                .execute(pool)
                .await
                .expect("retain foreign-only row");
            let foreign = inspect(pool, id_options("inspect", ID), 9032).await;
            assert_eq!(hidden, unknown, "other-channel existence leaked");
            assert_eq!(foreign, unknown, "foreign existence leaked");
            let lower = unknown.to_lowercase();
            assert!(
                !lower.contains("invalid") && !lower.contains("unavailable"),
                "valid private miss is not malformed or store failure: {unknown}"
            );
            assert!(["unknown", "not found", "no giveaway"]
                .iter()
                .any(|word| lower.contains(word)));
            for text in [hidden, unknown, foreign] {
                assert!(
                    !text.contains("Saved reward")
                        && !text.contains("5555")
                        && !text.contains("8001")
                );
            }
        })
    })
    .await;
}

#[tokio::test]
async fn malformed_inspect_options_are_rejected_without_supplemental_work() {
    with_database(|pool| Box::pin(async move {
        seed(pool, GUILD, CHANNEL, "open", json!({})).await;
        let before = snapshot(pool).await;
        let id = json!({"name":"id","type":3,"value":ID});
        let cases = vec![
            subcommand("inspect", json!([])),
            subcommand("inspect", json!([{"name":"id","type":4,"value":7001}])),
            subcommand("inspect", json!([id.clone(), id.clone()])),
            subcommand("inspect", json!([id, {"name":"user","type":6,"value":"3333"}])),
            id_options("inspect", ""), id_options("inspect", &"7".repeat(65)),
            json!([{"name":"inspect","type":3,"value":ID}]),
            json!([{"name":"inspect","type":1,"options":[]},{"name":"list","type":1,"options":[]}]),
        ];
        for (index, options) in cases.into_iter().enumerate() {
            let text = inspect(pool, options, 9040 + index as u64).await;
            assert!(text.to_lowercase().contains("invalid"), "malformed inspect accepted: {text}");
            assert_eq!(snapshot(pool).await, before);
        }
    })).await;
}

#[tokio::test]
async fn authority_feature_and_guild_controls_still_fence_inspect() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://agent_test:@agent-testdb:5432/two_bot_test_local")
        .expect("synthetic target");
    pool.close().await;
    let event = slash(9070, id_options("inspect", ID));
    let mut member =
        serde_json::to_value(event.member.as_ref().expect("fixture member")).expect("member wire");
    member["permissions"] = json!("0");
    let unprivileged = change(event.clone(), "member", member);
    let mut disabled = gates();
    disabled.automations = false;
    disabled.announcements = false;
    let mut unconfigured = gates();
    unconfigured.configured_guild = None;
    for (gates, event, expected_reply) in [
        (gates(), unprivileged, true),
        (disabled, event.clone(), true),
        (unconfigured, event.clone(), false),
        (
            gates(),
            change(event.clone(), "guild_id", json!("9999")),
            false,
        ),
        (gates(), change(event, "guild_id", Value::Null), false),
    ] {
        let mock = mock().await;
        let rt = runtime(pool.clone(), &mock, gates);
        let handled = rt.handle(&event).await.expect("fenced interaction");
        let requests = mock.requests();
        drop(rt);
        mock.shutdown().await;
        assert_eq!(
            handled, expected_reply,
            "preserve configured-guild refusal versus foreign-guild silence"
        );
        assert_eq!(
            requests.len(),
            usize::from(expected_reply),
            "one private refusal, never a defer or saved read"
        );
        if expected_reply {
            let text = assert_private_only(&requests, 9070);
            let lower = text.to_lowercase();
            assert!(
                !lower.contains("unavailable") && !lower.contains("invalid"),
                "invocation guard lost: {text}"
            );
        }
    }
}

#[tokio::test]
async fn hostile_unicode_prize_cannot_overflow_or_consume_required_framing() {
    with_database(|pool| {
        Box::pin(async move {
            seed(
                pool,
                GUILD,
                CHANNEL,
                "open",
                json!({"roles":["6666"],"min_account_age_days":7,"min_guild_age_days":3}),
            )
            .await;
            // Oversized saved data models drift/import corruption, not a larger create limit.
            let prize = format!(
                "@everyone <@3333> <@&6666> ```\n{} END_OF_HOSTILE_PRIZE",
                "🦀".repeat(2200)
            );
            sqlx::query("UPDATE giveaways SET prize=$1 WHERE guild_id=$2 AND id=$3")
                .bind(prize)
                .bind(GUILD)
                .bind(ID)
                .execute(pool)
                .await
                .expect("hostile saved fixture");
            let before = snapshot(pool).await;
            let text = inspect(pool, id_options("inspect", ID), 9090).await;
            assert_eq!(snapshot(pool).await, before);
            assert!(
                !text.contains("END_OF_HOSTILE_PRIZE"),
                "saved prize must be bounded, not copied wholesale"
            );
            assert!(text.contains(ID) && text.contains(&format!("<t:{DEADLINE}:")));
            assert_labeled_number(&text, "entr", 0);
            assert_labeled_number(&text, "winner", 2);
            let summary = requirements_line(&text);
            assert!(summary.contains("6666") && summary.contains('7') && summary.contains('3'));
        })
    })
    .await;
}

#[tokio::test]
async fn unchanged_store_controls_scope_saved_get_and_count_to_the_guild() {
    with_database(|pool| {
        Box::pin(async move {
            seed(pool, GUILD, CHANNEL, "open", json!({})).await;
            seed(pool, "9999", "5555", "cancelled", json!({})).await;
            entries(pool, GUILD).await;
            use two_bot_core::giveaway_store::{entry_count, get_giveaway};
            let visible = get_giveaway(pool, GUILD, ID)
                .await
                .expect("scoped get")
                .expect("saved row");
            assert_eq!(visible.channel_id, CHANNEL);
            assert_eq!(visible.status, "open");
            assert_eq!(entry_count(pool, GUILD, ID).await.expect("scoped count"), 3);
            assert_eq!(
                entry_count(pool, "9999", ID)
                    .await
                    .expect("other guild count"),
                0
            );
            assert!(get_giveaway(pool, "8888", ID)
                .await
                .expect("foreign miss")
                .is_none());
        })
    })
    .await;
}
