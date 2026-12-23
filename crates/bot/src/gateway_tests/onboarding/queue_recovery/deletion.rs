//! A member's data is deleted while messages about them are queued, on their
//! way, or still with Discord.

use two_bot_cutover::deletion_intake::request_member_deletion;
use two_bot_cutover::retention::{fulfill_user_deletion, run_retention, RetentionMode};

use super::lost_session::start_after;
use super::restart::saved;
use super::*;

/// Everything that deletes a member.
#[derive(Clone, Copy, PartialEq)]
enum Path {
    /// `two-bot erase-member --execute`
    Operator,
    /// One `/privacy delete` request
    Request,
    /// The scheduled job that works off those requests
    Schedule,
}

async fn delete(pool: sqlx::PgPool, path: Path, request: String) {
    match path {
        Path::Operator => {
            let actor = "queue-recovery-test";
            let (guild, member) = (server().to_string(), MEMBER.to_string());
            erase_member(&pool, &guild, &member, ErasureMode::Execute { actor })
                .await
                .unwrap();
        }
        Path::Request => {
            fulfill_user_deletion(&pool, &request).await.unwrap();
        }
        Path::Schedule => {
            let report = run_retention(&pool, RetentionMode::Execute).await.unwrap();
            assert_eq!(report.deletions_completed, 1);
        }
    }
}

async fn request(bench: &Bench) -> String {
    request_member_deletion(
        bench.db.pool(),
        &server().to_string(),
        &MEMBER.to_string(),
        "400000000000000000",
    )
    .await
    .unwrap()
    .request_id
}

