//! Protected RED-first acceptance for strict giveaway management decoding.
//! Exercises the existing routed runtime, not a proposed decoder API. The
//! paired implementation must preserve this file. No real Discord traffic.
//!
//! Breaks caught: first/last-match duplicate selection, alias precedence,
//! ignored unknown/list fields, malformed optional defaults, pre-validation
//! store acquisition and lifecycle effects, unsafe refusal text, lost ACK or
//! authorization ownership, and regressions to valid aliases/entry buttons.
#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::{postgres::PgPoolOptions, PgPool};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tracing::instrument::WithSubscriber;
use twilight_model::application::interaction::Interaction;
use two_bot_core::{commands::PERM_MANAGE_GUILD, ClassifierConfig, InteractionRouter, RouterGates};
use two_bot_discord::{interactions::InteractionRuntime, ActionExecutor};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1550102030405060701";
const CHANNEL: &str = "1550102030405060702";
const ACTOR: &str = "1550102030405060711";
const ROLE: &str = "1550102030405060731";
const OTHER_ROLE: &str = "1550102030405060732";
const TARGET: &str = "options_target";
const OTHER_TARGET: &str = "options_other";
const SENTINEL: &str =
    "synthetic-option-sentinel @everyone <@1550102030405060711> SELECT prize FROM private_fixture";
const SUBCOMMANDS: [&str; 8] = [
    "create", "list", "cancel", "end", "pause", "resume", "extend", "reroll",
];

fn gates(enabled: bool) -> RouterGates {
    RouterGates {
        configured_guild: Some(GUILD.parse().expect("fixture guild")),
        scorecard: true,
        automations: enabled,
        announcements: enabled,
        moderation: true,
        voice: true,
        voice_assistant: true,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
    }
}

fn option(name: &str, kind: u8, value: Value) -> Value {
    json!({"name": name, "type": kind, "value": value})
}

fn create_options(alias: &str) -> Vec<Value> {
    vec![
        option("prize", 3, json!("Fixture prize")),
        option(alias, 4, json!(60)),
        option("winners", 4, json!(1)),
    ]
}

fn options(sub: &str) -> Vec<Value> {
    match sub {
        "create" => create_options("duration"),
        "list" => vec![],
        "extend" => vec![
            option("id", 3, json!(TARGET)),
            option("duration-minutes", 4, json!(60)),
        ],
        _ => vec![option("id", 3, json!(TARGET))],
    }
}

fn payload(sub: &str, children: Vec<Value>) -> Value {
    json!([{"name": sub, "type": 1, "options": children}])
}

fn slash(id: u64, permissions: u64, options: Value) -> Interaction {
    serde_json::from_value(json!({
        "application_id": "1111", "authorizing_integration_owners": {"0": GUILD},
        "id": id.to_string(), "token": "mock-options-token", "type": 2, "version": 1, "attachment_size_limit": 10485760,
        "guild_id": GUILD, "channel": {"id": CHANNEL, "type": 0},
        "member": {"permissions": permissions.to_string(), "roles": [],
            "deaf": false, "mute": false, "flags": 0,
            "user": {"id": ACTOR, "username": "fixture", "discriminator": "0"}},
        "data": {"id": "4444", "name": "giveaway", "type": 1, "options": options}
    }))
    .expect("decode fixture interaction with real Twilight types")
}

