//! Regression tests for #3901: old-message edit 429s (code 30046) must not
//! pause unrelated bot sends, global/unclassified 429 protection must stay
//! strict, and an LFG sweep over 20 old posts must spread its edits.
#![cfg(feature = "db")]

#[allow(dead_code)]
mod common;

use common::{MockRest, RestRequest, ScriptedResponse};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use time::OffsetDateTime;
use two_bot_core::{
    lfg::{LfgPost, LfgStatus},
    lfg_store as store,
    send_admission::{AdmissionError, LaneOutcome, PgSendAdmission, SendAdmission},
};
use two_bot_discord::{
    lfg_interactions::{LfgInteractions, LFG_SWEEP_MAX_EDITS, LFG_SWEEP_MAX_ROWS},
    ActionExecutor, CloseRefreshEdit, DiscordError, LanePolicy,
};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "2222";
const CHANNEL: &str = "4444";
const BOT: u64 = 1111;
const OWNER: &str = "3333";
const OLD: &str = "2000-01-01T00:00:00.000Z";
const TOKEN: &str = "offline-lfg-old-message-429-fixture";

fn clock() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(4_102_444_800).expect("2100 UTC")
}

fn expired_post(index: usize) -> LfgPost {
    LfgPost {
        id: format!("old-{index:02}"),
        guild_id: GUILD.into(),
        channel_id: CHANNEL.into(),
        message_id: Some(format!("{}", 5000 + index)),
        title: format!("Expired raid {index}"),
        starts_at: OLD.into(),
        status: LfgStatus::Open,
        created_by: OWNER.into(),
        created_at: "1990-01-01T00:00:00.000Z".into(),
        closed_at: None,
    }
}

fn is_edit(r: &RestRequest) -> bool {
    r.method == "PATCH" && r.path.starts_with("/api/v10/channels/")
}

async fn new_db() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL")
        .expect("disposable test bootstrap required; no skip");
    TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
        .await
        .expect("migrated disposable database")
}

#[tokio::test]
async fn sweep_of_twenty_old_posts_spreads_edits_and_closes_all_posts() {
    let db = new_db().await;
    let rest = MockRest::with_responder(|r| {
        if is_edit(r) {
            ScriptedResponse::json(200, json!({"id": "5001"}))
        } else {
            ScriptedResponse::status(204)
        }
    })
    .await;
    let admission = Arc::new(PgSendAdmission::new(db.pool().clone(), TOKEN).expect("admission"));
    let executor = ActionExecutor::with_admission(TOKEN.into(), Some(rest.origin()), admission)
        .expect("executor");
    let service = LfgInteractions::new(db.pool().clone());

    for i in 1..=LFG_SWEEP_MAX_ROWS {
        let post = expired_post(i);
        store::put_lfg(db.pool(), &post, &[], true)
            .await
            .expect("seed");
    }

    let mut total_edits = 0;
    let expected_ticks = LFG_SWEEP_MAX_ROWS.div_ceil(LFG_SWEEP_MAX_EDITS);
    for tick in 0..expected_ticks {
        let before = rest.requests().iter().filter(|r| is_edit(r)).count();
        service
            .sweep_lifecycle(&executor, GUILD, BOT, clock(), LFG_SWEEP_MAX_ROWS)
            .await
            .expect("sweep tick");
        let after = rest.requests().iter().filter(|r| is_edit(r)).count();
        let sent_this_tick = after - before;
        assert!(
            sent_this_tick <= LFG_SWEEP_MAX_EDITS,
            "tick {tick} sent {sent_this_tick} edits, expected at most {LFG_SWEEP_MAX_EDITS}"
        );
        assert_eq!(sent_this_tick, LFG_SWEEP_MAX_EDITS, "tick {tick} progress");
        total_edits += sent_this_tick;

        if tick == 0 {
            let closed_count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM lfg_posts WHERE guild_id = $1 AND status = 'closed'",
            )
            .bind(GUILD)
            .fetch_one(db.pool())
            .await
            .expect("closed count");
            assert_eq!(
                closed_count, LFG_SWEEP_MAX_ROWS as i64,
                "tick 0 must close all 20 expired posts in Postgres immediately"
            );
            let pending_count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM lfg_posts WHERE guild_id = $1 AND close_refresh_pending",
            )
            .bind(GUILD)
            .fetch_one(db.pool())
            .await
            .expect("pending count");
            assert_eq!(
                pending_count,
                (LFG_SWEEP_MAX_ROWS - LFG_SWEEP_MAX_EDITS) as i64,
                "remaining edits stay pending for later ticks"
            );
        }
    }

    assert_eq!(total_edits, LFG_SWEEP_MAX_ROWS);
    let pending_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lfg_posts WHERE guild_id = $1 AND close_refresh_pending",
    )
    .bind(GUILD)
    .fetch_one(db.pool())
    .await
    .expect("pending after");
    assert_eq!(pending_after, 0, "all 20 edits settle across spread ticks");

    let mut edited_paths: Vec<String> = rest
        .requests()
        .into_iter()
        .filter(is_edit)
        .map(|r| r.path)
        .collect();
    edited_paths.sort();
    edited_paths.dedup();
    assert_eq!(edited_paths.len(), LFG_SWEEP_MAX_ROWS);

    rest.shutdown().await;
    drop(executor);
    db.close().await.expect("teardown");
}

