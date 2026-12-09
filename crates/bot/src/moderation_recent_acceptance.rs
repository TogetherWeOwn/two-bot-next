//! Protected acceptance: staff-only recent applied moderation actions.
//!
//! RED-first for `/moderation-recent` (candidate name). The Builder implements
//! against this file and must never edit it; report an incorrect test to its
//! Test Author instead of working around it.
//!
//! Normative contract under test (the Builder implements exactly this):
//!
//! * One new bounded ephemeral staff-only read through the existing moderation
//!   command family, served through the shared [`CommandRuntime`] gateway path
//!   (router + defer + completion). Candidate slash name is
//!   `/moderation-recent` with one optional integer `page` (1-based, omitted
//!   == 1). The name is a proposal: the build must prove registry fit
//!   (100-command ceiling, no custom shadowing) or stop; renaming without a
//!   fresh collision proof is not permitted.
//! * Activation: existing moderation gate only (`RouterGates.moderation`,
//!   `TWO_MODERATION=1` + permitted identity). Disabled answers
//!   [`MODERATION_DISABLED_REPLY`] before any Discord or store read. Foreign
//!   guild answers the guild fence (`This command is restricted to the
//!   configured guild.`), never rows. No member/self authority is introduced.
//! * Staff authority: the existing moderation staff check, rechecked live
//!   server-side per invocation (never trust `interaction.member.permissions`
//!   alone). Required permission is `ModerateMembers` (the `/warn` gate).
//!   Honest non-staff gets the router permission refusal naming
//!   `/moderation-recent`; stale staff interaction with cold/missing/nonstaff
//!   live facts refuses after the live fetch with no rows. Missing actor
//!   permissions refuse. Never disclose rows from another guild or to
//!   non-staff.
//! * Content: guild-scoped `LIMIT`-bounded read over `moderation_audit` plus
//!   `moderation_warnings`, ordered deterministically by `created_at DESC`,
//!   `request_id ASC` (ties break by stable identity, never insertion order).
//!   Each rendered row carries its stable request identity, action, target,
//!   acting staff member, outcome word and short inert reason snippet. The
//!   reply labels these `saved ledger rows, not live-verified Discord state`
//!   (must contain `saved` + `ledger` + (`not live` or `not verified`),
//!   case-insensitive). Complete IDs only, `allowed_mentions.parse == []`,
//!   whole reply `<= 2000` UTF-16 units.
//! * Outcomes (never relabel): `applied` rows are exactly `banned`,
//!   `temporarily_banned`, `kicked`, `timed_out`, `warned`, `unbanned`,
//!   `purged`, `slowmode_updated`, `locked_down`, `unlocked`. `denied` rows
//!   are `denied`/`refused` and must render `denied` (case-insensitive) on
//!   their own line, never `applied` on that line. Everything else (`failed`,
//!   `in_progress`, `unban_failed`, unknown) renders `uncertain`
//!   (case-insensitive), never `applied`. Warn audit + warnings row sharing
//!   one `request_id` dedupes to a single display row.
//! * Pagination packs whole rows into the 2000-unit budget with footer
//!   `Page {page} of {total}` and, when more pages exist,
//!   `Next: /moderation-recent page:{next}`. Omitted page is byte-identical
//!   to page 1. Past-end and `page < 1` answer `Invalid page. Run
//!   /moderation-recent page:1, then use the next-page hint.` Empty ledger
//!   answers `No recent moderation actions in this server.` Store failure
//!   answers a private `try again` corrective (case-insensitive) with no raw
//!   error, no rows, no secrets.
//! * Strict selectors decode before any Discord or store read: duplicate,
//!   unknown or wrong-typed `page` refuses with `Cannot run
//!   /moderation-recent: ... Try: /moderation-recent ...`, naming the
//!   offending option, never echoing hostile values raw, with zero Discord
//!   guild/member reads and zero stored effects.
//! * Pure read on every path including refusals: no claim, sweep, retry,
//!   repair, delete, unban, warn, retention change, applied-mutation audit,
//!   idempotency row or live Discord mutation. Replies never carry claim
//!   tokens, nonces, raw SQL/REST errors or secrets. Existing moderation,
//!   operator and member-self-view boundaries stay intact.
//!
//! Expected results on the baseline (6 RED, 1 GREEN): every
//! `/moderation-recent` test REDs on the unknown-command reply (the command
//! is not routed yet); the existing-controls test GREENs.
//!
//! Focused check (from the task workspace, disposable DB only):
//! ```sh
//! export TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/two_bot_test_local
//! python3 scripts/cargo_cache.py run -- test -p two-bot --bin two-bot --locked \
//!   moderation_recent_acceptance -- --test-threads=1
//! ```

#![cfg(test)]

use super::*;
use serde_json::{json, Value};
use two_bot_testsupport::TestDatabase;

const ACTOR: u64 = 88;
const BOT: u64 = 4444;
const MOD_ROLE: &str = "101";
const BOT_ROLE: &str = "103";
const COMMAND: &str = "moderation-recent";
const UNKNOWN_REPLY: &str = "I don't recognize that command.";

