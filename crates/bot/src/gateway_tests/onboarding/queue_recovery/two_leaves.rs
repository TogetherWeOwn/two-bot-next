//! Two leaves of one member after a completed deletion, close together or out
//! of order. Only the leave that ended the proven stay may bring a goodbye.

use twilight_gateway::{Event, EventTypeFlags};
use two_bot_core::funnel::{format_iso_millis, now_millis_for_test};
use two_bot_cutover::db::{record_event, FunnelWrite};
use two_bot_discord::MessageEligibility;

use super::restart::{delete_member, next_start_sends_nothing_more};
use super::*;

/// Store a leave with its goodbye, which says this name.
async fn store_goodbye(bench: &Bench, seq: u64, name: &str, at: i64) {
    let job = OnboardingJob::Goodbye {
        guild_id: server(),
        username: name.into(),
        bot: false,
        joined_at_ms: None,
        member_id: Some(MEMBER),
    };
    // The bot notes when it got an event just before it dates the job.
    let job = GatewayJob {
        payload: job.durable_payload().unwrap(),
        occurred_at_ms: at + 1,
    };
    let leave = vec![fact(EventType::MemberLeave, MEMBER, at)];
    bench.store_dispatch(seq, leave, Some(job)).await;
}

/// Store a join with its welcome. Discord gave the time.
async fn store_dated_join(bench: &Bench, seq: u64, at: i64) {
    let join = fact(EventType::MemberJoin, MEMBER, at);
    let facts = FunnelBatch {
        discord_join: Some((MEMBER, join.occurred_at.clone())),
        events: vec![join],
        ..Default::default()
    };
    let job = GatewayJob {
        payload: welcome(MEMBER).durable_payload().unwrap(),
        occurred_at_ms: at + 1,
    };
    let session = checkpoint(SESSION, seq, "ws://127.0.0.1:1");
    bench
        .store()
        .commit_dispatch_with_job(&session, facts, Some(job))
        .await
        .unwrap();
}

/// The bot starts and works the stored queue down. Returns who the goodbyes
/// name.
async fn names_after_a_start(bench: &Bench) -> Vec<String> {
    let last = bench.sequence().await;
    let (ws, runner) = bench.start().await;
    ws.send(resumed(last + 1)).await;
    for seq in 2..=last {
        assert_eq!(bench.settled(seq).await.0, "completed");
    }
    runner.stop().await;
    next_start_sends_nothing_more(bench).await;
    posts(&bench.mock)
        .iter()
        .filter(|post| post.path == GOODBYES)
        .map(|post| {
            let body: Value = serde_json::from_slice(&post.body).unwrap();
            let name = body["content"].as_str().unwrap().split("**").nth(1);
            name.unwrap().to_owned()
        })
        .collect()
}

/// The member leaves the stay from before the deletion, joins again and leaves
/// again. Times count from the deletion. Returns who the goodbyes name.
async fn names_after_two_stays(first: i64, second: i64, second_is_done: bool) -> Vec<String> {
    let bench = Bench::new().await;
    let mut names = Vec::new();
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        let deleted = now_millis_for_test();
        store_goodbye(&bench, 2, "firststay", deleted + first).await;
        store_dated_join(&bench, 3, deleted + second - 1).await;
        store_goodbye(&bench, 4, "secondstay", deleted + second).await;
        if second_is_done {
            sqlx::query(
                "UPDATE gateway_onboarding_jobs SET state = 'completed', payload = NULL
                 WHERE seq = 4",
            )
            .execute(bench.db.pool())
            .await
            .unwrap();
        }
        names = names_after_a_start(&bench).await;
    })
    .await;
    bench.finish(result).await;
    names
}

/// The session says in which order the bot got them. So the times only have to
/// tell which leave is on record.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_late_goodbye_does_not_take_the_proof_of_the_next_stay() {
    for (case, second, due) in [
        ("seconds later", 4000, 1),
        ("the next millisecond", 1001, 1),
        ("the clock went back", 950, 1),
        ("the same millisecond", 1000, 0),
    ] {
        let names = names_after_two_stays(1000, second, false).await;
        assert_eq!(names, vec!["secondstay"; due], "{case}");
        let names = names_after_two_stays(1000, second, true).await;
        assert!(names.is_empty(), "{case}, and the second is done");
    }
}

/// The gateway numbers two leaves apart, but a leave is recorded only by its
/// member and its time.
#[test]
fn onboarding_queue_leaves_received_at_the_same_time_are_the_same_record() {
    let pipeline = build_pipeline(vec![], None);
    for seq in [3, 4] {
        let leave = twilight_gateway::parse(left(seq, MEMBER).to_string(), EventTypeFlags::all())
            .unwrap()
            .map(Event::from)
            .unwrap();
        let at = format_iso_millis(RECEIPT_AT);
        pipeline
            .collect_at(&leave, &at, MessageEligibility::default())
            .unwrap();
        let stored = pipeline.handlers().store().take_batch();
        let own = fact(EventType::MemberLeave, MEMBER, RECEIPT_AT);
        assert_eq!(stored.events, [own], "sequence {seq}");
    }
}

/// What reaches the record at the time of the first leave.
#[derive(Clone, Copy, Debug)]
enum Second {
    LeaveWithoutARejoin,
    LeaveAfterARejoin,
    /// After a rejoin, an import of the server's own log. It spells the time
    /// another way.
    ImportAfterARejoin,
}

async fn names_after_two_leaves_at_the_same_time(second: Second) -> Vec<String> {
    let bench = Bench::new().await;
    let mut names = Vec::new();
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        let at = now_millis_for_test() + 1000;
        if matches!(second, Second::LeaveWithoutARejoin) {
            store_dated_join(&bench, 2, at - 1).await;
            store_goodbye(&bench, 3, "firstleave", at).await;
        } else {
            store_goodbye(&bench, 2, "firstleave", at).await;
            store_dated_join(&bench, 3, at + 1).await;
        }
        if matches!(second, Second::ImportAfterARejoin) {
            let leave = FunnelWrite {
                member_id: Some(MEMBER.to_string()),
                guild_id: server().to_string(),
                event_type: "member_leave".into(),
                occurred_at: joined_at_wire(at),
                source: "backfill:log:server-log".into(),
                metadata: None,
            };
            let db = CutoverDb::from_pool(bench.db.pool().clone());
            assert!(record_event(&db, &leave).await.unwrap().0);
        } else {
            store_goodbye(&bench, 4, "secondleave", at).await;
        }
        names = names_after_a_start(&bench).await;
    })
    .await;
    bench.finish(result).await;
    names
}

/// The first leave ended the stay that the bot saw. The second has none.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_one_stay_brings_one_goodbye() {
    let names = names_after_two_leaves_at_the_same_time(Second::LeaveWithoutARejoin).await;
    assert_eq!(names, ["firstleave"]);
}

/// The first leave ended a stay from before the deletion.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_second_leave_at_the_same_time_proves_nothing() {
    for second in [Second::LeaveAfterARejoin, Second::ImportAfterARejoin] {
        let names = names_after_two_leaves_at_the_same_time(second).await;
        assert!(names.is_empty(), "{second:?}: {names:?}");
    }
}
