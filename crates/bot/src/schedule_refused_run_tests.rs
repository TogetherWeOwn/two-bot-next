//! What `/schedule-list` tells staff after Discord refused a scheduled message,
//! for example because its channel was deleted.

use super::*;

/// `/schedule` with this timing, one ticker run per answer from Discord, an hour
/// apart, then `/schedule-list`. Returns the list as staff see it.
async fn list_after_runs(timing: &str, answers: Vec<RestResponse>) -> String {
    let db = TestDb::new().await;
    let (runtime, mock) = db_runtime(&db, Vec::new()).await;
    let options = vec![
        option("body", CommandOptionValue::String("Raid tonight".into())),
        option(timing, CommandOptionValue::Integer(60)),
    ];
    runtime
        .on_interaction(&slash("schedule", Some(CHANNEL), options))
        .await;
    mock.shutdown().await;

    let runs = answers.len();
    let (mock, origin) = MockRest::start_script(answers).await;
    let rest = executor_at(origin);
    let created = two_bot_core::funnel::now_millis_for_test() as u64;
    for run in 1..=runs as u64 {
        let clock = || created + run * 3_601_000;
        crate::scheduled_jobs::tick(&db.pool, &rest, GUILD_S, clock)
            .await
            .expect("ticker run");
    }
    assert_eq!(mock.requests().len(), runs, "each run posts once");
    mock.shutdown().await;

    let (runtime, mock) = db_runtime(&db, Vec::new()).await;
    invoke_schedule_list(&runtime, None).await;
    let list = mock.deferred_reply()["content"]
        .as_str()
        .expect("list text")
        .to_owned();
    mock.shutdown().await;
    db.close().await;
    list
}

fn refused(status: u16) -> RestResponse {
    RestResponse::status(status)
}

fn posted() -> RestResponse {
    RestResponse {
        body: Some(r#"{"id":"9001"}"#.into()),
        ..RestResponse::status(200)
    }
}

#[tokio::test]
async fn schedule_list_says_when_discord_refused_the_last_run() {
    for (timing, status) in [("every-minutes", 404), ("in-minutes", 403)] {
        let list = list_after_runs(timing, vec![refused(status)]).await;
        assert!(list.contains("Discord refused the last run"), "{list}");
        assert!(list.contains("nothing was posted"), "{list}");
    }
}

#[tokio::test]
async fn schedule_list_reports_no_refusal_after_a_posted_run() {
    let once = list_after_runs("in-minutes", vec![posted()]).await;
    let recovered = list_after_runs("every-minutes", vec![refused(404), posted()]).await;
    for list in [once, recovered] {
        assert!(list.contains(CHANNEL_S), "{list}");
        assert!(!list.contains("refused"), "{list}");
    }
}

#[tokio::test]
async fn schedule_list_reports_uncertainty_after_a_refusal_and_a_lost_receipt() {
    let lost_receipt = RestResponse {
        body: Some("{".into()),
        ..RestResponse::status(200)
    };
    let list = list_after_runs("every-minutes", vec![refused(404), lost_receipt]).await;
    assert!(list.contains("the post may have appeared"), "{list}");
    assert!(!list.contains("refused"), "{list}");
    assert!(!list.contains("nothing was posted"), "{list}");
}
