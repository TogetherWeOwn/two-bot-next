//! A goodbye needs proof that the bot saw the whole stay. After a completed
//! deletion the stay also has to begin after that. A restart empties the bot's
//! memory, so only the member's record can give that proof.

use two_bot_core::funnel::now_millis_for_test;
use two_bot_cutover::deletion_intake::request_member_deletion;
use two_bot_cutover::retention::fulfill_user_deletion;

use super::*;

/// What the bot knows about the stay that the member ends.
#[derive(Clone, Copy, PartialEq)]
enum Join {
    AfterTheDeletion,
    BeforeTheDeletion,
    WithoutATime,
    /// Recorded without a note that Discord gave the time.
    WithoutProof,
    Missed,
}

pub(super) async fn delete_member(bench: &Bench, interaction: &str) {
    let (guild, member) = (server().to_string(), MEMBER.to_string());
    let request = request_member_deletion(bench.db.pool(), &guild, &member, interaction)
        .await
        .unwrap();
    fulfill_user_deletion(bench.db.pool(), &request.request_id)
        .await
        .unwrap();
    // The bot compares whole milliseconds, and a tie proves nothing. So the next
    // join has to come later than that.
    tokio::time::sleep(Duration::from_millis(2)).await;
}

/// The member joins, and Discord says when.
pub(super) async fn joins(bench: &Bench, ws: &GatewayFixture) {
    let joined_at = now_millis_for_test() + 1;
    bench.world().here.insert(MEMBER, joined_at);
    let seq = bench.sequence().await + 1;
    ws.send(join(seq, MEMBER, joined_at)).await;
    assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
}

/// The member leaves. Returns the goodbyes sent by then.
pub(super) async fn leaves(bench: &Bench, ws: &GatewayFixture) -> usize {
    bench.world().here.remove(&MEMBER);
    let seq = bench.sequence().await + 1;
    ws.send(left(seq, MEMBER)).await;
    assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
    bench.goodbyes()
}