#[tokio::test]
async fn sweep_stops_editing_after_old_message_429_and_unrelated_send_succeeds() {
    let db = new_db().await;
    let edit_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&edit_hits);
    let rest = MockRest::with_responder(move |r| {
        if is_edit(r) {
            hits.fetch_add(1, Ordering::SeqCst);
            let mut res = ScriptedResponse::json(
                429,
                json!({
                    "code": 30046,
                    "message": "Maximum number of edits to messages older than 1 hour reached",
                    "retry_after": 4.6
                }),
            );
            res.headers
                .push(("retry-after".to_owned(), "4.6".to_owned()));
            res
        } else if r.method == "POST" && r.path.ends_with("/messages") {
            ScriptedResponse::json(200, json!({"id": "9001"}))
        } else {
            ScriptedResponse::status(204)
        }
    })
    .await;
    let admission = Arc::new(PgSendAdmission::new(db.pool().clone(), TOKEN).expect("admission"));
    let executor =
        ActionExecutor::with_admission(TOKEN.into(), Some(rest.origin()), admission.clone())
            .expect("executor");
    let service = LfgInteractions::new(db.pool().clone());

    for i in 1..=LFG_SWEEP_MAX_ROWS {
        let post = expired_post(i);
        store::put_lfg(db.pool(), &post, &[], true)
            .await
            .expect("seed");
    }

    service
        .sweep_lifecycle(&executor, GUILD, BOT, clock(), LFG_SWEEP_MAX_ROWS)
        .await
        .expect("sweep returns ok");

    assert_eq!(
        edit_hits.load(Ordering::SeqCst),
        1,
        "stop issuing more edits in the same tick after a 429"
    );

    let (failed_pending, failed_attempts, failed_next_at): (bool, i32, Option<OffsetDateTime>) =
        sqlx::query_as(
            "SELECT close_refresh_pending, close_refresh_attempts, close_refresh_next_at \
             FROM lfg_posts WHERE guild_id = $1 AND id = 'old-01'",
        )
        .bind(GUILD)
        .fetch_one(db.pool())
        .await
        .expect("failed post state");
    assert!(failed_pending);
    assert_eq!(failed_attempts, 1);
    assert!(
        failed_next_at.is_some_and(|due| due > clock()),
        "retryable 429 in refresh_swept must defer the post instead of starving later repairs"
    );

    let unattempted_deferred: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM lfg_posts \
         WHERE guild_id = $1 AND id <> 'old-01' AND close_refresh_next_at IS NOT NULL",
    )
    .bind(GUILD)
    .fetch_one(db.pool())
    .await
    .expect("unattempted count");
    assert_eq!(
        unattempted_deferred, 0,
        "posts skipped after the 429 stay eligible for the next tick"
    );

    let sent = executor
        .post_message(CHANNEL, "unrelated send", None, LanePolicy::FailFast)
        .await;
    assert_eq!(
        sent.ok().as_deref(),
        Some("9001"),
        "unrelated send must succeed immediately after an isolated 30046 429"
    );

    let (indefinite, in_flight): (bool, bool) =
        sqlx::query_as("SELECT indefinite, in_flight FROM public.discord_send_admission LIMIT 1")
            .fetch_one(db.pool())
            .await
            .expect("admission row");
    assert!(!indefinite && !in_flight);

    rest.shutdown().await;
    drop(executor);
    db.close().await.expect("teardown");
}