struct Fixture {
    db: TestDatabase,
    observed: PgPool,
    acquisitions: Arc<AtomicUsize>,
    rest: MockRest,
    runtime: InteractionRuntime,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("required disposable test bootstrap; this suite never skips without a DB");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("guarded disposable test database");
        let acquisitions = Arc::new(AtomicUsize::new(0));
        let reused = Arc::clone(&acquisitions);
        let connected = Arc::clone(&acquisitions);
        // Both new and reused connections are observable. No source/store seam
        // is replaced: every real SQLx store access must acquire a connection.
        // No minimum means no background replenishment can increment the spy.
        let observed = PgPoolOptions::new()
            .min_connections(0)
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .before_acquire(move |_, _| {
                reused.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(true) })
            })
            .after_connect(move |_, _| {
                connected.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            })
            .connect_with(db.pool().connect_options().as_ref().clone())
            .await
            .expect("observed pool confined to the guarded fixture database");
        let rest = MockRest::with_responder(|request: &RestRequest| {
            if request.path.contains("/interactions/") {
                ScriptedResponse::status(204)
            } else if request.path.contains("/members/") {
                ScriptedResponse::json(200, json!({"user": {"id": ACTOR}, "roles": []}))
            } else {
                ScriptedResponse::json(200, json!({"id": "99"}))
            }
        })
        .await;
        let runtime = Self::runtime(&observed, &rest, true);
        Self {
            db,
            observed,
            acquisitions,
            rest,
            runtime,
        }
    }

    fn runtime(pool: &PgPool, rest: &MockRest, enabled: bool) -> InteractionRuntime {
        InteractionRuntime::with_router(
            InteractionRouter::new(gates(enabled)),
            pool.clone(),
            ActionExecutor::with_proxy("mock-not-a-credential".into(), Some(rest.origin()))
                .expect("loopback executor"),
            0,
            ClassifierConfig::default(),
        )
    }

    async fn seed(&self) {
        // Only this owned disposable fixture is reset; never a bootstrap or
        // application database. Two distinguishable rows expose winner-picking.
        sqlx::raw_sql("DELETE FROM giveaway_draws; DELETE FROM giveaway_entries; DELETE FROM giveaways; DELETE FROM automation_audit_log;")
            .execute(self.db.pool()).await.expect("reset owned fixture");
        for id in [TARGET, OTHER_TARGET] {
            sqlx::query("INSERT INTO giveaways (guild_id,id,prize,channel_id,message_id,created_by,winners_count,ends_at,status,requirements_json,max_entries,draw_nonce,created_at,updated_at) VALUES ($1,$2,'Fixture prize',$3,'99',$4,1,now()+interval '1 hour','open','{}',100,$5,now(),now())")
                .bind(GUILD).bind(id).bind(CHANNEL).bind(ACTOR)
                .bind(two_bot_core::giveaway::mint_draw_nonce())
                .execute(self.db.pool()).await.expect("seed giveaway");
        }
    }

    async fn snapshot(&self) -> Value {
        sqlx::query_scalar("SELECT jsonb_build_object('giveaways',(SELECT coalesce(jsonb_agg(to_jsonb(g) ORDER BY id),'[]'::jsonb) FROM giveaways g),'entries',(SELECT coalesce(jsonb_agg(to_jsonb(e) ORDER BY giveaway_id,user_id),'[]'::jsonb) FROM giveaway_entries e),'draws',(SELECT coalesce(jsonb_agg(to_jsonb(d) ORDER BY giveaway_id,draw_no),'[]'::jsonb) FROM giveaway_draws d),'audit',(SELECT coalesce(jsonb_agg(to_jsonb(a) ORDER BY id),'[]'::jsonb) FROM automation_audit_log a))")
            .fetch_one(self.db.pool()).await.expect("snapshot persistent effects")
    }

    async fn close(self) {
        self.observed.close().await;
        self.rest.shutdown().await;
        self.db.close().await.expect("drop disposable fixture");
    }
}

