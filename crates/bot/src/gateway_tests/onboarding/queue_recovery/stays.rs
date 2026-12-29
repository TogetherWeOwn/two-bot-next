//! Stored jobs of members who left or came back since, or who have no proof of
//! their stay.

use super::restart::{joins, leaves, saved};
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
        assert_eq!(bench.goodbyes(), 0, "they are back");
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
async fn onboarding_queue_old_welcome_from_before_the_rejoin() {
    old_welcome_stays_out_of_the_next_stay(JOINED_AT, Stored::Join).await;
}

#[tokio::test]
async fn onboarding_queue_old_welcome_received_after_the_rejoin() {
    old_welcome_stays_out_of_the_next_stay(LATE, Stored::Join).await;
}

#[tokio::test]
async fn onboarding_queue_old_welcome_with_the_leave_behind_it() {
    old_welcome_stays_out_of_the_next_stay(LATE, Stored::Leave).await;
}

#[tokio::test]
async fn onboarding_queue_old_welcome_with_the_leave_and_the_rejoin_behind_it() {
    old_welcome_stays_out_of_the_next_stay(LATE, Stored::Rejoin).await;
}

/// Until 21 October 2026 a goodbye did not say who left, so nobody can tell
/// whether they have been deleted since. The other jobs are not held up.
#[tokio::test]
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
        bench.store_welcomed_join(5, MEMBER + 1, JOINED_AT).await;
        bench.store_leave(6, MEMBER + 1, LATE).await;
        bench.world().here.insert(MEMBER, REJOINED_AT);

        let (ws, runner) = bench.start().await;
        ws.send(resumed(7)).await;
        for seq in [2, 3, 4, 6] {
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

/// Discord leaves the join time out. Then nothing tells which stay the member is
/// in.
#[tokio::test]
async fn onboarding_queue_welcome_needs_a_join_time_from_discord() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let (current, ended, unknown, unproven) = (MEMBER, MEMBER + 1, MEMBER + 2, MEMBER + 3);
        bench.store_join(2, current, JOINED_AT, RECEIPT_AT).await;
        bench.store_join(3, ended, JOINED_AT, RECEIPT_AT).await;
        bench.store_leave(4, ended, RECEIPT_AT).await;
        let job = GatewayJob {
            payload: welcome(unknown).durable_payload().unwrap(),
            occurred_at_ms: RECEIPT_AT,
        };
        bench.store_dispatch(5, vec![], Some(job)).await;
        let recorded = vec![fact(EventType::MemberJoin, unproven, JOINED_AT)];
        let job = GatewayJob {
            payload: welcome(unproven).durable_payload().unwrap(),
            occurred_at_ms: RECEIPT_AT,
        };
        bench.store_dispatch(6, recorded, Some(job)).await;
        bench.world().hide_join_times = true;
        bench.world().here.insert(current, JOINED_AT);
        for member in [ended, unknown, unproven] {
            bench.world().here.insert(member, REJOINED_AT);
        }
        let (ws, runner) = bench.start().await;
        ws.send(resumed(7)).await;
        for seq in 2..=6 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert!(bench.welcomed().is_empty(), "{:?}", bench.welcomed());
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// An earlier version stored the welcome without the proof of the stay. The member
/// may have opted out and in again since, or a restore may have brought the record
/// back, and nothing says so. Discord's join time matches the record.
#[tokio::test]
async fn onboarding_queue_welcome_from_an_earlier_version_is_not_sent() {
    let bench = Bench::new().await;
    let result = bounded(async {
        for n in 0..2 {
            let (seq, member) = (n + 2, MEMBER + n);
            bench.store_join(seq, member, JOINED_AT, RECEIPT_AT).await;
            bench.world().here.insert(member, JOINED_AT);
        }
        sqlx::query("UPDATE gateway_onboarding_jobs SET payload = $1 WHERE seq = 2")
            .bind(welcome(MEMBER).durable_payload().unwrap())
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (ws, runner) = bench.start().await;
        ws.send(resumed(4)).await;
        for seq in 2..=3 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.welcomed(), [MEMBER + 1], "only the one with proof");

        leaves(&bench, &ws).await;
        joins(&bench, &ws).await;
        assert_eq!(bench.welcomed(), [MEMBER + 1, MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Discord sometimes sends a join two or three times, and each time says about 0.4
/// seconds more (discord-api-docs issue 3377). The last one counts.
#[tokio::test]
async fn onboarding_queue_join_that_discord_repeats_brings_one_welcome_and_one_goodbye() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let last = JOINED_AT + 800;
        bench.world().here.insert(MEMBER, last);
        let (ws, runner) = bench.start().await;
        for (seq, joined_at) in [(2, JOINED_AT), (3, JOINED_AT + 400), (4, last)] {
            ws.send(join(seq, MEMBER, joined_at)).await;
        }
        for seq in 2..=4 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.welcomed(), [MEMBER]);
        assert_eq!(leaves(&bench, &ws).await, 1);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// A server without any member record is no exception.
#[tokio::test]
async fn onboarding_queue_old_welcome_needs_a_record_in_an_empty_server_too() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let job = GatewayJob {
            payload: welcome(MEMBER).durable_payload().unwrap(),
            occurred_at_ms: RECEIPT_AT,
        };
        bench.store_dispatch(2, vec![], Some(job)).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (ws, runner) = bench.start().await;
        ws.send(resumed(3)).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        assert!(bench.welcomed().is_empty());
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());

        ws.send(join(4, MEMBER, JOINED_AT)).await;
        assert_eq!(bench.settled(4).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), [MEMBER], "their own join still counts");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Three members left. One came back, and the bot has not heard of it yet. For
/// one Discord still answers with the stay that ended.
#[tokio::test]
async fn onboarding_queue_goodbye_is_only_for_members_who_stayed_away() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let (back, away, lagging) = (MEMBER, MEMBER + 1, MEMBER + 2);
        for (seq, member) in (2..).zip([back, away, lagging]) {
            bench.store_join(seq, member, JOINED_AT, RECEIPT_AT).await;
            bench.world().here.insert(member, JOINED_AT);
        }
        let (ws, runner) = bench.start().await;
        ws.send(resumed(5)).await;
        assert_eq!(bench.settled(4).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), [back, away, lagging]);

        bench.world().here.insert(back, REJOINED_AT);
        bench.world().here.remove(&away);
        for (seq, member) in (6..).zip([back, away, lagging]) {
            ws.send(left(seq, member)).await;
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.goodbyes(), 2, "one for everybody who left for good");
        assert!(
            bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty(),
            "every leave ends its stay"
        );

        ws.send(join(9, back, REJOINED_AT)).await;
        assert_eq!(bench.settled(9).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), [back, away, lagging, back]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member left, and Discord still finds them. Only the exact join time of the
/// stay that ended says that they are not back.
#[tokio::test]
async fn onboarding_queue_goodbye_is_not_sent_while_the_member_may_be_back() {
    let bench = Bench::new().await;
    let result = bounded(async {
        for (seq, member, since) in [
            (2, MEMBER, JOINED_AT + 400),
            (3, MEMBER + 1, JOINED_AT + 400),
            (4, MEMBER + 2, JOINED_AT),
        ] {
            bench.store_welcomed_join(seq, member, JOINED_AT).await;
            bench.world().here.insert(member, since);
        }
        let (ws, runner) = bench.start().await;
        let mut sent = vec![];
        for (seq, member, hidden) in [
            (5, MEMBER, false),
            (6, MEMBER + 1, true),
            (7, MEMBER + 2, false),
        ] {
            bench.world().hide_join_times = hidden;
            let before = bench.goodbyes();
            ws.send(left(seq, member)).await;
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
            sent.push(bench.goodbyes() - before);
        }
        assert_eq!(sent, [0, 0, 1], "another time, no time, the same time");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The members opt out and in again while their welcomes wait, or after one was
/// cut. No old job may wake up, and their next real join is a normal one.
async fn opt_out_and_back_in_wakes_nothing(cut: bool) {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        if cut {
            bench.world().post_delay = Duration::from_secs(30);
            let (ws, runner) = bench.start().await;
            ws.send(join(2, MEMBER, JOINED_AT)).await;
            wait_request(&bench.mock, "POST", WELCOMES).await;
            runner.stop().await;
            bench.world().post_delay = Duration::ZERO;
        } else {
            bench.store_join(2, MEMBER, JOINED_AT, RECEIPT_AT).await;
        }
        let sent = usize::from(cut);
        bench.opt_out_and_back_in(MEMBER).await;
        let (ws, runner) = bench.start().await;
        ws.send(resumed(3)).await;
        let state = if cut { "interrupted" } else { "completed" };
        assert_eq!(bench.settled(2).await, (state.into(), 1));
        assert_eq!(bench.welcomed().len(), sent, "nothing wakes up");
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());

        bench.world().here.remove(&MEMBER);
        ws.send(left(4, MEMBER)).await;
        assert_eq!(bench.settled(4).await, ("completed".into(), 1));
        bench.world().here.insert(MEMBER, REJOINED_AT);
        ws.send(join(5, MEMBER, REJOINED_AT)).await;
        ws.send(join(6, MEMBER, REJOINED_AT)).await;
        for seq in 5..=6 {
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.welcomed().len(), sent + 1, "one for the new stay");
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_opt_out_and_back_in_does_not_wake_a_queued_welcome() {
    opt_out_and_back_in_wakes_nothing(false).await;
}

#[tokio::test]
async fn onboarding_queue_opt_out_and_back_in_does_not_wake_a_cut_welcome() {
    opt_out_and_back_in_wakes_nothing(true).await;
}

#[tokio::test]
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
            .bind(server().to_string())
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

#[tokio::test]
async fn onboarding_queue_cut_welcome_does_not_suppress_a_rejoin_after_a_missed_leave() {
    recover_cut_welcome(REJOINED_AT, false, &[MEMBER, MEMBER], "channel:12").await;
}

#[tokio::test]
async fn onboarding_queue_cut_welcome_covers_a_repeated_join() {
    recover_cut_welcome(JOINED_AT + 400, false, &[MEMBER], "channel:unconfirmed").await;
}

#[tokio::test]
async fn onboarding_queue_cut_welcome_survives_truncated_json() {
    recover_cut_welcome(JOINED_AT, true, &[MEMBER], "channel:unconfirmed").await;
}

async fn recover_cut_welcome(second_join: i64, truncate: bool, expected: &[u64], source: &str) {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.world().post_delay = Duration::from_secs(30);
        let (ws, runner) = bench.start().await;
        ws.send(join(2, MEMBER, JOINED_AT)).await;
        wait_request(&bench.mock, "POST", WELCOMES).await;

        bench.world().here.insert(MEMBER, second_join);
        ws.send(join(3, MEMBER, second_join)).await;
        saved(&bench, 3).await;
        runner.stop().await;
        drop(ws);

        if truncate {
            let changed = sqlx::query(
                "UPDATE gateway_onboarding_jobs SET payload = left(payload, -2) WHERE seq = 2",
            )
            .execute(bench.db.pool())
            .await
            .unwrap();
            assert_eq!(changed.rows_affected(), 1);
        }
        bench.world().post_delay = Duration::ZERO;
        let (ws, runner) = bench.start().await;
        ws.send(resumed(4)).await;
        assert_eq!(bench.settled(2).await, ("interrupted".into(), 1));
        assert_eq!(bench.settled(3).await, ("completed".into(), 1));
        ws.send(join(5, MEMBER, second_join)).await;
        assert_eq!(bench.settled(5).await, ("completed".into(), 1));

        assert_eq!(bench.welcomed(), expected);
        let receipts: Vec<(String, String)> =
            sqlx::query_as("SELECT member_id, source FROM events WHERE event_type = $1")
                .bind(EVENT_ONBOARDING_PROMPTED)
                .fetch_all(bench.db.pool())
                .await
                .unwrap();
        assert_eq!(receipts, [(MEMBER.to_string(), source.to_owned())]);
        assert_eq!(bench.open_jobs().await, 0);
        assert!(!runner.task.is_finished());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn interruption_repeated_join_at_welcome_boundary() {
    use crate::gateway_tests::schedule::Schedule;

    let bench = Bench::new().await;
    let result = bounded(async {
        let mut joins = Schedule::new([0, 1_000]);
        joins.repeat(1);
        let (before, after) = joins.stop_after(2);
        bench.world().post_delay = Duration::from_secs(30);
        let (ws, runner) = bench.start().await;
        for (seq, &offset) in (2..).zip(before) {
            let stamp = JOINED_AT + offset;
            bench.world().here.insert(MEMBER, stamp);
            ws.send(join(seq, MEMBER, stamp)).await;
            if seq == 2 {
                wait_request(&bench.mock, "POST", WELCOMES).await;
            }
            super::restart::saved(&bench, seq).await;
        }
        runner.stop().await;
        drop(ws);

        bench.world().post_delay = Duration::ZERO;
        let (ws, runner) = bench.start().await;
        ws.send(resumed(4)).await;
        assert_eq!(bench.settled(2).await, ("interrupted".into(), 1));
        assert_eq!(bench.settled(3).await, ("completed".into(), 1));
        // Recovery can date the receipt later than either join.
        let prompted_at: i64 = sqlx::query_scalar(
            "SELECT (extract(epoch FROM occurred_at) * 1000)::bigint FROM events
             WHERE event_type = $1 AND member_id = $2",
        )
        .bind(EVENT_ONBOARDING_PROMPTED)
        .bind(MEMBER.to_string())
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        for (seq, &offset) in (5..).zip(after) {
            let stamp = prompted_at + offset;
            bench.world().here.insert(MEMBER, stamp);
            ws.send(join(seq, MEMBER, stamp)).await;
            assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        }
        assert_eq!(bench.welcomed(), [MEMBER]);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);

        // One millisecond later the receipt belongs to a previous stay.
        let next_stay = bench.world().here[&MEMBER] + 1;
        bench.world().here.insert(MEMBER, next_stay);
        ws.send(join(6, MEMBER, next_stay)).await;
        assert_eq!(bench.settled(6).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), [MEMBER, MEMBER]);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
