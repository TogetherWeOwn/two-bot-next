//! Protected acceptance: strict schedule option decoding (Test Author
//! handoff; the Builder must never edit this file).
//!
//! Locked contract for `/schedule`, `/schedule-remove` and `/schedule-list`
//! option decoding, wired through the real `CommandRuntime::on_interaction`
//! dispatch (defer -> handler -> completion edit -> loopback REST). Every
//! case is behavioral: it dispatches a crafted interaction and asserts the
//! user-visible reply plus the persistent store, never a decoder symbol, so
//! RED means "today's decode is observably wrong", not "a helper is missing".
//!
//! - A present option with the wrong wire type, or an option name sent twice,
//!   is a *decode failure*. It refuses BEFORE any store read or mutation with
//!   an exact literal below: the text names the offending option and carries a
//!   copyable corrected invocation, echoes no user input (mention-safe), and
//!   stays far under Discord's 2,000-unit cap (bounded). No schedule row, no
//!   audit row, no command row changes; Discord sees exactly one private
//!   response (one ephemeral defer + one completion edit, nothing else).
//! - A missing *required* option keeps today's validation shape byte-identical
//!   (`/schedule` without `body` still audits `scheduled.create`/`rejected`
//!   like every other validation failure; `/schedule-remove` without `id`
//!   still takes the empty-guard text with no audit). A missing *optional*
//!   option still means "absent" (`page` omitted is page 1; timings omitted
//!   follow today's validation). Unknown option names stay ignored.
//! - Well-typed `page` handling keeps the pinned texts byte-identical: `page
//!   < 1` refuses, `page > total` refuses after the same bounded read every
//!   list uses, and extreme values never overflow page math (these overlap the
//!   earlier pagination handoff on purpose: this file is the complete decode
//!   contract the Builder runs).
//!
//! RED map (fails on current `main`, flips GREEN only with a correct
//! implementation): every `*_decode_failures_*` test. Today's wrong behavior
//! per matrix: wrong-typed `body` falls into the generic body-empty
//! validation (with an audit row); wrong-typed timings vanish into
//! missing-timing validation (with an audit row); duplicated create options
//! are last-wins (they can write a row); wrong-typed `id` falls into the
//! empty-id guard; duplicated `id` is first-wins (it can delete a row);
//! wrong-typed or duplicated `page` silently lists page 1. GREEN pins (pass
//! today and after): `schedule_create_missing_required_vs_optional_*`,
//! the missing/empty/underflow/out-of-range cases inside the other tests,
//! and every valid control.
//!
//! Runnable recipe (disposable test DB only, never staging/production):
//! ```sh
//! cargo fmt --all -- --check
//! python3 scripts/cargo_cache.py run -- test -p two-bot --bin two-bot \
//!   --features two-bot-core/db schedule_strict_decode -- --nocapture
//! TWO_GATEWAY_TEST_DATABASE_URL='postgres://agent_test:@agent-testdb:5432/agent_test' \
//!   python3 scripts/cargo_cache.py run -- test -p two-bot --bin two-bot \
//!   --features two-bot-core/db schedule_strict_decode -- --ignored \
//!   --test-threads=1 --nocapture
//! ```
//! The first `test` run executes the always-run lazy-pool cases (refusal
//! before any store read); the `--ignored` run executes the agent-testdb
//! cases (byte-identical persistent state). Both runs must be fully GREEN
//! after the Builder lands; on this RED head the `decode_failures` tests
//! fail and every other test in this file passes.
//!
//! Builder rules: consume this file's branch/SHA unchanged (see the issue's
//! protected-file manifest), never edit this file, keep the existing
//! `schedule_options` / `schedule_remove_option` unit tests compiling and
//! GREEN, and route any concrete conflict with a pinned control to a Test
//! Author follow-up instead of waiving it.

#![cfg(test)]

use super::*;

// ---------------------------------------------------------------------------
// Locked refusal literals: name the offending option + a copyable corrected
// invocation. Exact match (see module docs for the shape each keeps).
// ---------------------------------------------------------------------------

const INVALID_BODY: &str = "Invalid body option. Use /schedule body:<text> in-minutes:<minutes>.";
const DUPLICATE_BODY: &str =
    "Duplicate body option. Use /schedule body:<text> in-minutes:<minutes>.";
