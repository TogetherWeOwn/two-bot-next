//! Member events that the bot may have missed while its session went on. A
//! leave and a rejoin can be among them.

use super::lost_session::snapshot;
use super::restart::{delete_member, joins, leaves, next_start_sends_nothing_more, saved};
use super::*;

/// How the bot misses events during a stay that began after a deletion.
#[derive(Clone, Copy, Debug)]
enum Gap {
    /// Sequence numbers are missing before another event.
    BeforeAnotherEvent,
    /// They are missing before a presence update, which the bot does not save.
    BeforeAPresenceUpdate,
    /// They are missing right before the leave.
    BeforeTheLeave,
    /// Discord reports that the server is unavailable, and later describes it
    /// again without the member. No number is missing.
    Outage,
}

fn presence(seq: u64) -> Value {
    json!({"op":0,"s":seq,"t":"PRESENCE_UPDATE","d":{
        "user":{"id":(MEMBER + 1).to_string()},"guild_id":server().to_string(),
        "status":"online","activities":[],"client_status":{"desktop":"online"}
    }})
}

/// Returns the sequence number of the last event sent.
async fn miss_events(bench: &Bench, ws: &GatewayFixture, gap: Gap) -> u64 {
    let last = bench.sequence().await;
    match gap {
        Gap::BeforeAnotherEvent => {
            ws.send(resumed(last + 3)).await;
            saved(bench, last + 3).await;
            last + 3
        }
        Gap::BeforeAPresenceUpdate => {
            ws.send(presence(last + 3)).await;
            last + 3
        }
        Gap::BeforeTheLeave => last + 2,
        Gap::Outage => {
            ws.send(json!({"op":0,"s":last + 1,"t":"GUILD_DELETE","d":{
                "id":server().to_string(),"unavailable":true
            }}))
            .await;
            ws.send(snapshot(last + 2, None)).await;
            saved(bench, last + 2).await;
            last + 2
        }
    }
}

/// If the bot `restarts` during the stay, only the record can prove it, else
/// also its memory.
async fn goodbyes_after_a_gap(gap: Gap, deleted: bool, restarts: bool) -> usize {
    let bench = Bench::new().await;
    let mut sent = 0;
    let result = bounded(async {
        if deleted {
            delete_member(&bench, "400000000000000000").await;
        }
        let (mut ws, mut runner) = bench.start().await;
        joins(&bench, &ws).await;
        if restarts {
            runner.stop().await;
            (ws, runner) = bench.start().await;
        }
        let last = miss_events(&bench, &ws, gap).await;
        bench.world().here.remove(&MEMBER);
        ws.send(left(last + 1, MEMBER)).await;
        assert_eq!(bench.settled(last + 1).await, ("completed".into(), 1));
        runner.stop().await;
        sent = bench.goodbyes();
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
    sent
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_gap_ends_what_the_bot_remembers() {
    for gap in [
        Gap::BeforeAnotherEvent,
        Gap::BeforeAPresenceUpdate,
        Gap::BeforeTheLeave,
    ] {
        assert_eq!(goodbyes_after_a_gap(gap, true, false).await, 0, "{gap:?}");
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_gap_ends_the_recorded_proof() {
    for gap in [
        Gap::BeforeAnotherEvent,
        Gap::BeforeAPresenceUpdate,
        Gap::BeforeTheLeave,
    ] {
        assert_eq!(goodbyes_after_a_gap(gap, true, true).await, 0, "{gap:?}");
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_server_outage_ends_the_proof() {
    for restarts in [false, true] {
        let sent = goodbyes_after_a_gap(Gap::Outage, true, restarts).await;
        assert_eq!(sent, 0, "{restarts}");
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_gap_without_a_deletion_ends_the_proof_too() {
    let mut sent = vec![];
    for gap in [
        Gap::BeforeAnotherEvent,
        Gap::BeforeAPresenceUpdate,
        Gap::BeforeTheLeave,
        Gap::Outage,
    ] {
        for restarts in [false, true] {
            if goodbyes_after_a_gap(gap, false, restarts).await > 0 {
                sent.push(format!("{gap:?}, restarts: {restarts}"));
            }
        }
    }
    assert!(sent.is_empty(), "goodbyes without proof: {sent:?}");
}

/// The bot stops between the gap and the leave, so the gap has to be on record.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_restart_after_a_gap_does_not_bring_the_proof_back() {
    for gap in [Gap::BeforeAnotherEvent, Gap::Outage] {
        let bench = Bench::new().await;
        let result = bounded(async {
            delete_member(&bench, "400000000000000000").await;
            let (ws, runner) = bench.start().await;
            joins(&bench, &ws).await;
            miss_events(&bench, &ws, gap).await;
            runner.stop().await;
            let (ws, runner) = bench.start().await;
            assert_eq!(leaves(&bench, &ws).await, 0, "{gap:?}");
            runner.stop().await;
            next_start_sends_nothing_more(&bench).await;
        })
        .await;
        bench.finish(result).await;
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_join_after_a_gap_has_its_own_proof() {
    for restarts in [false, true] {
        let bench = Bench::new().await;
        let result = bounded(async {
            delete_member(&bench, "400000000000000000").await;
            let (mut ws, mut runner) = bench.start().await;
            miss_events(&bench, &ws, Gap::BeforeAnotherEvent).await;
            joins(&bench, &ws).await;
            if restarts {
                runner.stop().await;
                (ws, runner) = bench.start().await;
            }
            assert_eq!(leaves(&bench, &ws).await, 1, "{restarts}");
            runner.stop().await;
            next_start_sends_nothing_more(&bench).await;
        })
        .await;
        bench.finish(result).await;
    }
}