// Allows either an immediate private callback or private defer + one edit.
// Does not pin decoder layout, exact copy, or a particular refusal enum.
fn reply_contract(requests: &[RestRequest]) -> Result<String, String> {
    let mut callbacks = 0;
    let mut private = false;
    let mut texts = Vec::new();
    for request in requests {
        let body: Value = serde_json::from_slice(&request.body).map_err(|_| "non-JSON reply")?;
        let data = if request.method == "POST" && request.path.contains("/interactions/") {
            callbacks += 1;
            let kind = body["type"].as_u64().ok_or("callback type missing")?;
            if kind != 4 && kind != 5 {
                return Err("unexpected ACK type".into());
            }
            private = body["data"]["flags"].as_u64().unwrap_or(0) & 64 != 0;
            if !private {
                return Err("public ACK".into());
            }
            &body["data"]
        } else if request.method == "PATCH"
            && request.path.contains("/webhooks/")
            && (request.path.ends_with("/@original") || request.path.ends_with("/%40original"))
        {
            if !private {
                return Err("edit without private ACK".into());
            }
            &body
        } else {
            return Err(format!(
                "non-reply REST effect: {} {}",
                request.method, request.path
            ));
        };
        if let Some(text) = data["content"].as_str().filter(|text| !text.is_empty()) {
            let mentions = &data["allowed_mentions"];
            if mentions["parse"]
                .as_array()
                .is_none_or(|values| !values.is_empty())
                || mentions["users"]
                    .as_array()
                    .is_some_and(|values| !values.is_empty())
                || mentions["roles"]
                    .as_array()
                    .is_some_and(|values| !values.is_empty())
                || mentions["replied_user"].as_bool() == Some(true)
            {
                return Err("reply permits mentions".into());
            }
            if text.encode_utf16().count() > 2000 {
                return Err("unbounded reply".into());
            }
            for forbidden in [
                "synthetic-option-sentinel",
                "SELECT prize",
                "private_fixture",
                "@everyone",
                ROLE,
                OTHER_ROLE,
            ] {
                if text.contains(forbidden) {
                    return Err("submitted/private value echoed".into());
                }
            }
            texts.push(text.to_owned());
        }
    }
    if callbacks != 1 || texts.len() != 1 {
        return Err(format!(
            "expected one ACK and one final reply; got {callbacks}/{}",
            texts.len()
        ));
    }
    Ok(texts.remove(0))
}

struct Case {
    label: String,
    payload: Value,
    repair_option: &'static str,
}

impl Case {
    fn new(sub: &str, label: &str, children: Vec<Value>, repair_option: &'static str) -> Self {
        Self {
            label: format!("{sub}/{label}"),
            payload: payload(sub, children),
            repair_option,
        }
    }
}

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("captured log")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn malformed_cases(cases: Vec<Case>) {
    let fixture = Fixture::new().await;
    let mut failures = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        fixture.seed().await;
        let before = fixture.snapshot().await;
        let rest_before = fixture.rest.requests().len();
        fixture.acquisitions.store(0, Ordering::SeqCst);
        let logs = CapturedLog::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        let handled = fixture
            .runtime
            .handle(&slash(
                20000 + index as u64,
                PERM_MANAGE_GUILD,
                case.payload.clone(),
            ))
            .with_subscriber(subscriber)
            .await;
        let acquisitions = fixture.acquisitions.load(Ordering::SeqCst);
        let after = fixture.snapshot().await;
        let requests = fixture.rest.requests();
        let reply = reply_contract(&requests[rest_before..]);
        let mut reasons = Vec::new();
        let captured = logs.0.lock().expect("captured log");
        let captured = String::from_utf8_lossy(&captured);
        for forbidden in [
            "synthetic-option-sentinel",
            "SELECT prize",
            "private_fixture",
            ROLE,
            OTHER_ROLE,
        ] {
            if captured.contains(forbidden) {
                reasons.push("untrusted input leaked into logs".into());
            }
        }
        if !matches!(handled, Ok(true)) {
            reasons.push("dispatch did not own interaction".to_owned());
        }
        if acquisitions != 0 {
            reasons.push(format!(
                "store acquired {acquisitions} connection(s) before refusal"
            ));
        }
        if after != before {
            reasons.push("persistent giveaway/entry/draw/audit state changed".to_owned());
        }
        match reply {
            Err(reason) => reasons.push(reason),
            Ok(text) => {
                let lower = text.to_lowercase();
                if !lower.contains(case.repair_option) {
                    reasons.push(format!(
                        "refusal does not name supported repair option {}",
                        case.repair_option
                    ));
                }
                if ![
                    "remove", "provide", "use ", "choose", "supply", "specify", "include",
                    "select", "enter", "re-run", "rerun", "pick ",
                ]
                .iter()
                .any(|verb| lower.contains(verb))
                {
                    reasons.push("refusal lacks concrete repair action".into());
                }
                if lower.contains("try again later") {
                    reasons.push("decode error became a store-outage reply".into());
                }
            }
        }
        if !reasons.is_empty() {
            failures.push(format!("{}: {}", case.label, reasons.join("; ")));
        }
    }
    let count = cases.len();
    fixture.close().await;
    assert!(
        failures.is_empty(),
        "{} of {count} malformed cases violated strict decoding:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn every_management_branch_rejects_unknown_options_before_store_or_lifecycle() {
    malformed_cases(
        SUBCOMMANDS
            .iter()
            .map(|sub| {
                let mut children = options(sub);
                children.push(option(SENTINEL, 3, json!(SENTINEL)));
                Case::new(sub, "unknown-field", children, "giveaway")
            })
            .collect(),
    )
    .await;
}