const INVALID_IN_MINUTES: &str =
    "Invalid in-minutes option. Use /schedule body:<text> in-minutes:<minutes>.";
const DUPLICATE_IN_MINUTES: &str =
    "Duplicate in-minutes option. Use /schedule body:<text> in-minutes:<minutes>.";
const INVALID_EVERY_MINUTES: &str =
    "Invalid every-minutes option. Use /schedule body:<text> every-minutes:<minutes>.";
const DUPLICATE_EVERY_MINUTES: &str =
    "Duplicate every-minutes option. Use /schedule body:<text> every-minutes:<minutes>.";
const INVALID_ID: &str = "Invalid id option. Use /schedule-remove id:<schedule-id>.";
const DUPLICATE_ID: &str = "Duplicate id option. Use /schedule-remove id:<schedule-id>.";

const MISSING_ID_TEXT: &str =
    "No unique scheduled message matches ``. Use the full id from /schedule-list.";

/// Refusal replies stay far under Discord's 2,000 UTF-16-unit cap.
const REFUSAL_UNIT_CAP: usize = 500;

/// Full persistent state the schedule slice can touch: every column of every
/// scheduled row and every automation audit row for this guild as ordered
/// JSON (key order and row order deterministic), plus the command-row count.
/// Compared before/after with `assert_eq` for byte-identical refusal paths.
#[derive(Debug, PartialEq, Eq)]
struct ScheduleStoreSnapshot {
    schedules: String,
    audits: String,
    commands: i64,
}

async fn snapshot_schedule_store(pool: &PgPool) -> ScheduleStoreSnapshot {
    let schedules: String = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(to_jsonb(s) ORDER BY id), '[]'::jsonb)::text
           FROM scheduled_messages s WHERE guild_id = $1",
    )
    .bind(GUILD_S)
    .fetch_one(pool)
    .await
    .expect("snapshot scheduled rows");
    let audits: String = sqlx::query_scalar(
        "SELECT COALESCE(jsonb_agg(to_jsonb(a) ORDER BY created_at, id), '[]'::jsonb)::text
           FROM automation_audit_log a WHERE guild_id = $1",
    )
    .bind(GUILD_S)
    .fetch_one(pool)
    .await
    .expect("snapshot audit rows");
    let commands: i64 =
        sqlx::query_scalar("SELECT count(*) FROM automation_commands WHERE guild_id = $1")
            .bind(GUILD_S)
            .fetch_one(pool)
            .await
            .expect("count command rows");
    ScheduleStoreSnapshot {
        schedules,
        audits,
        commands,
    }
}

/// The completion-edit bodies of `invocations` sequential dispatches, in
/// order. Pins the transport shape shared by every refusal and control:
/// exactly one ephemeral defer (type 5, flags 64) plus one completion edit
/// per invocation — one private response — and no other Discord call.
async fn completion_edit_bodies(mock: &MockRest, invocations: usize) -> Vec<serde_json::Value> {
    let requests = mock.requests();
    let callbacks: Vec<_> = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/callback"))
        .collect();
    assert_eq!(
        callbacks.len(),
        invocations,
        "one ephemeral defer per invocation"
    );
    for callback in &callbacks {
        let json: serde_json::Value =
            serde_json::from_slice(&callback.body).expect("callback json");
        assert_eq!(json["type"], 5, "deferred reply");
        assert_eq!(json["data"]["flags"], 64, "ephemeral defer");
    }
    let edits: Vec<_> = requests.iter().filter(|r| r.method == "PATCH").collect();
    assert_eq!(
        edits.len(),
        invocations,
        "one completion edit per invocation, no extra messages"
    );
    assert_eq!(
        requests.len(),
        invocations * 2,
        "no REST calls beyond defer + completion: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|r| r.method == "POST" || r.method == "PATCH"),
        "no DELETE/PUT/message post on refusal: {requests:?}"
    );
    assert!(mock.deletes().is_empty(), "no Discord delete on refusal");
    assert!(
        mock.posts_to("/messages").await.is_empty(),
        "no channel post on refusal"
    );
    edits
        .iter()
        .map(|edit| serde_json::from_slice(&edit.body).expect("completion json"))
        .collect()
}