/// Wait until the bot saved the checkpoint of an event without a job.
pub(super) async fn saved(bench: &Bench, seq: u64) {
    while bench.sequence().await < seq {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub(super) async fn next_start_sends_nothing_more(bench: &Bench) {
    let sent = bench.goodbyes();
    let seq = bench.sequence().await + 1;
    let (ws, runner) = bench.start().await;
    ws.send(resumed(seq)).await;
    saved(bench, seq).await;
    assert_eq!(bench.open_jobs().await, 0);
    assert_eq!(bench.goodbyes(), sent);
    runner.stop().await;
}

async fn goodbyes_after_a_deletion(stay: Join, restarts: bool, due: usize) {
    assert_eq!(goodbyes_of_a_stay(stay, true, restarts).await, due);
}

async fn goodbyes_of_a_stay(stay: Join, deleted: bool, restarts: bool) -> usize {
    let bench = Bench::new().await;
    let mut sent = 0;
    let result = bounded(async {
        if deleted {
            delete_member(&bench, "400000000000000000").await;
        }
        let joined_at = match stay {
            Join::BeforeTheDeletion => JOINED_AT,
            _ => now_millis_for_test() + 1,
        };
        if stay == Join::WithoutProof {
            let facts = vec![fact(EventType::MemberJoin, MEMBER, joined_at)];
            bench.store_dispatch(2, facts, None).await;
        }
        let (mut ws, mut runner) = bench.start().await;
        if !matches!(stay, Join::WithoutProof | Join::Missed) {
            bench.world().here.insert(MEMBER, joined_at);
            let mut event = join(2, MEMBER, joined_at);
            if stay == Join::WithoutATime {
                bench.world().hide_join_times = true;
                event["d"]["joined_at"] = Value::Null;
            }
            ws.send(event).await;
            assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        }
        if restarts {
            runner.stop().await;
            if stay != Join::Missed {
                // A message writes the member's row again, with the same join time.
                let seq = bench.sequence().await + 1;
                let facts = vec![fact(EventType::FirstMessage, MEMBER, joined_at)];
                bench.store_dispatch(seq, facts, None).await;
            }
            (ws, runner) = bench.start().await;
        }
        sent = leaves(&bench, &ws).await;
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
    sent
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_of_a_stay_after_a_deletion_survives_a_restart() {
    goodbyes_after_a_deletion(Join::AfterTheDeletion, true, 1).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_of_a_stay_after_a_deletion_needs_no_restart() {
    goodbyes_after_a_deletion(Join::AfterTheDeletion, false, 1).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_of_a_stay_from_before_a_deletion_is_not_sent() {
    goodbyes_after_a_deletion(Join::BeforeTheDeletion, true, 0).await;
    goodbyes_after_a_deletion(Join::BeforeTheDeletion, false, 0).await;
}

/// The join is recorded at the time it was received. That does not prove that
/// the member joined after the deletion.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_after_a_deletion_needs_a_join_time_from_discord() {
    goodbyes_after_a_deletion(Join::WithoutATime, true, 0).await;
    goodbyes_after_a_deletion(Join::WithoutATime, false, 0).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_after_a_deletion_does_not_trust_a_record_without_proof() {
    goodbyes_after_a_deletion(Join::WithoutProof, true, 0).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_after_a_deletion_needs_a_recorded_join() {
    goodbyes_after_a_deletion(Join::Missed, true, 0).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_goodbye_without_a_deletion_needs_a_proven_join_too() {
    let mut sent = vec![];
    for (stay, name) in [
        (Join::WithoutATime, "a join without a time"),
        (Join::WithoutProof, "a record without proof"),
        (Join::Missed, "no join"),
    ] {
        for restarts in [false, true] {
            if goodbyes_of_a_stay(stay, false, restarts).await > 0 {
                sent.push(format!("{name}, restarts: {restarts}"));
            }
        }
    }
    assert!(sent.is_empty(), "goodbyes without proof: {sent:?}");
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_proven_stay_without_a_deletion_gets_its_goodbye() {
    for restarts in [false, true] {
        let sent = goodbyes_of_a_stay(Join::AfterTheDeletion, false, restarts).await;
        assert_eq!(sent, 1, "restarts: {restarts}");
    }
}

/// The member joins and leaves twice after the deletion, and the bot restarts
/// in both stays.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_each_stay_after_a_deletion_gets_its_own_goodbye() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        for stay in 1..=2 {
            let (ws, runner) = bench.start().await;
            joins(&bench, &ws).await;
            runner.stop().await;
            let (ws, runner) = bench.start().await;
            assert_eq!(leaves(&bench, &ws).await, stay);
            runner.stop().await;
        }
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
}

/// What happens during a stay that began after the deletion.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    /// An earlier version ran. It saw no leave and no rejoin, and does not know
    /// that it may have missed them.
    AnEarlierVersionRan,
    /// An earlier version recorded a rejoin, and missed the leave before it.
    AnEarlierVersionSawARejoin,
    DeletedAgain,
    OptedOut,
    OptedOutAndBackIn,
}

async fn proof_ends(meanwhile: Meanwhile, restarts: bool) {
    let sent = goodbyes_after(meanwhile, true, restarts).await;
    assert_eq!(sent, 0, "{meanwhile:?} {restarts}");
}

async fn goodbyes_after(meanwhile: Meanwhile, deleted: bool, restarts: bool) -> usize {
    let bench = Bench::new().await;
    let mut sent = 0;
    let result = bounded(async {
        if deleted {
            delete_member(&bench, "400000000000000000").await;
        }
        let (ws, runner) = bench.start().await;
        joins(&bench, &ws).await;
        let mut running = Some((ws, runner));
        if restarts {
            running.take().unwrap().1.stop().await;
        }

        let pool = bench.db.pool();
        match meanwhile {
            Meanwhile::AnEarlierVersionRan => {
                sqlx::query("UPDATE gateway_sessions SET seq = seq + 1")
                    .execute(pool)
                    .await
                    .unwrap();
            }
            Meanwhile::AnEarlierVersionSawARejoin => {
                sqlx::raw_sql(
                    "UPDATE members SET joined_at = joined_at + interval '1 millisecond';
                     UPDATE gateway_sessions SET seq = seq + 1",
                )
                .execute(pool)
                .await
                .unwrap();
            }
            Meanwhile::DeletedAgain => delete_member(&bench, "400000000000000001").await,
            Meanwhile::OptedOut => {
                let db = CutoverDb::from_pool(pool.clone());
                let (guild, member) = (server().to_string(), MEMBER.to_string());
                opt_out_member(&db, &guild, &member, "queue-recovery-test")
                    .await
                    .unwrap();
            }
            Meanwhile::OptedOutAndBackIn => bench.opt_out_and_back_in(MEMBER).await,
        }

        let (ws, runner) = match running {
            Some(running) => running,
            None => bench.start().await,
        };
        sent = leaves(&bench, &ws).await;
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
    sent
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_earlier_version_ends_the_proof() {
    proof_ends(Meanwhile::AnEarlierVersionRan, true).await;
    proof_ends(Meanwhile::AnEarlierVersionSawARejoin, true).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_earlier_version_ends_the_proof_without_a_deletion_too() {
    for meanwhile in [
        Meanwhile::AnEarlierVersionRan,
        Meanwhile::AnEarlierVersionSawARejoin,
    ] {
        let sent = goodbyes_after(meanwhile, false, true).await;
        assert_eq!(sent, 0, "{meanwhile:?}");
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_second_deletion_ends_the_proof() {
    proof_ends(Meanwhile::DeletedAgain, true).await;
    proof_ends(Meanwhile::DeletedAgain, false).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_opt_out_ends_the_proof() {
    proof_ends(Meanwhile::OptedOut, true).await;
    proof_ends(Meanwhile::OptedOut, false).await;
    proof_ends(Meanwhile::OptedOutAndBackIn, true).await;
}

/// The bot still remembers the join. Opting in again does not give that back.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_opt_in_does_not_bring_back_what_the_bot_remembers() {
    proof_ends(Meanwhile::OptedOutAndBackIn, false).await;
}
