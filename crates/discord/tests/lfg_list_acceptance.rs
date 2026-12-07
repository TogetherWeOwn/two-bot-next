//! Protected, failing-first current-channel discovery contract. Tests only.
//! The paired implementation consumes this file unchanged. No live Discord.
#![cfg(feature = "db")]
use crate::common;

use common::{MockRest, RestRequest, ScriptedResponse};
use futures_util::{future::BoxFuture, FutureExt};
use serde_json::{json, Value};
use std::panic::AssertUnwindSafe;
use twilight_model::{application::interaction::Interaction, guild::Permissions};
use two_bot_core::{
    backup::guild_config::{LIVE_BOT_APPLICATION_ID, LIVE_GUILD_ID},
    commands::PERM_MANAGE_EVENTS,
    lfg_list::PILOT_REFUSAL,
    InteractionRouter, RouterGates,
};
use two_bot_discord::{interactions::InteractionRuntime, ActionExecutor};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "2222";
const CHANNEL: &str = "4444";
const START: &str = "2099-01-02T03:04:05Z";
const START_EPOCH: &str = "4071006245";
const EMPTY: &str = "No open game posts in this channel.";
const INVALID_PAGE: &str = "This list page is invalid or stale. Run /lfg-list again.";
const UNAVAILABLE: &str = "Unable to list game posts. Try /lfg-list again.";

fn gates() -> RouterGates {
    RouterGates {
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
    }
}

fn invocation(id: u64, guild: Option<&str>, channel: &str, cursor: Option<&str>) -> Interaction {
    let options = cursor.map_or_else(Vec::new, |cursor| {
        vec![json!({"type": 3, "name": "cursor", "value": cursor})]
    });
    let mut wire = json!({
        "id": id.to_string(), "application_id": "1111", "type": 2,
        "guild_id": guild, "channel": {"id": channel, "type": 0},
        "member": {"user": {"id": "3333", "username": "host", "discriminator": "0", "avatar": null},
            "roles": [], "joined_at": null, "deaf": false, "mute": false,
            "flags": 0, "permissions": PERM_MANAGE_EVENTS.to_string()},
        "token": "discovery-fixture-token", "version": 1, "entitlements": [], "attachment_size_limit": 10485760,
        "authorizing_integration_owners": {},
        "data": {"id": "1", "name": "lfg-list", "type": 1, "options": options}
    });
    if guild.is_none() {
        wire.as_object_mut()
            .expect("interaction object")
            .remove("guild_id");
        wire["user"] = wire["member"]["user"].clone();
        wire.as_object_mut()
            .expect("interaction object")
            .remove("member");
    }
    serde_json::from_value(wire).expect("synthetic slash interaction")
}

fn with_permissions(event: Interaction, permissions: u64) -> Interaction {
    let mut wire = serde_json::to_value(event).expect("wire event");
    wire["member"]["permissions"] = json!(permissions.to_string());
    serde_json::from_value(wire).expect("permissions fixture")
}

fn runtime(pool: sqlx::PgPool, mock: &MockRest, gates: RouterGates) -> InteractionRuntime {
    InteractionRuntime::new(
        gates,
        pool,
        ActionExecutor::with_proxy("discovery-fixture-token".into(), Some(mock.origin()))
            .expect("loopback executor"),
        1111,
        two_bot_core::ClassifierConfig::default(),
    )
}

#[allow(dead_code)]
const PILOT_VIEW: Permissions = Permissions::VIEW_CHANNEL.union(Permissions::READ_MESSAGE_HISTORY);

#[allow(dead_code)]
fn pilot_runtime(pool: sqlx::PgPool, mock: &MockRest, channel: Option<&str>) -> InteractionRuntime {
    let app = LIVE_BOT_APPLICATION_ID.parse().expect("live app ID");
    let mut router = InteractionRouter::new(RouterGates {
        configured_guild: Some(LIVE_GUILD_ID.parse().expect("live guild ID")),
        announcements: false,
        ..gates()
    });
    if let Some(channel) = channel {
        router.enable_lfg_pilot(app, channel);
    }
    InteractionRuntime::with_router(
        router,
        pool,
        ActionExecutor::with_proxy("discovery-fixture-token".into(), Some(mock.origin()))
            .expect("loopback"),
        app,
        two_bot_core::ClassifierConfig::default(),
    )
}