#[tokio::test]
async fn valid_lifecycle_commands_and_each_extend_alias_still_execute() {
    let fixture = Fixture::new().await;
    for (index, sub) in [
        "list", "cancel", "end", "pause", "resume", "extend", "reroll",
    ]
    .iter()
    .enumerate()
    {
        fixture.seed().await;
        if *sub == "resume" {
            sqlx::query("UPDATE giveaways SET status='paused',paused_at=now()-interval '10 seconds' WHERE id=$1")
                .bind(TARGET).execute(fixture.db.pool()).await.expect("paused control");
        }
        if *sub == "reroll" {
            assert!(fixture
                .runtime
                .handle(&slash(
                    31000,
                    PERM_MANAGE_GUILD,
                    payload("end", options("end"))
                ))
                .await
                .expect("draw setup"));
        }
        let before = fixture.rest.requests().len();
        fixture.acquisitions.store(0, Ordering::SeqCst);
        assert!(fixture
            .runtime
            .handle(&slash(
                32000 + index as u64,
                PERM_MANAGE_GUILD,
                payload(sub, options(sub))
            ))
            .await
            .expect("valid dispatch"));
        assert!(
            fixture.acquisitions.load(Ordering::SeqCst) > 0,
            "valid {sub} must reach the real store"
        );
        let snapshot = fixture.snapshot().await;
        let row = snapshot["giveaways"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["id"] == TARGET)
            .expect("target");
        match *sub {
            "list" => {
                let requests = fixture.rest.requests();
                assert!(reply_contract(&requests[before..])
                    .expect("private list")
                    .contains(TARGET));
            }
            "cancel" => assert_eq!(row["status"], "cancelled"),
            "pause" => assert_eq!(row["status"], "paused"),
            "resume" => assert_eq!(row["status"], "open"),
            "end" | "reroll" => {
                assert_eq!(row["status"], "drawn");
                assert_eq!(
                    snapshot["draws"].as_array().expect("draws").len(),
                    if *sub == "reroll" { 2 } else { 1 }
                );
            }
            "extend" => {
                let seconds: i64 = sqlx::query_scalar("SELECT extract(epoch FROM ends_at-created_at)::bigint FROM giveaways WHERE id=$1")
                    .bind(TARGET).fetch_one(fixture.db.pool()).await.expect("extended deadline");
                assert_eq!(seconds, 7200);
            }
            _ => unreachable!(),
        }
    }
    for alias in ["duration", "duration-minutes"] {
        fixture.seed().await;
        let children = vec![option("id", 3, json!(TARGET)), option(alias, 4, json!(1))];
        assert!(fixture
            .runtime
            .handle(&slash(
                33000,
                PERM_MANAGE_GUILD,
                payload("extend", children)
            ))
            .await
            .expect("extend alias"));
        let seconds: i64 = sqlx::query_scalar(
            "SELECT extract(epoch FROM ends_at-created_at)::bigint FROM giveaways WHERE id=$1",
        )
        .bind(TARGET)
        .fetch_one(fixture.db.pool())
        .await
        .expect("deadline");
        assert_eq!(seconds, 3660, "single {alias} remains compatible");
    }
    fixture.close().await;
}

