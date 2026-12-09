//! Protected tests-only proposed-schedule contract. No implementation is supplied.
//! Breaks caught: preview falling through to create, minting IDs before validation,
//! repeat clock reads, offset/DST arithmetic, discarded metadata at the text cap,
//! unsafe rendering, lenient boolean decoding, and changing ordinary create audits.
//! The subject is the real handler; only clock, ID and store I/O are substituted.
//! Full CommandRuntime dispatch/private-defer controls live in the companion file.
#![cfg(test)]

extern crate self as two_bot_core;
extern crate two_bot_core as real_core;

pub use real_core::*;
#[path = "support/schedule_preview_spies.rs"]
mod spies;
pub use spies::{command_runtime, db_log, funnel, scheduled_store};
#[path = "../../discord/tests/common/mod.rs"]
pub mod discord_test_common;
#[allow(dead_code)]
#[path = "../src/schedule_runtime.rs"]
mod subject;

use discord_test_common::{MockRest, ScriptedResponse};
use serde_json::{json, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use twilight_model::application::interaction::{
    application_command::{CommandDataOption, CommandOptionValue},
    Interaction, InteractionData,
};
use two_bot_discord::ActionExecutor;

fn option(name: &str, value: CommandOptionValue) -> CommandDataOption {
    CommandDataOption {
        name: name.into(),
        value,
    }
}

fn invocation(options: Vec<CommandDataOption>) -> Interaction {
    let mut interaction: Interaction = serde_json::from_value(json!({
        "id":"7", "application_id":"1111", "type":2, "token":"preview-fixture",
        "attachment_size_limit":10485760,
        "guild_id":"2222", "channel_id":"3333",
        "channel":{"id":"3333","guild_id":"2222","type":0},
        "authorizing_integration_owners":{"0":"2222"},
        "data":{"id":"1","name":"schedule","type":1},
        "member":{"user":{"id":"88","username":"staff","discriminator":"0","avatar":null},
                  "roles":[],"deaf":false,"mute":false,"flags":0,"permissions":"32"}
    }))
    .expect("complete synthetic guild interaction");
    let Some(InteractionData::ApplicationCommand(data)) = &mut interaction.data else {
        panic!("fixture application command");
    };
    data.options = options;
    interaction
}

fn proposal(
    body: &str,
    minutes: Option<i64>,
    every: Option<i64>,
    preview: Option<bool>,
) -> Vec<CommandDataOption> {
    let mut options = vec![option("body", CommandOptionValue::String(body.into()))];
    if let Some(minutes) = minutes {
        options.push(option("in-minutes", CommandOptionValue::Integer(minutes)));
    }
    if let Some(every) = every {
        options.push(option("every-minutes", CommandOptionValue::Integer(every)));
    }
    if let Some(preview) = preview {
        options.push(option("preview", CommandOptionValue::Boolean(preview)));
    }
    options
}

async fn pool() -> sqlx::PgPool {
    // No URL, credential, DNS lookup or connect attempt. Any accidental direct
    // SQL bypass of the store spies fails immediately against this closed pool.
    let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
    pool.close().await;
    pool
}

async fn answer(options: Vec<CommandDataOption>) -> String {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let mock = MockRest::start(Vec::new(), ScriptedResponse::json(200, json!({"id":"99"}))).await;
    let executor = ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin()))
        .expect("loopback executor");
    subject::schedule_create(&pool().await, &executor, "2222", &invocation(options)).await;
    let requests = mock.requests();
    mock.shutdown().await;
    assert_eq!(requests.len(), 1, "only completion of the caller's private defer; no channel send, followup, lookup or execution: {requests:?}");
    assert_eq!(requests[0].method, "PATCH");
    assert!(requests[0].path.ends_with("/messages/@original"));
    let payload: Value = serde_json::from_slice(&requests[0].body).expect("reply payload");
    assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
    for key in ["users", "roles"] {
        assert!(payload["allowed_mentions"][key]
            .as_array()
            .is_none_or(Vec::is_empty));
    }
    let text = payload["content"]
        .as_str()
        .expect("text preview")
        .to_owned();
    assert!(text.encode_utf16().count() <= 2000, "bounded Discord reply");
    text
}

fn no_persistent_effects() {
    let trace = spies::snapshot();
    assert_eq!(
        trace.ids, 0,
        "preview must not mint even an unused persistent ID: {trace:?}"
    );
    assert!(
        trace.calls.is_empty(),
        "preview attempted store/audit/quota/queue I/O: {trace:?}"
    );
    assert!(trace.writes.is_empty() && trace.audits.is_empty());
}

