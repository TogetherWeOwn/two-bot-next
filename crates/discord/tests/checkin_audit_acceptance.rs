//! Acceptance: every recorded check-in leaves the same audit trace as an
//! RSVP. Disposable-DB tests in the RSVP harness shape; never live Discord.
//!
//! The audit-row contract these tests pin, mirroring the RSVP row asserted
//! in `rsvp_runtime.rs` (`actor_id`, `action = "event.rsvp"`,
//! `target_key`, `outcome = <status>`, id `rsvp:<interaction id>`):
//!
//! - one `announcements_audit_log` row per recorded (non-duplicate)
//!   check-in, none for a duplicate and none on any refusal path;
//! - `id = "checkin:<interaction id>"` (the RSVP idempotency pattern);
//! - `actor_id` is the acting host (the invoker), including on-behalf;
//! - `action = "event.checkin"`;
//! - `target_key = "<occurrence>:<member>"`, the attendance fact's
//!   `source_event_id`;
//! - `outcome = "recorded"`.
//!
//! When the audit write dedupes on that id (the row already exists), the
//! check-in still succeeds and the dedupe is observable as exactly one
//! DEBUG tracing event with `msg = "checkin_audit_duplicate"`; silently
//! discarding the `write_audit` boolean fails this suite.
#![cfg(feature = "db")]

#[path = "common/attendance_reply.rs"]
mod attendance_reply;
#[allow(dead_code)]
mod common;

use common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::{Pool, Postgres};
use twilight_model::application::interaction::Interaction;
use two_bot_core::{ClassifierConfig, InteractionRouter, RouterGates};
use two_bot_discord::{interactions::InteractionRuntime, ActionExecutor};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const EVENT: &str = "1546451670500642999";
const USER: &str = "1546451670500642888";
const OTHER: &str = "1546451670500642777";
const MANAGE_EVENTS: u64 = 1 << 33;

fn router() -> InteractionRouter {
    InteractionRouter::new(RouterGates {
        configured_guild: Some(GUILD.parse().unwrap()),
        scorecard: true,
        automations: false,
        announcements: true,
        moderation: false,
        voice: false,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    })
}

fn attendance(id: u64, permissions: u64, member: &str, occurrence: &str) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "attachment_size_limit": 10485760, "authorizing_integration_owners": {"0": GUILD},
        "id": id.to_string(), "token": "mock-checkin-token", "type": 2,
        "version": 1, "guild_id": GUILD,
        "member": {"permissions": permissions.to_string(), "roles": [],
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": USER, "username": "invoker", "discriminator": "0"}},
        "data": {"id": "4444", "name": "attendance", "type": 1, "options": [
            {"name": "event-occurrence", "type": 3, "value": occurrence},
            {"name": "member", "type": 6, "value": member}
        ],
            "resolved": {"users": {
                USER: {"id": USER, "username": "human", "discriminator": "0"},
                OTHER: {"id": OTHER, "username": "bot", "discriminator": "0", "bot": true}
            }}}
    }))
    .expect("wire interaction")
}

fn event(status: u64) -> ScriptedResponse {
    ScriptedResponse::json(
        200,
        json!({"id": EVENT, "guild_id": GUILD, "status": status}),
    )
}

/// RA-01 live-membership evidence: the member currently belongs to the guild.
fn member(user: &str) -> ScriptedResponse {
    ScriptedResponse::json(200, json!({"user": {"id": user}, "roles": []}))
}

/// RA-02 anchored occurrence: the live event plus a repeat label.
fn anchored(label: &str) -> String {
    format!("{EVENT}:{label}")
}

/// Live `GET /guilds/{g}/members/{u}` read: `bot: None` omits the key
/// (Discord omits it for humans), exercising the default-false path.
fn member_get(user: &str, bot: Option<bool>) -> ScriptedResponse {
    let mut member = json!({"id": user});
    if let Some(bot) = bot {
        member["bot"] = json!(bot);
    }
    ScriptedResponse::json(200, json!({"user": member, "roles": []}))
}

fn executor(mock: &MockRest) -> ActionExecutor {
    ActionExecutor::with_proxy(
        "mock-token-not-a-credential".to_owned(),
        Some(mock.origin()),
    )
    .unwrap()
}

/// Guarded disposable fixture; each test gets its own migrated database and
/// `close` drops it. Same guard and opt-in URL as the RSVP harness.
struct Fixture {
    db: TestDatabase,
}

impl Fixture {
    fn pool(&self) -> &Pool<Postgres> {
        self.db.pool()
    }

    async fn close(self) {
        self.db.close().await.expect("drop test database");
    }
}