#[derive(Clone)]
struct RecentFacts {
    guild: Value,
    actor: Value,
    bot: Value,
    missing_actor: bool,
}

fn member_body(id: u64, roles: &[&str], bot: bool) -> Value {
    json!({
        "user": user(id, bot), "roles": roles, "deaf": false, "mute": false,
        "flags": 0, "pending": false, "joined_at": "2026-10-01T00:00:00+00:00",
    })
}

impl Default for RecentFacts {
    fn default() -> Self {
        let staff =
            (Permissions::BAN_MEMBERS | Permissions::KICK_MEMBERS | Permissions::MODERATE_MEMBERS)
                .bits()
                .to_string();
        Self {
            guild: json!({
                "id": GUILD_S, "owner_id": "5555",
                "roles": [
                    {"id": GUILD_S, "position": 0, "permissions": "0"},
                    {"id": MOD_ROLE, "position": 50, "permissions": staff},
                    {"id": BOT_ROLE, "position": 100, "permissions": Permissions::all().bits().to_string()},
                ],
            }),
            actor: member_body(ACTOR, &[MOD_ROLE], false),
            bot: member_body(BOT, &[BOT_ROLE], true),
            missing_actor: false,
        }
    }
}

impl RecentFacts {
    fn respond(&self, method: &str, path: &str) -> (u16, String) {
        if method == "POST" && path.ends_with("/callback") {
            return (200, r#"{"id":"99"}"#.to_owned());
        }
        if method == "PATCH" && path.ends_with("/messages/@original") {
            return (200, r#"{"id":"99"}"#.to_owned());
        }
        if method != "GET" {
            return (404, "{}".to_owned());
        }
        if path.ends_with("/users/@me") {
            let body = serde_json::to_value(user(BOT, true)).expect("bot identity");
            return (200, body.to_string());
        }
        if path == format!("/api/v10/guilds/{GUILD_S}") {
            return (200, self.guild.to_string());
        }
        if path.ends_with(&format!("/members/{ACTOR}")) {
            if self.missing_actor {
                return (
                    404,
                    r#"{"code":10007,"message":"unknown member"}"#.to_owned(),
                );
            }
            return (200, self.actor.to_string());
        }
        if path.ends_with(&format!("/members/{BOT}")) {
            return (200, self.bot.to_string());
        }
        (404, "{}".to_owned())
    }
}

struct RecentRest {
    requests: Arc<Mutex<Vec<RestRequest>>>,
    origin: String,
    task: JoinHandle<()>,
}

impl RecentRest {
    async fn start(facts: RecentFacts) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock listener");
        let origin = format!("http://{}", listener.local_addr().expect("mock address"));
        let facts = Arc::new(Mutex::new(facts));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (state, recorded) = (facts.clone(), requests.clone());
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (state, recorded) = (state.clone(), recorded.clone());
                tokio::spawn(async move {
                    let Some((method, path, body)) = read_rest_request(&mut stream).await else {
                        return;
                    };
                    let (status, text) = state.lock().expect("facts").respond(&method, &path);
                    recorded.lock().expect("requests").push(RestRequest {
                        method,
                        path,
                        body,
                        received_at: std::time::Instant::now(),
                    });
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Internal Server Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        text.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(text.as_bytes()).await;
                });
            }
        });
        Self {
            requests,
            origin,
            task,
        }
    }

    fn requests(&self) -> Vec<RestRequest> {
        self.requests.lock().expect("recorded").clone()
    }
}

impl Drop for RecentRest {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("explicit disposable test bootstrap");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("authorized disposable database, never a credential fallback")
}

async fn table_count(pool: &PgPool, table: &str) -> i64 {
    assert!(
        [
            "moderation_audit",
            "moderation_warnings",
            "moderation_idempotency",
            "moderation_scheduled_unbans",
            "moderation_member_bans",
            "moderation_channel_executions",
            "moderation_lockdowns",
        ]
        .contains(&table),
        "bounded snapshot table"
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(pool)
        .await
        .expect("snapshot count")
}

async fn snapshot(pool: &PgPool) -> Vec<i64> {
    let mut out = Vec::new();
    for table in [
        "moderation_audit",
        "moderation_warnings",
        "moderation_idempotency",
        "moderation_scheduled_unbans",
        "moderation_member_bans",
        "moderation_channel_executions",
        "moderation_lockdowns",
    ] {
        out.push(table_count(pool, table).await);
    }
    out
}

struct AuditSeed<'a> {
    request_id: &'a str,
    guild_id: &'a str,
    actor_id: &'a str,
    action: &'a str,
    target_id: Option<&'a str>,
    reason: &'a str,
    outcome: &'a str,
    created_at: &'a str,
}