#[allow(dead_code)]
fn pilot_slash(id: u64, name: &str, channel: &str, permissions: Permissions) -> Value {
    let event = invocation(id, Some(LIVE_GUILD_ID), channel, None);
    let mut wire = serde_json::to_value(event).expect("wire");
    wire["application_id"] = json!(LIVE_BOT_APPLICATION_ID);
    wire["member"]["permissions"] = json!(permissions.bits().to_string());
    wire["data"]["name"] = json!(name);
    wire
}

#[allow(dead_code)]
async fn invoke_pilot(runtime: &InteractionRuntime, wire: Value) {
    let event = serde_json::from_value(wire).expect("pilot interaction");
    assert!(runtime.handle(&event).await.expect("pilot response"));
}

async fn with_database<F>(case: F)
where
    F: for<'a> FnOnce(&'a sqlx::PgPool) -> BoxFuture<'a, ()>,
{
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test bootstrap required");
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("guarded disposable database");
    // Assertion failures must not abandon a migrated fixture at runtime shutdown.
    let result = AssertUnwindSafe(case(db.pool())).catch_unwind().await;
    db.close().await.expect("explicit fixture teardown");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn seed(
    pool: &sqlx::PgPool,
    id: &str,
    guild: &str,
    channel: &str,
    message: Option<&str>,
    title: &str,
) {
    sqlx::query(
        "INSERT INTO lfg_posts
         (id, guild_id, channel_id, message_id, title, starts_at, status, created_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6::timestamptz, 'open', '987654321', '2020-01-01T00:00:00Z')",
    )
    .bind(id)
    .bind(guild)
    .bind(channel)
    .bind(message)
    .bind(title)
    .bind(START)
    .execute(pool)
    .await
    .expect("seed persisted post");
}

async fn seed_pages(pool: &sqlx::PgPool, count: usize) {
    // Reverse insertion plus identical timestamps makes the ID tie-break observable.
    // Direct fixture inserts intentionally exceed today's creation quota in stress cases.
    for n in (0..count).rev() {
        seed(
            pool,
            &format!("p-{n:02}"),
            GUILD,
            CHANNEL,
            Some(&format!("{}", 8000 + n)),
            &format!("Game {n:02}"),
        )
        .await;
    }
}

async fn snapshot(pool: &sqlx::PgPool) -> Value {
    // MVCC versions catch UPDATE-to-the-same-value as well as changed contents.
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
          'posts', (SELECT jsonb_agg(to_jsonb(p) || jsonb_build_object('_xmin',p.xmin::text) ORDER BY p.id) FROM lfg_posts p),
          'roles', (SELECT jsonb_agg(to_jsonb(r) || jsonb_build_object('_xmin',r.xmin::text) ORDER BY r.lfg_id,r.role_key) FROM lfg_roles r),
          'signups', (SELECT jsonb_agg(to_jsonb(s) || jsonb_build_object('_xmin',s.xmin::text) ORDER BY s.lfg_id,s.user_id) FROM lfg_signups s),
          'audit', (SELECT jsonb_agg(to_jsonb(a) || jsonb_build_object('_xmin',a.xmin::text) ORDER BY a.id) FROM announcements_audit_log a))",
    ).fetch_one(pool).await.expect("read-only state snapshot")
}

fn body(request: &RestRequest) -> Value {
    serde_json::from_slice(&request.body).expect("Discord JSON")
}

struct Reply {
    handled: bool,
    requests: Vec<RestRequest>,
    content: String,
}