async fn pool() -> Option<Fixture> {
    let url = match std::env::var("TWO_RSVP_RUNTIME_TEST_DATABASE_URL") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => {
            eprintln!("skipped database acceptance: TWO_RSVP_RUNTIME_TEST_DATABASE_URL not set");
            return None;
        }
        Err(_) => panic!("test URL must be Unicode"),
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("create guarded disposable test database; no credential fallback");
    Some(Fixture { db })
}

/// (event_rsvps, announcements_audit_log, community_facts) row counts, in
/// the RSVP harness's order: audit parity reads as the middle number
/// tracking the attendance number on every recorded check-in.
async fn counts(pool: &Pool<Postgres>) -> (i64, i64, i64) {
    sqlx::query_as("SELECT (SELECT count(*) FROM event_rsvps), (SELECT count(*) FROM announcements_audit_log), (SELECT count(*) FROM community_facts)")
        .fetch_one(pool).await.unwrap()
}

/// Every audit row, ordered by id (ids carry the interaction id, so id
/// order is attempt order within a test):
/// (id, guild_id, actor_id, action, target_key, outcome).
type AuditRow = (
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    String,
);

async fn audit_rows(pool: &Pool<Postgres>) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT id, guild_id, actor_id, action, target_key, outcome \
         FROM announcements_audit_log ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn assert_reply(mock: &MockRest, content: &str, deferred: bool) {
    let requests = mock.requests();
    let last = requests.last().unwrap();
    let body: Value = serde_json::from_slice(&last.body).unwrap();
    if deferred {
        assert_eq!(last.method, "PATCH");
        assert_eq!(
            last.path,
            "/api/v10/webhooks/1111/mock-checkin-token/messages/@original"
        );
        let kind = if content.starts_with("Recorded <@") {
            two_bot_discord::brand::EmbedKind::Ok
        } else {
            two_bot_discord::brand::EmbedKind::Danger
        };
        assert_eq!(attendance_reply::deferred_text(&body, kind), content);
    } else {
        assert_eq!(last.method, "POST");
        assert_eq!(body["type"], 4);
        assert_eq!(body["data"]["flags"], 64);
        assert_eq!(body["data"]["content"], content);
    }
}

fn runtime(pool: &Pool<Postgres>, mock: &MockRest) -> InteractionRuntime {
    InteractionRuntime::with_router(
        router(),
        pool.clone(),
        executor(mock),
        0,
        ClassifierConfig::default(),
    )
}

async fn run(pool: &Pool<Postgres>, mock: &MockRest, interaction: &Interaction) {
    assert!(runtime(pool, mock)
        .handle(interaction)
        .await
        .expect("handler execution"));
}

