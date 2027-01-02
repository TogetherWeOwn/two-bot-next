//! Events delivered twice, under two sequences.

use two_bot::channel_activity::Capture;

use super::departures::{members_before_the_pause, message, ERASED, NEWCOMER, STAYS};
use super::lost_session::run_with;
use super::restart::saved;
use super::*;

#[tokio::test]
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

/// After an erasure the bot passes over a reaction to a message of somebody who is not on record.
/// The member can then take the same reaction back a second time.
#[tokio::test]
async fn onboarding_queue_each_reaction_taken_back_in_the_pause_counts() {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        members_before_the_pause(&bench).await;
        let before = bench.sequence().await + 1;
        let first = before + 1;
        bench.erase(ERASED).await;

        let reaction = |seq: u64, kind: &str, channel: &str| {
            json!({"op":0,"s":seq,"t":format!("MESSAGE_REACTION_{kind}"),"d":{
                "guild_id":server().to_string(),"channel_id":channel,"message_id":"44",
                "user_id":STAYS.to_string(),"emoji":{"id":null,"name":"x"},"burst":false,
                "burst_colors":[],"type":0}})
        };
        let mut again = reaction(first + 1, "ADD", "12");
        again["d"]["message_author_id"] = json!(NEWCOMER.to_string());
        let missed = [
            reaction(first, "REMOVE", "12"),
            again,
            reaction(first + 2, "REMOVE", "12"),
            // A copy.
            reaction(first + 3, "REMOVE", "12"),
            reaction(first + 4, "REMOVE", "13"),
        ];
        let (mut ws, next) = (gateway(true).await, gateway(true).await);
        let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(bench.mock.origin())).unwrap();
        let runtime = bench.runtime(executor);
        let (resume, identify) = (&ws.mock.url, &next.mock.url);
        let runner = run_with(
            &bench,
            runtime,
            None,
            resume,
            identify,
            |store, recording| {
                let gaps = recording.fact_capture.gaps();
                let writer = Capture::start(store.clone(), server(), Some("1"), gaps);
                recording.channel_activity = writer.map(|(capture, _)| capture);
            },
        )
        .await;
        assert_eq!(ws.mock.authentication().await["op"], 6);
        // The reaction writer is refused until the first save after the erasure.
        ws.send(message(before, STAYS)).await;
        saved(&bench, before).await;
        for event in missed {
            ws.send(event).await;
        }
        let channels = loop {
            let stored: Vec<String> = sqlx::query_scalar(
                "SELECT channel_id FROM event_store
                 WHERE event_type LIKE 'MESSAGE_REACTION_%' ORDER BY channel_id",
            )
            .fetch_all(bench.db.pool())
            .await
            .unwrap();
            if stored.last().is_some_and(|channel| channel == "13") {
                break stored;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(channels, ["12", "12", "13"]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