/// The job is marked and its message waits for the send lane. A deletion that
/// starts now commits after the message, and then nothing about it is left.
async fn deletion_waits_for_a_message_on_its_way(leaves: bool, path: Path) {
    let bench = Bench::new().await;
    let result = bounded(async {
        let seq = if leaves { 3 } else { 2 };
        if leaves {
            let known = vec![fact(EventType::MemberJoin, MEMBER, JOINED_AT)];
            bench.store_dispatch(2, known, None).await;
            bench.store_leave(seq, MEMBER, RECEIPT_AT).await;
        } else {
            bench.store_join(seq, MEMBER, JOINED_AT, RECEIPT_AT).await;
            bench.world().here.insert(MEMBER, JOINED_AT);
        }
        let request = request(&bench).await;
        let (runtime, lane) = lane_with(&bench, 0..0, WELCOME_REQUESTS - 1);
        let (ws, runner) = bench.start_with(runtime).await;
        ws.send(resumed(seq + 1)).await;
        lane.reached.notified().await;
        let marked: bool = sqlx::query_scalar(
            "SELECT starts_with(payload, '{\"interrupted_interaction\":\"send\"')
             FROM gateway_onboarding_jobs WHERE seq = $1",
        )
        .bind(seq as i64)
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert!(marked && posts(&bench.mock).is_empty());
        saved(&bench, seq + 1).await;

        let deletion = tokio::spawn(delete(bench.db.pool().clone(), path, request));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let overtook = deletion.is_finished();
        lane.resume.notify_one();
        deletion.await.unwrap();
        assert!(!overtook, "the message left after the deletion committed");
        while bench.open_jobs().await != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A job that ends just before the deletion leaves a row without a payload.
        let kept: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM gateway_onboarding_jobs WHERE payload IS NOT NULL)
                  + (SELECT count(*) FROM events WHERE member_id = $1)",
        )
        .bind(MEMBER.to_string())
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert_eq!(kept, 0);
        assert!(!runner.task.is_finished(), "a deleted job is not a failure");
        runner.stop().await;

        let (_ws, runner) = start_after(&bench, &[]).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            (bench.welcomed().len(), bench.goodbyes()),
            (usize::from(!leaves), usize::from(leaves)),
            "nothing more is sent"
        );
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_operator_deletion_waits_for_a_goodbye_on_its_way() {
    deletion_waits_for_a_message_on_its_way(true, Path::Operator).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_requested_deletion_waits_for_a_goodbye_on_its_way() {
    deletion_waits_for_a_message_on_its_way(true, Path::Request).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_scheduled_deletion_waits_for_a_goodbye_on_its_way() {
    deletion_waits_for_a_message_on_its_way(true, Path::Schedule).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_operator_deletion_waits_for_a_welcome_on_its_way() {
    deletion_waits_for_a_message_on_its_way(false, Path::Operator).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_requested_deletion_waits_for_a_welcome_on_its_way() {
    deletion_waits_for_a_message_on_its_way(false, Path::Request).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_scheduled_deletion_waits_for_a_welcome_on_its_way() {
    deletion_waits_for_a_message_on_its_way(false, Path::Schedule).await;
}

/// Discord delivers a join and a leave from before the deletion only now. The
/// request ledger tells them from a stay that began after it.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_late_events_from_before_a_requested_deletion_send_nothing() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let request = request(&bench).await;
        delete(bench.db.pool().clone(), Path::Request, request).await;
        let (ws, runner) = bench.start().await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        ws.send(join(2, MEMBER, JOINED_AT)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        ws.send(left(3, MEMBER)).await;
        assert_eq!(bench.settled(3).await, ("completed".into(), 1));
        assert_eq!((bench.welcomed().len(), bench.goodbyes()), (0, 0));
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());

        let now = two_bot_core::funnel::now_millis_for_test();
        bench.world().here.insert(MEMBER, now);
        ws.send(join(4, MEMBER, now)).await;
        assert_eq!(bench.settled(4).await, ("completed".into(), 1));
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        ws.send(left(5, MEMBER)).await;
        assert_eq!(bench.settled(5).await, ("completed".into(), 1));
        assert_eq!((bench.welcomed().len(), bench.goodbyes()), (1, 1));
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Versions before this one delete the member and leave the queue. The facts
/// stored with each job are gone, and that shows. Somebody else's older welcome
/// is still due.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_jobs_that_outlived_a_deletion_send_nothing() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let undated = welcome(MEMBER).durable_payload().unwrap();
        let mut dated: Value =
            serde_json::from_str(&welcome(MEMBER + 1).durable_payload().unwrap()).unwrap();
        dated["Welcome"]["joined_at_ms"] = JOINED_AT.into();
        let left = goodbye(MEMBER + 2).durable_payload().unwrap();
        for (seq, payload) in (2..).zip([undated, dated.to_string(), left]) {
            let job = GatewayJob {
                payload,
                occurred_at_ms: RECEIPT_AT,
            };
            bench.store_dispatch(seq, vec![], Some(job)).await;
        }
        let kept = MEMBER + 3;
        bench.store_join(5, kept, JOINED_AT, RECEIPT_AT).await;
        for member in [MEMBER, MEMBER + 1, kept] {
            bench.world().here.insert(member, JOINED_AT);
        }
        let (ws, runner) = bench.start().await;
        ws.send(resumed(6)).await;
        for seq in 2..=5 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!((bench.welcomed(), bench.goodbyes()), (vec![kept], 0));
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [kept]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The cut welcome of a member whose data an earlier version deleted. That
/// version left the row, and closing it may not write about them again.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_cut_welcome_that_outlived_a_deletion_records_nothing() {
    let bench = Bench::new().await;
    let result = bounded(async {
        for n in 0..2 {
            bench
                .store_join(n + 2, MEMBER + n, JOINED_AT, RECEIPT_AT)
                .await;
            bench.world().here.insert(MEMBER + n, JOINED_AT);
        }
        sqlx::query(
            "UPDATE gateway_onboarding_jobs SET state = 'running', attempts = 1,
                 payload = '{\"interrupted_interaction\":\"send\",' || substr(payload, 2)",
        )
        .execute(bench.db.pool())
        .await
        .unwrap();
        for table in ["members", "events"] {
            let sql = format!("DELETE FROM {table} WHERE member_id = $1");
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(MEMBER.to_string())
                .execute(bench.db.pool())
                .await
                .unwrap();
        }
        let (ws, runner) = bench.start().await;
        ws.send(resumed(4)).await;
        for seq in 2..=3 {
            assert_eq!(bench.settled(seq).await, ("interrupted".into(), 1));
        }
        assert_eq!(
            bench.recorded(EVENT_ONBOARDING_PROMPTED).await,
            [MEMBER + 1]
        );
        assert!(posts(&bench.mock).is_empty());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// 32 welcomes are open. Meanwhile one member joins and leaves, another joins,
/// both have their data deleted on request, and somebody else joins too. Then
/// Discord delivers all of it, some of it twice.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_requested_deletion_beside_a_full_queue() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(90), async {
        let queued: Vec<u64> = (1..=QUEUE_LIMIT).map(|n| MEMBER + n).collect();
        for (seq, member) in (2..).zip(&queued) {
            bench.store_join(seq, *member, JOINED_AT, RECEIPT_AT).await;
            bench.world().here.insert(*member, JOINED_AT);
        }
        let (deleted, other) = (MEMBER, MEMBER + QUEUE_LIMIT + 1);
        let request = request(&bench).await;
        delete(bench.db.pool().clone(), Path::Request, request).await;
        bench.world().here.insert(other, JOINED_AT);

        let missed = [
            join(34, deleted, JOINED_AT),
            left(35, deleted),
            join(36, other, JOINED_AT),
            join(37, queued[0], JOINED_AT),
        ];
        let (ws, runner) = bench.start().await;
        ws.send(missed[0].clone()).await;
        let reason = failure(runner).await;
        assert!(reason.contains("queue capacity exceeded"), "{reason}");
        assert_eq!(bench.welcomed(), queued);
        drop(ws);

        for start in 0..2 {
            let (ws, runner) = bench.start().await;
            if start == 0 {
                for event in &missed {
                    ws.send(event.clone()).await;
                }
            }
            ws.send(resumed(38 + start)).await;
            for seq in 34..=37 {
                assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
            }
            runner.stop().await;
        }
        let mut here = [queued, vec![other]].concat();
        assert_eq!(bench.welcomed(), here, "one for each, none for the deleted");
        assert_eq!(bench.goodbyes(), 0);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, here);

        let now = two_bot_core::funnel::now_millis_for_test();
        bench.world().here.insert(deleted, now);
        let (ws, runner) = bench.start().await;
        ws.send(join(40, deleted, now)).await;
        assert_eq!(bench.settled(40).await, ("completed".into(), 1));
        here.push(deleted);
        assert_eq!(bench.welcomed(), here, "their next stay is a normal one");
        let mut joined = here.clone();
        joined.push(deleted);
        joined.sort_unstable();
        assert_eq!(bench.recorded("member_join").await, joined, "no join lost");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