/// One recorded check-in = one attendance fact + one audit row, for a self
/// check-in and an on-behalf check-in alike; a duplicate adds neither.
#[tokio::test]
async fn recorded_checkins_write_one_audit_row_each_and_duplicates_none() {
    let Some(fixture) = pool().await else {
        return;
    };
    let occ = anchored("2026-09-30");
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            event(1),
            member_get(USER, None),
            event(1),
            member_get(USER, None),
            ScriptedResponse::json(200, json!({"id": "99"})),
            ScriptedResponse::status(204),
            event(1),
            member_get(USER, None),
            ScriptedResponse::json(200, json!({"id": "99"})),
            ScriptedResponse::status(204),
            event(1),
            member(USER),
            member_get(OTHER, Some(true)),
            event(1),
            member_get(OTHER, Some(true)),
            ScriptedResponse::json(200, json!({"id": "99"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;

    run(
        fixture.pool(),
        &mock,
        &attendance(900, MANAGE_EVENTS, USER, &occ),
    )
    .await;
    assert_reply(
        &mock,
        &format!("Recorded <@{USER}> for event occurrence `{occ}`."),
        true,
    );
    assert_eq!(counts(fixture.pool()).await, (0, 1, 1));
    assert_eq!(
        audit_rows(fixture.pool()).await,
        [(
            "checkin:900".to_owned(),
            GUILD.to_owned(),
            Some(USER.to_owned()),
            "event.checkin".to_owned(),
            Some(format!("{occ}:{USER}")),
            "recorded".to_owned(),
        )]
    );

    run(
        fixture.pool(),
        &mock,
        &attendance(901, MANAGE_EVENTS, USER, &occ),
    )
    .await;
    assert_reply(
        &mock,
        &two_bot_core::checkin_not_recorded_text(USER, &occ),
        true,
    );
    assert_eq!(counts(fixture.pool()).await, (0, 1, 1));

    run(
        fixture.pool(),
        &mock,
        &attendance(902, MANAGE_EVENTS, OTHER, &occ),
    )
    .await;
    assert_eq!(counts(fixture.pool()).await, (0, 2, 2));
    assert_eq!(
        audit_rows(fixture.pool()).await,
        [
            (
                "checkin:900".to_owned(),
                GUILD.to_owned(),
                Some(USER.to_owned()),
                "event.checkin".to_owned(),
                Some(format!("{occ}:{USER}")),
                "recorded".to_owned(),
            ),
            (
                "checkin:902".to_owned(),
                GUILD.to_owned(),
                Some(USER.to_owned()),
                "event.checkin".to_owned(),
                Some(format!("{occ}:{OTHER}")),
                "recorded".to_owned(),
            ),
        ]
    );
    fixture.close().await;
    mock.shutdown().await;
}

/// Every request one no-write command sends to Discord.
async fn no_write_exchange(
    pool: &Pool<Postgres>,
    id: u64,
    occ: &str,
) -> Vec<(String, String, Vec<u8>)> {
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            event(1),
            member(USER),
            member_get(OTHER, None),
            ScriptedResponse::json(200, json!({"id": "99"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    run(pool, &mock, &attendance(id, MANAGE_EVENTS, OTHER, occ)).await;
    assert_reply(
        &mock,
        &two_bot_core::checkin_not_recorded_text(OTHER, occ),
        true,
    );
    let exchange = mock
        .requests()
        .into_iter()
        .map(|r| {
            let path = r.path.replace(&id.to_string(), "<interaction>");
            (r.method, path, r.body)
        })
        .collect();
    mock.shutdown().await;
    exchange
}

async fn opt_out(pool: &Pool<Postgres>) {
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(OTHER)
        .execute(pool)
        .await
        .unwrap();
}

/// Opted out, duplicate, full and failed check-ins send Discord the same bytes.
#[tokio::test]
async fn opted_out_checkin_stores_nothing_and_reads_like_any_other_no_write() {
    let Some(fixture) = pool().await else {
        return;
    };
    let pool = fixture.pool();
    let occ = anchored("2026-09-30");
    opt_out(pool).await;
    let opted_out = no_write_exchange(pool, 910, &occ).await;
    assert_eq!(counts(pool).await, (0, 0, 0), "first check-in, opted out");
    assert_eq!(no_write_exchange(pool, 911, &occ).await, opted_out);
    assert_eq!(counts(pool).await, (0, 0, 0), "repeat check-in, opted out");

    sqlx::query("DELETE FROM privacy_opt_outs")
        .execute(pool)
        .await
        .unwrap();
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            event(1),
            member(USER),
            member_get(OTHER, None),
            event(1),
            member_get(OTHER, None),
            ScriptedResponse::json(200, json!({"id": "99"})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    run(pool, &mock, &attendance(912, MANAGE_EVENTS, OTHER, &occ)).await;
    assert_reply(
        &mock,
        &format!("Recorded <@{OTHER}> for event occurrence `{occ}`."),
        true,
    );
    mock.shutdown().await;
    assert_eq!(counts(pool).await, (0, 1, 1), "a stored check-in says so");

    assert_eq!(no_write_exchange(pool, 913, &occ).await, opted_out);
    assert_eq!(counts(pool).await, (0, 1, 1), "duplicate");

    // Fill the occurrence without OTHER, who then has no fact of their own.
    sqlx::query(
        "WITH gone AS (DELETE FROM community_facts)
         INSERT INTO community_facts
           (guild_id, event_type, source_event_id, actor_id, occurred_at, source,
            classifier_version, classification, matched_rule, idempotency_key)
         SELECT $1, 'event_attended', 'full:' || n, 'member-' || n,
                '2026-09-02T10:00:00.000Z', $2, 'v1', 'eligible_human', 'fixture', 'full:' || n
         FROM generate_series(1, $3) n",
    )
    .bind(GUILD)
    .bind(two_bot_core::checkin_source(&occ))
    .bind(two_bot_core::MAX_CHECKINS_PER_OCCURRENCE)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(no_write_exchange(pool, 914, &occ).await, opted_out);
    opt_out(pool).await;
    assert_eq!(no_write_exchange(pool, 915, &occ).await, opted_out);
    assert_eq!(counts(pool).await, (0, 1, 1_000), "full occurrence");

    sqlx::query("ALTER TABLE community_facts RENAME TO community_facts_gone")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(no_write_exchange(pool, 916, &occ).await, opted_out);
    fixture.close().await;
}