#[tokio::test]
async fn permission_gate_foreign_guild_and_failed_ack_never_execute_management() {
    let fixture = Fixture::new().await;
    fixture.seed().await;
    let snapshot = fixture.snapshot().await;
    for (index, sub) in SUBCOMMANDS.iter().enumerate() {
        let before = fixture.rest.requests().len();
        fixture.acquisitions.store(0, Ordering::SeqCst);
        assert!(fixture
            .runtime
            .handle(&slash(34000 + index as u64, 0, payload(sub, options(sub))))
            .await
            .expect("denial owned"));
        assert_eq!(fixture.acquisitions.load(Ordering::SeqCst), 0);
        let requests = fixture.rest.requests();
        let refusal = reply_contract(&requests[before..]).expect("one private permission refusal");
        assert!(refusal.to_lowercase().contains("permission"));
    }
    let disabled = Fixture::runtime(&fixture.observed, &fixture.rest, false);
    fixture.acquisitions.store(0, Ordering::SeqCst);
    assert!(disabled
        .handle(&slash(
            35000,
            PERM_MANAGE_GUILD,
            payload("create", options("create"))
        ))
        .await
        .expect("disabled gate"));
    assert_eq!(fixture.acquisitions.load(Ordering::SeqCst), 0);
    let mut foreign = slash(
        35001,
        PERM_MANAGE_GUILD,
        payload("cancel", options("cancel")),
    );
    foreign.guild_id = Some(twilight_model::id::Id::new(9999));
    let before = fixture.rest.requests().len();
    assert!(!fixture
        .runtime
        .handle(&foreign)
        .await
        .expect("foreign ignored"));
    assert_eq!(fixture.rest.requests().len(), before);
    assert_eq!(fixture.snapshot().await, snapshot);
    let failed = MockRest::start(vec![], ScriptedResponse::status(400)).await;
    let runtime = Fixture::runtime(&fixture.observed, &failed, true);
    fixture.acquisitions.store(0, Ordering::SeqCst);
    assert!(runtime
        .handle(&slash(
            35002,
            PERM_MANAGE_GUILD,
            payload("cancel", options("cancel"))
        ))
        .await
        .expect("failed ACK owned"));
    assert_eq!(fixture.acquisitions.load(Ordering::SeqCst), 0);
    assert_eq!(failed.requests().len(), 1);
    assert_eq!(fixture.snapshot().await, snapshot);
    failed.shutdown().await;
    fixture.close().await;
}

#[tokio::test]
async fn a_single_typed_reroll_user_is_not_rejected_as_ambiguous() {
    let fixture = Fixture::new().await;
    fixture.seed().await;
    for user in [ACTOR, OTHER_ROLE] {
        sqlx::query("INSERT INTO giveaway_entries (guild_id,giveaway_id,user_id,weight,entered_at) VALUES ($1,$2,$3,1,now())")
            .bind(GUILD).bind(TARGET).bind(user).execute(fixture.db.pool()).await.expect("eligible fixture member");
    }
    assert!(fixture
        .runtime
        .handle(&slash(
            39000,
            PERM_MANAGE_GUILD,
            payload("end", options("end"))
        ))
        .await
        .expect("initial draw"));
    let winners: Value = sqlx::query_scalar(
        "SELECT winner_ids FROM giveaway_draws WHERE giveaway_id=$1 AND draw_no=0",
    )
    .bind(TARGET)
    .fetch_one(fixture.db.pool())
    .await
    .expect("draw winners");
    let winner = winners[0].as_str().expect("one winner");
    let mut children = options("reroll");
    children.push(option("user", 6, json!(winner)));
    assert!(fixture
        .runtime
        .handle(&slash(
            39001,
            PERM_MANAGE_GUILD,
            payload("reroll", children)
        ))
        .await
        .expect("targeted reroll"));
    let (kind, replacements): (String, Value) = sqlx::query_as(
        "SELECT reroll_kind,winner_ids FROM giveaway_draws WHERE giveaway_id=$1 AND draw_no=1",
    )
    .bind(TARGET)
    .fetch_one(fixture.db.pool())
    .await
    .expect("new immutable round");
    assert_eq!(kind, format!("single:{winner}"));
    assert_eq!(replacements.as_array().expect("winners").len(), 1);
    assert_ne!(replacements[0], json!(winner));
    fixture.close().await;
}