async fn execute(pool: sqlx::PgPool, gates: RouterGates, event: Interaction) -> Reply {
    let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
    let rt = runtime(pool, &mock, gates);
    let handled = rt
        .handle(&event)
        .await
        .expect("runtime must return a truthful reply, not a transport error");
    let requests = mock.requests();
    let content = requests
        .last()
        .map(body)
        .and_then(|v| {
            v.get("content")
                .or_else(|| v.get("data").and_then(|d| d.get("content")))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    drop(rt);
    mock.shutdown().await;
    Reply {
        handled,
        requests,
        content,
    }
}

fn assert_reply_only(reply: &Reply) {
    assert!(
        reply.handled,
        "/lfg-list must be registered and dispatched by the shared runtime"
    );
    assert!(
        !reply.requests.is_empty(),
        "the host needs an explicit ephemeral result"
    );
    assert!(
        reply.requests.len() <= 2,
        "one callback plus at most one reply edit"
    );
    for (index, request) in reply.requests.iter().enumerate() {
        let payload = body(request);
        if index == 0 {
            assert_eq!(request.method, "POST");
            assert!(
                request.path.starts_with("/api/v10/interactions/")
                    && request.path.ends_with("/callback")
            );
            assert_eq!(payload["data"]["flags"], 64, "discovery is ephemeral");
            assert!([4, 5].contains(&payload["type"].as_u64().expect("callback type")));
            if payload["type"] == 4 {
                assert_eq!(payload["data"]["allowed_mentions"]["parse"], json!([]));
            }
        } else {
            assert_eq!(request.method, "PATCH");
            assert_eq!(
                request.path,
                "/api/v10/webhooks/1111/discovery-fixture-token/messages/@original"
            );
            assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
        }
        assert!(
            !request.path.contains("/channels/"),
            "no channel writes OR history scans"
        );
    }
    assert!(
        reply.content.encode_utf16().count() <= 2000,
        "Discord content ceiling"
    );
    for private in [
        "PRIVATE_ROLE_BODY",
        "12345678987654321",
        "987654321",
        "HIDDEN_OTHER_CHANNEL",
        "HIDDEN_OTHER_GUILD",
    ] {
        assert!(
            !reply.content.contains(private),
            "private state leaked: {private}"
        );
    }
}

async fn read(
    pool: &sqlx::PgPool,
    id: u64,
    guild: &str,
    channel: &str,
    cursor: Option<&str>,
) -> Reply {
    let before = snapshot(pool).await;
    let mut active = gates();
    active.configured_guild = Some(guild.parse().expect("guild snowflake"));
    let reply = execute(
        pool.clone(),
        active,
        invocation(id, Some(guild), channel, cursor),
    )
    .await;
    let after = snapshot(pool).await;
    assert_eq!(
        before, after,
        "listing must not touch posts, signups, roles, closure or audit receipts"
    );
    assert_reply_only(&reply);
    reply
}

fn ids(content: &str) -> Vec<String> {
    content
        .split('`')
        .enumerate()
        .filter(|&(n, part)| {
            n % 2 == 1 && part.starts_with("p-") && !part.contains(char::is_whitespace)
        })
        .map(|(_, part)| part.to_owned())
        .collect()
}

fn cursor(content: &str) -> Option<String> {
    cursor_for(content, "lfg-list")
}

fn cursor_for(content: &str, command: &str) -> Option<String> {
    content
        .split_once(&format!("/{command} cursor:"))
        .map(|(_, tail)| {
            let token = tail
                .split(|c: char| c == '`' || c.is_whitespace())
                .next()
                .expect("cursor token");
            assert!(
                !token.is_empty() && token.len() <= 512,
                "usable bounded continuation"
            );
            assert!(
                token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
                "copyable opaque token"
            );
            token.to_owned()
        })
}

fn assert_rows(reply: &Reply, expected: &[&str]) {
    assert_eq!(
        ids(&reply.content),
        expected,
        "whole visible rows in stable creation/ID order: {}",
        reply.content
    );
    for id in expected {
        let line = reply
            .content
            .lines()
            .find(|line| line.contains(&format!("`{id}`")))
            .expect("one complete row");
        assert!(
            line.contains("https://discord.com/channels/2222/4444/"),
            "validated current-channel jump link"
        );
        assert!(
            line.contains(&format!("<t:{START_EPOCH}:f>")),
            "localized start time, not a fabricated date"
        );
    }
}

#[tokio::test]
async fn equal_timestamps_use_id_ties_and_all_pages_cover_each_visible_post_once() {
    with_database(|pool| {
        Box::pin(async move {
            seed_pages(pool, 12).await;
            let mut next = None;
            let mut found = Vec::new();
            for page in 0..3 {
                let reply = read(pool, 6100 + page, GUILD, CHANNEL, next.as_deref()).await;
                let rows = ids(&reply.content);
                assert_eq!(rows.len(), if page < 2 { 5 } else { 2 });
                found.extend(rows);
                next = cursor(&reply.content);
                assert_eq!(next.is_some(), page < 2);
            }
            assert_eq!(
                found,
                (0..12).map(|n| format!("p-{n:02}")).collect::<Vec<_>>()
            );
        })
    })
    .await;
}

#[tokio::test]
async fn guild_and_current_channel_filter_before_paging_and_do_not_leak_counts() {
    with_database(|pool| {
        Box::pin(async move {
            seed_pages(pool, 7).await;
            let before_foreign_rows = read(pool, 6200, GUILD, CHANNEL, None).await;
            let before_token = cursor(&before_foreign_rows.content).expect("initial continuation");
            for n in 0..30 {
                seed(
                    pool,
                    &format!("hidden-channel-{n}"),
                    GUILD,
                    "5555",
                    Some("9999"),
                    "HIDDEN_OTHER_CHANNEL",
                )
                .await;
                seed(
                    pool,
                    &format!("hidden-guild-{n}"),
                    "6666",
                    CHANNEL,
                    Some("9999"),
                    "HIDDEN_OTHER_GUILD",
                )
                .await;
            }
            let first = read(pool, 6201, GUILD, CHANNEL, None).await;
            assert_rows(&first, &["p-00", "p-01", "p-02", "p-03", "p-04"]);
            let token = cursor(&first.content).expect("continuation for two remaining rows");
            let second = read(pool, 6202, GUILD, CHANNEL, Some(&token)).await;
            assert_rows(&second, &["p-05", "p-06"]);
            assert!(cursor(&second.content).is_none());
            assert_eq!(
                before_foreign_rows
                    .content
                    .replace(&before_token, "<cursor>"),
                first.content.replace(&token, "<cursor>"),
                "foreign inserts cannot affect visible rows, counts, or continuation copy"
            );
            let empty = read(pool, 6203, GUILD, "7777", None).await;
            assert_eq!(
                empty.content, EMPTY,
                "no other-channel count or continuation metadata"
            );
        })
    })
    .await;
}

#[tokio::test]
async fn closed_and_unconfirmed_or_delivery_uncertain_posts_are_not_discoverable() {
    with_database(|pool| Box::pin(async move {
        seed_pages(pool, 1).await;
        seed(pool, "hidden-closed", GUILD, CHANNEL, Some("8001"), "closed private body").await;
        sqlx::query("UPDATE lfg_posts SET status='closed',closed_at='2020-01-02T00:00:00Z' WHERE id='hidden-closed'")
            .execute(pool).await.expect("closed fixture");
        seed(pool, "hidden-unconfirmed", GUILD, CHANNEL, None, "unconfirmed private body").await;
        seed(pool, "hidden-uncertain", GUILD, CHANNEL, None, "uncertain private body").await;
        let reply = read(pool, 6301, GUILD, CHANNEL, None).await;
        assert_rows(&reply, &["p-00"]);
        for excluded in ["hidden-", "private body"] { assert!(!reply.content.contains(excluded)); }
        assert!(cursor(&reply.content).is_none());
    })).await;
}

#[tokio::test]
async fn invalid_stored_message_ids_never_become_discord_jump_links() {
    with_database(|pool| {
        Box::pin(async move {
            seed_pages(pool, 1).await;
            for (n, message) in [
                "0",
                "08001",
                "+8001",
                "18446744073709551616",
                "8001/../../@everyone",
                "<@123>",
            ]
            .iter()
            .enumerate()
            {
                seed(
                    pool,
                    &format!("hidden-invalid-{n}"),
                    GUILD,
                    CHANNEL,
                    Some(message),
                    "invalid identity private body",
                )
                .await;
            }
            let reply = read(pool, 6304, GUILD, CHANNEL, None).await;
            assert_rows(&reply, &["p-00"]);
            assert!(!reply.content.contains("hidden-invalid"));
            assert!(!reply.content.contains("@everyone"));
            assert!(cursor(&reply.content).is_none());
        })
    })
    .await;
}

#[tokio::test]
async fn hostile_titles_are_inert_and_preserved_as_whole_rows_without_silent_truncation() {
    with_database(|pool| Box::pin(async move {
        let hostile = "@everyone <@123> <@&456> **bold** `code` [bait](https://evil.invalid)\n# heading 🦀";
        seed(pool, "p-00", GUILD, CHANNEL, Some("8000"), hostile).await;
        let unicode = "🦀".repeat(50); // exactly 100 UTF-16 units, the existing title limit
        seed(pool, "p-01", GUILD, CHANNEL, Some("8001"), &unicode).await;
        let reply = read(pool, 6401, GUILD, CHANNEL, None).await;
        assert_rows(&reply, &["p-00", "p-01"]);
        for raw in ["@everyone", "<@123>", "<@&456>", "**bold**", "`code`", "[bait](https://evil.invalid)", "\n# heading"] {
            assert!(!reply.content.contains(raw), "active mention/markdown survived: {raw}");
        }
        assert!(reply.content.contains("bold") && reply.content.contains("code") && reply.content.contains("heading"));
        assert_eq!(reply.content.matches('🦀').count(), 51, "do not silently shorten names");
    })).await;
}

#[tokio::test]
async fn continuation_rejects_a_different_channel_or_guild_without_disclosing_a_row() {
    with_database(|pool| {
        Box::pin(async move {
            seed_pages(pool, 6).await;
            let first = read(pool, 6601, GUILD, CHANNEL, None).await;
            let token = cursor(&first.content).expect("next-page token");
            for (id, guild, channel) in [(6602, GUILD, "5555"), (6603, "6666", CHANNEL)] {
                let refused = read(pool, id, guild, channel, Some(&token)).await;
                assert_eq!(refused.content, INVALID_PAGE);
                assert!(ids(&refused.content).is_empty());
                assert!(!refused.content.contains(&token));
            }
        })
    })
    .await;
}

#[tokio::test]
async fn forged_cursor_is_rejected_even_when_it_looks_like_a_real_token() {
    with_database(|pool| {
        Box::pin(async move {
            seed_pages(pool, 6).await;
            let first = read(pool, 6701, GUILD, CHANNEL, None).await;
            let token = cursor(&first.content).expect("next-page token");
            let mut forged = token.into_bytes();
            let at = forged.len() / 2;
            forged[at] = if forged[at] == b'A' { b'B' } else { b'A' };
            let forged = String::from_utf8(forged).expect("ASCII token");
            let reply = read(pool, 6702, GUILD, CHANNEL, Some(&forged)).await;
            assert_eq!(reply.content, INVALID_PAGE);
            assert!(ids(&reply.content).is_empty());
        })
    })
    .await;
}

async fn closed_pool() -> sqlx::PgPool {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://agent_test:@agent-testdb:5432/two_bot_test_local")
        .expect("guarded lazy test endpoint");
    pool.close().await;
    pool
}

async fn pilot_reply(runtime: &InteractionRuntime, mock: &MockRest, wire: Value) -> String {
    let before = mock.requests().len();
    invoke_pilot(runtime, wire).await;
    let requests = mock.requests();
    assert_eq!(requests.len(), before + 1);
    let request = &requests[before];
    assert_eq!(request.method, "POST");
    assert!(request.path.starts_with("/api/v10/interactions/"));
    assert!(request.path.ends_with("/callback"));
    let reply = body(request);
    assert_eq!(reply["type"], 4);
    assert_eq!(reply["data"]["flags"], 64);
    assert_eq!(reply["data"]["allowed_mentions"]["parse"], json!([]));
    reply["data"]["content"]
        .as_str()
        .expect("private reply")
        .to_owned()
}

#[tokio::test]
async fn upcoming_pilot_filters_before_pagination_and_keeps_scope() {
    with_database(|pool| {
        Box::pin(async move {
            for n in 0..11 {
                seed(
                    pool,
                    &format!("p-{n:02}"),
                    LIVE_GUILD_ID,
                    CHANNEL,
                    Some(&(8100 + n).to_string()),
                    "Pilot game",
                )
                .await;
            }
            sqlx::query(
                "UPDATE lfg_posts SET starts_at = CASE
                   WHEN id IN ('p-00','p-08') THEN '2020-01-01T00:00:00Z'::timestamptz
                   WHEN id = 'p-02' THEN 'infinity'::timestamptz
                   ELSE '-infinity'::timestamptz END
                 WHERE id IN ('p-00','p-01','p-02','p-08','p-09')",
            )
            .execute(pool)
            .await
            .expect("seed past and unknown starts before and after the keyset");
            seed(
                pool,
                "p-outside",
                LIVE_GUILD_ID,
                "5555",
                Some("9000"),
                "Other channel",
            )
            .await;

            let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
            let runtime = pilot_runtime(pool.clone(), &mock, Some(CHANNEL));
            let before = snapshot(pool).await;
            let request = |id, options| {
                let mut wire = pilot_slash(id, "lfg-find", CHANNEL, PILOT_VIEW);
                wire["data"]["options"] = options;
                wire
            };
            let upcoming = json!({"type":5,"name":"upcoming","value":true});
            let all = json!({"type":5,"name":"upcoming","value":false});
            let unfiltered = pilot_reply(&runtime, &mock, request(7600, json!([]))).await;
            assert_eq!(ids(&unfiltered), ["p-00", "p-01", "p-02", "p-03", "p-04"]);
            assert!(unfiltered.contains("(past)"));
            assert!(unfiltered.contains("Start time unknown"));
            assert_eq!(
                pilot_reply(&runtime, &mock, request(7601, json!([all]))).await,
                unfiltered
            );
            let open_token = cursor_for(&unfiltered, "lfg-find").expect("unfiltered continuation");
            let open_next = json!({"type":3,"name":"cursor","value":open_token});
            let open_second = pilot_reply(&runtime, &mock, request(7605, json!([open_next]))).await;
            assert_eq!(ids(&open_second), ["p-05", "p-06", "p-07", "p-08", "p-09"]);

            let first = pilot_reply(&runtime, &mock, request(7602, json!([upcoming]))).await;
            assert_eq!(ids(&first), ["p-03", "p-04", "p-05", "p-06", "p-07"]);
            let token = cursor_for(&first, "lfg-find").expect("filtered continuation");
            let next = json!({"type":3,"name":"cursor","value":token});
            let second = pilot_reply(&runtime, &mock, request(7603, json!([next]))).await;
            assert_eq!(ids(&second), ["p-10"]);
            assert!(second.ends_with("End of list."));
            assert_eq!(
                pilot_reply(&runtime, &mock, request(7604, json!([upcoming, next]))).await,
                second
            );

            let unavailable = pilot_runtime(closed_pool().await, &mock, Some(CHANNEL));
            for (offset, (channel, permissions)) in [
                ("5555", PILOT_VIEW),
                (CHANNEL, Permissions::READ_MESSAGE_HISTORY),
                (CHANNEL, Permissions::VIEW_CHANNEL),
            ]
            .into_iter()
            .enumerate()
            {
                let mut denied =
                    pilot_slash(7610 + offset as u64, "lfg-find", channel, permissions);
                denied["data"]["options"] = json!([next]);
                assert_eq!(
                    pilot_reply(&unavailable, &mock, denied).await,
                    PILOT_REFUSAL
                );
            }
            for (offset, options) in [
                json!([next, all]),
                json!([upcoming, upcoming]),
                json!([{"type":3,"name":"upcoming","value":"true"}]),
            ]
            .into_iter()
            .enumerate()
            {
                let invalid = request(7620 + offset as u64, options);
                assert_eq!(
                    pilot_reply(&unavailable, &mock, invalid).await,
                    INVALID_PAGE.replace("lfg-list", "lfg-find")
                );
            }
            let staff = execute(
                closed_pool().await,
                RouterGates {
                    configured_guild: Some(LIVE_GUILD_ID.parse().expect("guild snowflake")),
                    ..gates()
                },
                invocation(7630, Some(LIVE_GUILD_ID), CHANNEL, Some(&token)),
            )
            .await;
            assert_reply_only(&staff);
            assert_eq!(staff.content, INVALID_PAGE);
            assert_eq!(before, snapshot(pool).await);

            sqlx::query(
                "UPDATE lfg_posts SET starts_at = '2020-01-01T00:00:00Z'
                 WHERE channel_id = '4444' AND isfinite(starts_at)",
            )
            .execute(pool)
            .await
            .expect("advance all finite games past the cutoff");
            let empty = pilot_reply(&runtime, &mock, request(7631, json!([upcoming]))).await;
            assert_eq!(
                empty,
                "No open game posts with an upcoming start in this channel."
            );
            let end = pilot_reply(&runtime, &mock, request(7632, json!([next]))).await;
            assert_eq!(end, "End of list.");
            mock.shutdown().await;
        })
    })
    .await;
}

#[tokio::test]
async fn store_failure_is_not_empty_success_and_never_falls_back_to_discord_history() {
    let reply = execute(
        closed_pool().await,
        gates(),
        invocation(7001, Some(GUILD), CHANNEL, None),
    )
    .await;
    assert_reply_only(&reply);
    assert_eq!(reply.content, UNAVAILABLE);
    assert_ne!(reply.content, EMPTY);
    assert!(cursor(&reply.content).is_none());
}

#[tokio::test]
async fn malformed_and_oversized_pages_refuse_before_an_unavailable_store() {
    for (n, token) in [
        "",
        "-1",
        "999999999999999999999999999999",
        "../../5555",
        "<@123>",
        &"A".repeat(513),
    ]
    .iter()
    .enumerate()
    {
        let reply = execute(
            closed_pool().await,
            gates(),
            invocation(7100 + n as u64, Some(GUILD), CHANNEL, Some(token)),
        )
        .await;
        assert_reply_only(&reply);
        assert_eq!(
            reply.content, INVALID_PAGE,
            "invalid cursor must not reach SQL or leak its value"
        );
    }
}

#[tokio::test]
async fn existing_permissions_announcement_and_configured_guild_fences_precede_storage() {
    let pool = closed_pool().await;
    let missing_permission = execute(
        pool.clone(),
        gates(),
        with_permissions(invocation(7201, Some(GUILD), CHANNEL, None), 0),
    )
    .await;
    assert_reply_only(&missing_permission);
    assert_eq!(
        missing_permission.content,
        two_bot_core::MANAGE_EVENTS_REQUIRED
    );
    let mut disabled = gates();
    disabled.announcements = false;
    let reply = execute(
        pool.clone(),
        disabled,
        invocation(7202, Some(GUILD), CHANNEL, None),
    )
    .await;
    assert_reply_only(&reply);
    assert_eq!(reply.content, two_bot_core::ANNOUNCEMENTS_DISABLED_REPLY);
    let foreign = execute(
        pool.clone(),
        gates(),
        invocation(7203, Some("6666"), CHANNEL, None),
    )
    .await;
    assert!(
        foreign.requests.is_empty(),
        "wrong guild is ignored before callback/store"
    );
    let dm = execute(pool, gates(), invocation(7204, None, CHANNEL, None)).await;
    assert!(
        dm.requests.is_empty(),
        "DM is ignored before callback/store"
    );
}
