//! Jobs an earlier version stored, which do not say when their stay began.

use super::*;

/// Later than the rejoin: a job that Discord held back until then.
const LATE: i64 = REJOINED_AT + 60_000;

/// How far the earlier version got with the leave and the rejoin.
#[derive(Clone, Copy, PartialEq)]
enum Stored {
    Join,
    Leave,
    Rejoin,
}

/// Join, leave and rejoin. The earlier version stored the first of them, this
/// one hears the rest. Only the rejoin's own job may welcome the new stay: the
/// leave clears the receipt of anything sent before it.
async fn old_welcome_stays_out_of_the_next_stay(received_at: i64, stored: Stored) {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.store_join(2, MEMBER, JOINED_AT, received_at).await;
        if stored != Stored::Join {
            bench.store_leave(3, MEMBER, received_at).await;
        }
        if stored == Stored::Rejoin {
            bench.store_join(4, MEMBER, REJOINED_AT, received_at).await;
        }
        bench.world().here.insert(MEMBER, REJOINED_AT);

        let (ws, runner) = bench.start().await;
        ws.send(resumed(5)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        if stored == Stored::Join {
            ws.send(left(6, MEMBER)).await;
        }
        if stored != Stored::Rejoin {
            ws.send(join(7, MEMBER, REJOINED_AT)).await;
        }
        let rejoin = if stored == Stored::Rejoin { 4 } else { 7 };
        assert_eq!(bench.settled(rejoin).await, ("completed".into(), 1));

        assert_eq!(bench.welcomed(), [MEMBER], "one stay, one welcome");
        assert_eq!(bench.goodbyes(), 1);
        let receipts: Vec<(String, bool)> = sqlx::query_as(
            "SELECT member_id, occurred_at = to_timestamp(job.occurred_at_ms / 1000.0)
             FROM events, gateway_onboarding_jobs job
             WHERE event_type = $1 AND job.seq = $2",
        )
        .bind(EVENT_ONBOARDING_PROMPTED)
        .bind(rejoin as i64)
        .fetch_all(bench.db.pool())
        .await
        .unwrap();
        assert_eq!(
            receipts,
            [(MEMBER.to_string(), true)],
            "one receipt, from the rejoin"
        );
        assert_eq!(bench.open_jobs().await, 0);
        assert!(!runner.task.is_finished());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_old_welcome_from_before_the_rejoin() {
    old_welcome_stays_out_of_the_next_stay(JOINED_AT, Stored::Join).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_old_welcome_received_after_the_rejoin() {
    old_welcome_stays_out_of_the_next_stay(LATE, Stored::Join).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_old_welcome_with_the_leave_behind_it() {
    old_welcome_stays_out_of_the_next_stay(LATE, Stored::Leave).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_old_welcome_with_the_leave_and_the_rejoin_behind_it() {
    old_welcome_stays_out_of_the_next_stay(LATE, Stored::Rejoin).await;
}

/// Until 21 October 2026 a goodbye did not say who left, so nobody can tell
/// whether they have been deleted since. The other jobs are not held up.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_without_a_member_is_not_sent() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.store_join(2, MEMBER, JOINED_AT, LATE).await;
        bench.store_leave(3, MEMBER, LATE).await;
        sqlx::query(
            "UPDATE gateway_onboarding_jobs
             SET payload = regexp_replace(payload, ',\"member_id\":[0-9]+', '') WHERE seq = 3",
        )
        .execute(bench.db.pool())
        .await
        .unwrap();
        bench.store_join(4, MEMBER, REJOINED_AT, LATE).await;
        bench.store_leave(5, MEMBER + 1, LATE).await;
        bench.world().here.insert(MEMBER, REJOINED_AT);

        let (ws, runner) = bench.start().await;
        ws.send(resumed(6)).await;
        for seq in 2..=5 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.goodbyes(), 1, "only the one that says who left");
        assert_eq!(bench.welcomed(), [MEMBER]);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Discord leaves the join time out. What the bot recorded has to do, and a job
/// with nothing recorded about it proves nothing.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_old_welcome_without_any_join_time_needs_a_record() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let (current, ended, unknown) = (MEMBER, MEMBER + 1, MEMBER + 2);
        bench.store_join(2, current, JOINED_AT, RECEIPT_AT).await;
        bench.store_join(3, ended, JOINED_AT, RECEIPT_AT).await;
        bench.store_leave(4, ended, RECEIPT_AT).await;
        let job = GatewayJob {
            payload: welcome(unknown).durable_payload().unwrap(),
            occurred_at_ms: RECEIPT_AT,
        };
        bench.store_dispatch(5, vec![], Some(job)).await;
        bench.world().hide_join_times = true;
        for member in [current, ended, unknown] {
            bench.world().here.insert(member, REJOINED_AT);
        }
        let (ws, runner) = bench.start().await;
        ws.send(resumed(6)).await;
        for seq in 2..=5 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.welcomed(), [current]);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [current]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_old_welcome_respects_an_opt_out() {
    let bench = Bench::new().await;
    let result = bounded(async {
        for n in 0..2 {
            bench
                .store_join(n + 2, MEMBER + n, JOINED_AT, RECEIPT_AT)
                .await;
            bench.world().here.insert(MEMBER + n, JOINED_AT);
        }
        sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
            .bind(SERVER.to_string())
            .bind(MEMBER.to_string())
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (ws, runner) = bench.start().await;
        ws.send(resumed(4)).await;
        for seq in 2..=3 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.welcomed(), [MEMBER + 1]);
        assert_eq!(
            bench.recorded(EVENT_ONBOARDING_PROMPTED).await,
            [MEMBER + 1]
        );
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