async fn seed_audit(pool: &PgPool, seed: AuditSeed<'_>) {
    sqlx::query(
        "INSERT INTO moderation_audit
         (request_id, guild_id, actor_id, action, target_id, channel_id, reason,
          outcome, idempotency_key, metadata_json, created_at)
         VALUES ($1, $2, $3, $4, $5, NULL, $6, $7, $8, '{}', $9::text::timestamptz)",
    )
    .bind(seed.request_id)
    .bind(seed.guild_id)
    .bind(seed.actor_id)
    .bind(seed.action)
    .bind(seed.target_id)
    .bind(seed.reason)
    .bind(seed.outcome)
    .bind(format!("idem-{}", seed.request_id))
    .bind(seed.created_at)
    .execute(pool)
    .await
    .expect("seed audit ledger");
}

fn staff_interaction(options: Vec<CommandDataOption>) -> Interaction {
    let mut interaction = slash(COMMAND, Some(CHANNEL), options);
    interaction.member.as_mut().expect("actor").permissions = Some(Permissions::MODERATE_MEMBERS);
    interaction.member.as_mut().expect("actor").user = Some(user(ACTOR, false));
    interaction
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Unwrap the one ephemeral completion. Fails RED with the missing command's
/// name when the router still answers unknown.
fn recent_completion(requests: &[RestRequest]) -> serde_json::Value {
    let callbacks: Vec<_> = requests
        .iter()
        .filter(|r| r.path.ends_with("/callback"))
        .collect();
    assert_eq!(
        callbacks.len(),
        1,
        "one initial acknowledgement: {requests:?}"
    );
    assert_eq!(callbacks[0].method, "POST");
    let initial: Value = serde_json::from_slice(&callbacks[0].body).expect("callback JSON");
    if initial["type"] == 4 {
        assert_eq!(requests.len(), 1, "immediate reply is the only response");
        let data = initial["data"].clone();
        assert_eq!(data["flags"], 64, "every reply is ephemeral");
        assert_eq!(data["allowed_mentions"]["parse"], json!([]));
        let content = data["content"].as_str().unwrap_or("");
        assert!(
            !content.contains(UNKNOWN_REPLY),
            "RED: /{COMMAND} is not routed yet (unknown-command reply)"
        );
        return data;
    }
    assert_eq!(initial["type"], 5, "deferred read lifecycle");
    assert_eq!(initial["data"]["flags"], 64, "defer stays ephemeral");
    let edits: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "PATCH" && r.path.ends_with("/messages/@original"))
        .collect();
    assert_eq!(edits.len(), 1, "one completion edit: {requests:?}");
    let body: Value = serde_json::from_slice(&edits[0].body).expect("completion JSON");
    assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    let content = body["content"].as_str().unwrap_or("");
    assert!(
        content.encode_utf16().count() <= 2000,
        "entire response fits the Discord budget"
    );
    assert!(
        !content.contains(UNKNOWN_REPLY),
        "RED: /{COMMAND} is not routed yet (unknown-command completion)"
    );
    body
}

fn recent_content(requests: &[RestRequest]) -> String {
    recent_completion(requests)["content"]
        .as_str()
        .expect("human-readable reply")
        .to_owned()
}

fn ledger_header(content: &str) {
    for token in ["saved", "ledger"] {
        assert!(
            contains_ci(content, token),
            "saved-ledger label names {token}: {content}"
        );
    }
    assert!(
        contains_ci(content, "not live") || contains_ci(content, "not verified"),
        "rows are not live-verified Discord state: {content}"
    );
}

async fn dispatch_recent(
    pool: PgPool,
    rest: &RecentRest,
    interaction: Interaction,
) -> Vec<RestRequest> {
    let member = MemberRuntime::for_test(pool.clone(), GUILD_S);
    let runtime = CommandRuntime::new_with_member(
        pool,
        executor_at(rest.origin.clone()),
        router_with_commands(member_gates()),
        GUILD,
        true,
        member,
    );
    let seen = rest.requests().len();
    runtime.on_interaction(&interaction).await;
    rest.requests().split_off(seen)
}

#[tokio::test]
async fn moderation_recent_orders_same_time_ties_by_stable_identity() {
    let db = database().await;
    let pool = db.pool().clone();
    for request in ["req-tie-c", "req-tie-a", "req-tie-b"] {
        seed_audit(
            &pool,
            AuditSeed {
                request_id: request,
                guild_id: GUILD_S,
                actor_id: "88",
                action: "moderation.kick",
                target_id: Some("3333"),
                reason: "same instant",
                outcome: "kicked",
                created_at: "2026-10-11T00:00:00+00:00",
            },
        )
        .await;
    }
    let rest = RecentRest::start(RecentFacts::default()).await;
    let requests = dispatch_recent(pool.clone(), &rest, staff_interaction(Vec::new())).await;
    let snapshot_after = snapshot(&pool).await;
    db.close().await.expect("drop owned fixture");
    assert_eq!(snapshot_after[0], 3, "ordering probe reads without writing");
    let content = recent_content(&requests);
    ledger_header(&content);
    let pos = |marker: &str| content.find(marker).expect("tied row renders");
    assert!(
        pos("req-tie-a") < pos("req-tie-b") && pos("req-tie-b") < pos("req-tie-c"),
        "ties break by request identity, never insertion order: {content}"
    );
}