#[tokio::test]
async fn untimed_30046_does_not_freeze_token_but_uncoded_and_non_edit_429s_hold() {
    let db = new_db().await;
    let mode = Arc::new(AtomicUsize::new(0));
    let m = Arc::clone(&mode);
    let rest = MockRest::with_responder(move |r| {
        if is_edit(r) {
            match m.load(Ordering::SeqCst) {
                0 => ScriptedResponse::json(
                    429,
                    json!({
                        "code": 30046,
                        "message": "Maximum number of edits to messages older than 1 hour reached"
                    }),
                ),
                _ => {
                    let mut res = ScriptedResponse::json(429, json!({"retry_after": 60.0}));
                    res.headers
                        .push(("retry-after".to_owned(), "60".to_owned()));
                    res
                }
            }
        } else if r.method == "POST" && r.path.ends_with("/messages") {
            let mut res = ScriptedResponse::json(429, json!({"code": 30046, "retry_after": 60.0}));
            res.headers
                .push(("retry-after".to_owned(), "60".to_owned()));
            res
        } else {
            ScriptedResponse::status(204)
        }
    })
    .await;

    // Case 0: untimed 30046 on PATCH message edit releases token lane cleanly.
    let token0 = "offline-30046-case-0";
    let admission0 = Arc::new(PgSendAdmission::new(db.pool().clone(), token0).expect("admission"));
    let exec0 =
        ActionExecutor::with_admission(token0.into(), Some(rest.origin()), admission0.clone())
            .expect("executor");
    let res = exec0
        .edit_message_for_close_refresh(CHANNEL, "5001", "closed", &[])
        .await;
    assert!(matches!(
        res,
        CloseRefreshEdit::Retryable(DiscordError::RateLimited)
    ));
    admission0
        .admit()
        .await
        .expect("untimed 30046 must not hold the token lane indefinitely")
        .finish(LaneOutcome::Sent)
        .await
        .expect("release");

    // Case 1: uncoded 429 on PATCH MUST hold the token lane.
    mode.store(1, Ordering::SeqCst);
    let token1 = "offline-30046-case-1";
    let admission1 = Arc::new(PgSendAdmission::new(db.pool().clone(), token1).expect("admission"));
    let exec1 =
        ActionExecutor::with_admission(token1.into(), Some(rest.origin()), admission1.clone())
            .expect("executor");
    let _ = exec1
        .edit_message_for_close_refresh(CHANNEL, "5001", "closed", &[])
        .await;
    assert_eq!(
        admission1.admit().await.err(),
        Some(AdmissionError::Blocked),
        "uncoded 429 must still hold token admission"
    );

    // Case 2: POST (non-edit) returning 429 with code 30046 MUST hold the token lane.
    let token2 = "offline-30046-case-2";
    let admission2 = Arc::new(PgSendAdmission::new(db.pool().clone(), token2).expect("admission"));
    let exec2 =
        ActionExecutor::with_admission(token2.into(), Some(rest.origin()), admission2.clone())
            .expect("executor");
    let _ = exec2
        .post_message(CHANNEL, "hi", None, LanePolicy::FailFast)
        .await;
    assert_eq!(
        admission2.admit().await.err(),
        Some(AdmissionError::Blocked),
        "non-edit 429 carrying 30046 must still hold token admission"
    );

    rest.shutdown().await;
    drop(exec0);
    drop(exec1);
    drop(exec2);
    db.close().await.expect("teardown");
}