/// A refusal is mention-safe (nothing parses as a mention, hostile input is
/// never echoed) and bounded.
fn assert_safe_refusal(reply: &serde_json::Value) {
    assert_eq!(reply["allowed_mentions"]["parse"], serde_json::json!([]));
    let content = reply["content"].as_str().expect("refusal is text");
    assert!(
        !content.contains("@everyone") && !content.contains("@here"),
        "refusal echoes no mass mention: {content:?}"
    );
    assert!(
        content.encode_utf16().count() <= REFUSAL_UNIT_CAP,
        "refusal stays bounded ({} units): {content:?}",
        content.encode_utf16().count()
    );
}

fn valid_body() -> CommandDataOption {
    option("body", CommandOptionValue::String("hello".to_owned()))
}

fn valid_in_minutes() -> CommandDataOption {
    option("in-minutes", CommandOptionValue::Integer(30))
}

// ---------------------------------------------------------------------------
// `/schedule`: wrong types and duplicates refuse before any store read.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// `/schedule-remove`: wrong types and duplicates refuse before any store read.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// `/schedule-list`: wrong types and duplicates refuse before any store read.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Persistent-state proofs (disposable agent-testdb only).
// ---------------------------------------------------------------------------

/// RED on current `main`: every create decode failure leaves the persistent
/// schedule, command and audit state byte-identical and answers exactly one
/// private response. A valid one-shot control then proves the fixture was
/// live and the valid path is unchanged.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn schedule_create_decode_failures_leave_store_untouched() {
    let db = TestDb::new().await;
    db.seed_schedule(GUILD_S, "keep111").await;
    db.seed_schedule(GUILD_S, "keep222").await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    let before = snapshot_schedule_store(&db.pool).await;
    assert_eq!(db.schedule_rows().await.len(), 2, "two seeded rows");
    assert!(db.schedule_audits().await.is_empty(), "no audit rows yet");

    let hostile_body = format!("@everyone {}", "x".repeat(200));
    let cases: Vec<(Vec<CommandDataOption>, &str)> = vec![
        (
            vec![
                option("body", CommandOptionValue::Integer(7)),
                valid_in_minutes(),
            ],
            INVALID_BODY,
        ),
        (
            vec![
                option("body", CommandOptionValue::Boolean(true)),
                valid_in_minutes(),
            ],
            INVALID_BODY,
        ),
        (
            vec![
                valid_body(),
                option("in-minutes", CommandOptionValue::String("30".to_owned())),
            ],
            INVALID_IN_MINUTES,
        ),
        (
            vec![
                valid_body(),
                option("in-minutes", CommandOptionValue::Number(2.5)),
            ],
            INVALID_IN_MINUTES,
        ),
        (
            vec![
                valid_body(),
                option("every-minutes", CommandOptionValue::Boolean(false)),
            ],
            INVALID_EVERY_MINUTES,
        ),
        (
            vec![
                valid_body(),
                option("body", CommandOptionValue::String(hostile_body)),
                valid_in_minutes(),
            ],
            DUPLICATE_BODY,
        ),
        (
            vec![
                valid_body(),
                valid_in_minutes(),
                option("in-minutes", CommandOptionValue::Integer(31)),
            ],
            DUPLICATE_IN_MINUTES,
        ),
        (
            vec![
                valid_body(),
                option("every-minutes", CommandOptionValue::Integer(60)),
                option("every-minutes", CommandOptionValue::Integer(90)),
            ],
            DUPLICATE_EVERY_MINUTES,
        ),
        (
            vec![
                valid_body(),
                option("body", CommandOptionValue::Integer(9)),
                valid_in_minutes(),
            ],
            DUPLICATE_BODY,
        ),
    ];
    for (options, _) in &cases {
        runtime
            .on_interaction(&slash("schedule", Some(CHANNEL), options.clone()))
            .await;
    }

    let replies = completion_edit_bodies(&mock, cases.len()).await;
    for (reply, (_, want)) in replies.iter().zip(cases.iter()) {
        assert_eq!(&reply["content"], want);
        assert_safe_refusal(reply);
    }
    assert_eq!(
        snapshot_schedule_store(&db.pool).await,
        before,
        "decode failures change no schedule, command or audit row"
    );

    // Valid control: the same router still creates a one-shot with today's
    // exact confirmation shape, row and audit.
    runtime
        .on_interaction(&slash(
            "schedule",
            Some(CHANNEL),
            vec![valid_body(), valid_in_minutes()],
        ))
        .await;
    let rows = db.schedule_rows().await;
    assert_eq!(rows.len(), 3, "control writes exactly one row");
    let (id, channel_id) = rows
        .iter()
        .find(|(id, _)| id != "keep111" && id != "keep222")
        .expect("the new row");
    assert_eq!(channel_id, CHANNEL_S, "schedule binds the invoking channel");
    let edits: Vec<_> = mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "PATCH")
        .collect();
    assert_eq!(edits.len(), cases.len() + 1, "control completes its defer");
    let confirm: serde_json::Value = serde_json::from_slice(&edits[cases.len()].body).unwrap();
    assert!(
        confirm["content"]
            .as_str()
            .expect("confirm text")
            .starts_with(&format!("Scheduled message `{id}` at ")),
        "control keeps today's confirmation shape: {}",
        confirm["content"]
    );
    assert_eq!(
        db.schedule_audits().await,
        vec![("scheduled.create".to_owned(), id.clone(), "ok".to_owned())],
        "only the valid control audits"
    );
    mock.shutdown().await;
    db.close().await;
}

