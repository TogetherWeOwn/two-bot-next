//! One leave delivered twice, under two sequences.

use super::*;

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_one_goodbye_for_each_real_leave() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (ws, runner) = bench.start().await;
        ws.send(resumed(2)).await;
        ws.send(join(3, MEMBER, JOINED_AT)).await;
        assert_eq!(bench.settled(3).await, ("completed".into(), 1));

        bench.world().here.remove(&MEMBER);
        ws.send(left(4, MEMBER)).await;
        ws.send(left(5, MEMBER)).await;
        ws.send(resumed(6)).await;
        wait_sequence(&bench.store(), 6).await;
        while bench.open_jobs().await > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(bench.goodbyes(), 1, "one leave, one goodbye");
        assert_eq!(bench.recorded("member_leave").await, [MEMBER]);

        bench.world().here.insert(MEMBER, REJOINED_AT);
        ws.send(join(7, MEMBER, REJOINED_AT)).await;
        assert_eq!(bench.settled(7).await, ("completed".into(), 1));
        bench.world().here.remove(&MEMBER);
        ws.send(left(8, MEMBER)).await;
        assert_eq!(bench.settled(8).await, ("completed".into(), 1));
        assert_eq!(bench.goodbyes(), 2, "a second leave is not a repeat");
        assert_eq!(bench.recorded("member_leave").await, [MEMBER, MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