fn preview(text: &str, iso: &str, timestamp: &str) {
    assert!(
        text.contains("Preview — not scheduled"),
        "missing explicit non-scheduled label: {text}"
    );
    assert!(
        text.contains("3333"),
        "show the invoking destination: {text}"
    );
    assert!(
        text.contains(iso),
        "show explicit canonical UTC, not local wall time: {text}"
    );
    assert!(
        text.contains(timestamp) || text.contains(&timestamp.replace(":F>", ":f>")),
        "Discord-local instant: {text}"
    );
    let lower = text.to_lowercase();
    assert!(
        lower.contains("creat")
            && (lower.contains("revalidat")
                || lower.contains("recheck")
                || lower.contains("check again")),
        "create must revalidate later: {text}"
    );
    assert!(
        (lower.contains("tim") || lower.contains("future"))
            && (lower.contains("availab") || lower.contains("capacity") || lower.contains("quota")),
        "disclose timing and availability can change: {text}"
    );
    for forbidden in [
        "acceptance-persistent-id-",
        "discord.com/channels/",
        "discordapp.com/channels/",
        "will be sent",
        "will be delivered",
        "scheduled successfully",
    ] {
        assert!(
            !lower.contains(forbidden),
            "no fabricated saved identity, active message link or delivery promise: {text}"
        );
    }
    no_persistent_effects();
    assert_eq!(
        spies::snapshot().clock_reads,
        1,
        "one frozen-now calculation"
    );
}

#[tokio::test]
async fn relative_preview_matches_create_body_and_due_under_one_frozen_clock() {
    spies::reset();
    let text = answer(proposal("team practice", Some(10), None, Some(true))).await;
    preview(&text, "2027-03-28T00:40:00.125Z", "<t:1806194400:F>");
    assert!(text.contains("team practice"));
    assert!(["one-off", "one-shot", "once"]
        .iter()
        .any(|word| text.to_lowercase().contains(word)));
    spies::rewind_clock();
    let created = answer(proposal("team practice", Some(10), None, None)).await;
    let trace = spies::snapshot();
    assert_eq!(trace.writes.len(), 1);
    assert_eq!(trace.writes[0].body, "team practice");
    assert_eq!(trace.writes[0].next_run_at, "2027-03-28T00:40:00.125Z");
    assert_eq!(trace.writes[0].interval_seconds, None);
    assert!(created.contains(&trace.writes[0].id));
}

#[tokio::test]
async fn invalid_preview_uses_create_validation_but_never_mints_or_audits() {
    let cases = [
        ("", Some(10), None, "Message body"),
        ("\u{200b}", Some(10), None, "Message body"),
        ("valid", None, None, "either"),
        ("valid", Some(0), None, "in-minutes"),
        ("valid", Some(525_601), None, "in-minutes"),
        ("valid", None, Some(59), "every-minutes"),
        ("valid", None, Some(525_601), "every-minutes"),
    ];
    for (body, minutes, every, correction) in cases {
        spies::reset();
        let text = answer(proposal(body, minutes, every, Some(true))).await;
        assert!(
            text.contains(correction),
            "specific shared validation: {text}"
        );
        no_persistent_effects();
    }
    for body in [
        "x".repeat(2001),
        "😀".repeat(1001),
        format!("{}@everyone", "x".repeat(1991)),
    ] {
        spies::reset();
        let text = answer(proposal(&body, Some(10), None, Some(true))).await;
        assert!(
            text.contains("Message body"),
            "UTF-16 and post-neutralization bounds: {text}"
        );
        no_persistent_effects();
    }
}

#[tokio::test]
async fn hostile_preview_is_rendered_as_data_and_never_executed() {
    spies::reset();
    let body = "@everyone @here <@123456789012345678> <@&223456789012345678> discord.gg/example /schedule-remove id:existing {{delete}}";
    let text = answer(proposal(body, Some(10), None, Some(true))).await;
    preview(&text, "2027-03-28T00:40:00.125Z", "<t:1806194400:F>");
    assert!(!text.contains("@everyone") && !text.contains("@here"));
    assert!(!text.to_lowercase().contains("discord.gg/"));
    assert!(
        text.contains("/schedule-remove") && text.contains("{{delete}}"),
        "render text without executing or interpolating it: {text}"
    );
}