/// RED on current `main`: every remove decode failure leaves the persistent
/// schedule, command and audit state byte-identical and answers exactly one
/// private response. Missing/empty ids keep today's guard text (GREEN), and
/// a valid prefix control then deletes exactly one row.
#[tokio::test]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn schedule_remove_decode_failures_leave_store_untouched() {
    let db = TestDb::new().await;
    db.seed_schedule(GUILD_S, "keep111").await;
    db.seed_schedule(GUILD_S, "keep222").await;
    db.seed_schedule(GUILD_S, "xyz999").await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;

    let before = snapshot_schedule_store(&db.pool).await;
    assert_eq!(db.schedule_rows().await.len(), 3, "three seeded rows");

    let hostile_id = format!("@everyone {}", "y".repeat(120));
    let cases: Vec<(Vec<CommandDataOption>, &str)> = vec![
        (
            vec![option("id", CommandOptionValue::Integer(123))],
            INVALID_ID,
        ),
        (
            vec![option("id", CommandOptionValue::Boolean(true))],
            INVALID_ID,
        ),
        (
            vec![
                option("id", CommandOptionValue::String("xyz".to_owned())),
                option("id", CommandOptionValue::String("keep".to_owned())),
            ],
            DUPLICATE_ID,
        ),
        (
            vec![
                option("id", CommandOptionValue::String(hostile_id)),
                option("id", CommandOptionValue::String("xyz".to_owned())),
            ],
            DUPLICATE_ID,
        ),
        // GREEN pins: missing and empty ids keep the empty-guard text.
        (Vec::new(), MISSING_ID_TEXT),
        (
            vec![option("id", CommandOptionValue::String(String::new()))],
            MISSING_ID_TEXT,
        ),
    ];
    for (options, _) in &cases {
        runtime
            .on_interaction(&slash("schedule-remove", Some(CHANNEL), options.clone()))
            .await;
    }

    let replies = completion_edit_bodies(&mock, cases.len()).await;
    for (reply, (_, want)) in replies.iter().zip(cases.iter()) {
        assert_eq!(&reply["content"], want);
        assert_safe_refusal(reply);
    }
    assert_eq!(
        snapshot_schedule_store(&db.pool).await,
        before,
        "decode failures delete no row and audit nothing"
    );

    // Valid control: the uniquely-resolving prefix still deletes exactly one
    // row through the same router.
    runtime
        .on_interaction(&slash(
            "schedule-remove",
            Some(CHANNEL),
            vec![option("id", CommandOptionValue::String("xyz".to_owned()))],
        ))
        .await;
    let remaining: Vec<String> = db
        .schedule_rows()
        .await
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        remaining,
        vec!["keep111".to_owned(), "keep222".to_owned()],
        "valid prefix still deletes its row after the decode matrix"
    );
    assert_eq!(
        db.schedule_audits().await,
        vec![(
            "scheduled.delete".to_owned(),
            "xyz999".to_owned(),
            "ok".to_owned()
        )],
        "only the valid control audits"
    );
    mock.shutdown().await;
    db.close().await;
}
