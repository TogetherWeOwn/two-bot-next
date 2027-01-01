//! Discord has begun the session of the new process, and has not sent it the list of the
//! server yet. It tells only the old process who joins and leaves until it makes that list,
//! and both from then on (#3780).

use super::*;

const REJOINED_AFTER: i64 = 1_500;

/// Who gets the join and the leave, and who saves them first.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Gets {
    OnlyOld,
    BothOldFirst,
    BothNewFirst,
}

/// The two processes, once the new one saved READY.
struct Two {
    old_link: Link,
    old: Runner,
    link: Link,
    new: Runner,
    /// When the member joined. The welcome is out.
    joined_at: i64,
}

async fn two(bench: &Bench, discord: &Discord) -> Two {
    let (old_link, old) = discord.old_process(bench).await;
    let joined_at = now_millis_for_test() + 1;
    bench.world().here.insert(MEMBER, joined_at);
    old_link.send(join(4, MEMBER, joined_at)).await;
    assert_eq!(bench.settled(4).await, ("completed".into(), 1));

    let (mut link, new) = discord.refused_process(bench).await;
    assert_eq!(link.greet().await["op"], 2);
    let mut begins = ready(&discord.url, "next");
    begins["d"]["guilds"] = json!([{"id":server().to_string(),"unavailable":true}]);
    link.send(begins).await;
    assert!(bench.reaches(&new, "next", 1).await);
    Two {
        old_link,
        old,
        link,
        new,
        joined_at,
    }
}

impl Bench {
    /// Wait until the old process saved this. It has a row of its own now.
    async fn old_saved(&self, runner: &Runner, sequence: i64) {
        loop {
            let saved: Option<i64> =
                sqlx::query_scalar("SELECT seq FROM gateway_sessions WHERE session_id = $1")
                    .bind(SESSION)
                    .fetch_optional(self.db.pool())
                    .await
                    .unwrap();
            if saved >= Some(sequence) {
                return;
            }
            assert!(!runner.task.is_finished(), "the old process stopped");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Joins, leaves, welcomes and goodbyes, once the queue is empty.
    async fn members(&self) -> (Vec<u64>, Vec<u64>, Vec<u64>, usize) {
        while self.open_jobs().await > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (
            self.recorded("member_join").await,
            self.recorded("member_leave").await,
            self.welcomed(),
            self.goodbyes(),
        )
    }

    async fn jobs(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM gateway_onboarding_jobs")
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
}

/// One member leaves and another one joins. Each is stored once, with one goodbye and one
/// welcome.
async fn stored_once(gets: Gets) {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let bots = two(&bench, &discord).await;
        let newcomer_at = now_millis_for_test() + 1;
        bench.world().here.remove(&MEMBER);
        bench.world().here.insert(NEWCOMER, newcomer_at);
        let to_old = async || {
            bots.old_link.send(left(5, MEMBER)).await;
            bots.old_link.send(join(6, NEWCOMER, newcomer_at)).await;
            bench.old_saved(&bots.old, 6).await;
        };
        if gets != Gets::BothNewFirst {
            to_old().await;
        }
        if gets == Gets::OnlyOld {
            bots.link.send(list(2, &[])).await;
            assert!(bench.reaches(&bots.new, "next", 2).await);
        } else {
            // Discord made the list before all that.
            let since = Some(bots.joined_at);
            bots.link.send(lost_session::snapshot(2, since)).await;
            bots.link.send(left(3, MEMBER)).await;
            bots.link.send(join(4, NEWCOMER, newcomer_at)).await;
            assert!(bench.reaches(&bots.new, "next", 4).await);
        }
        if gets == Gets::BothNewFirst {
            to_old().await;
        }
        let (joins, leaves, welcomes, goodbyes) = bench.members().await;
        assert_eq!(
            (joins, leaves, welcomes),
            (vec![MEMBER, NEWCOMER], vec![MEMBER], vec![MEMBER, NEWCOMER]),
            "{gets:?}"
        );
        // The new process cannot prove a stay from before its session.
        let proven = usize::from(gets != Gets::BothNewFirst);
        assert_eq!((goodbyes, bench.jobs().await), (proven, 3), "{gets:?}");
        bots.new.stop().await;
        bots.old.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_join_and_leave_before_the_list_are_stored() {
    stored_once(Gets::OnlyOld).await;
}

#[tokio::test]
async fn onboarding_queue_join_and_leave_that_the_old_process_saves_first_count_once() {
    stored_once(Gets::BothOldFirst).await;
}

#[tokio::test]
async fn onboarding_queue_join_and_leave_that_the_new_process_saves_first_count_once() {
    stored_once(Gets::BothNewFirst).await;
}

/// The member leaves, is back after a moment and leaves again. Discord makes the list after
/// the first leave, so only the old process gets that one. Both get the rest.
#[tokio::test]
async fn onboarding_queue_quick_return_between_two_processes_counts() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let bots = two(&bench, &discord).await;
        let rejoined_at = now_millis_for_test() + REJOINED_AFTER;
        bench.world().here.insert(MEMBER, rejoined_at);
        bots.old_link.send(left(5, MEMBER)).await;
        tokio::time::sleep(Duration::from_millis(REJOINED_AFTER as u64)).await;
        bots.old_link.send(join(6, MEMBER, rejoined_at)).await;
        bench.old_saved(&bots.old, 6).await;
        bots.link.send(list(2, &[])).await;
        bots.link.send(join(3, MEMBER, rejoined_at)).await;
        assert!(bench.reaches(&bots.new, "next", 3).await);
        let (joins, leaves, welcomes, _) = bench.members().await;
        assert_eq!(
            (joins, leaves, welcomes),
            (vec![MEMBER; 2], vec![MEMBER], vec![MEMBER; 2])
        );

        bench.world().here.remove(&MEMBER);
        bots.link.send(left(4, MEMBER)).await;
        assert!(bench.reaches(&bots.new, "next", 4).await);
        bots.old_link.send(left(7, MEMBER)).await;
        bench.old_saved(&bots.old, 7).await;
        assert_eq!(bench.members().await.1, [MEMBER; 2]);
        // Two leaves and a return on top of the first join.
        assert_eq!(bench.jobs().await, 4);
        bots.new.stop().await;
        bots.old.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member opts out before the old process hears that they left. It stores nothing
/// about them and says no goodbye, and goes on with other members.
#[tokio::test]
async fn onboarding_queue_opt_out_holds_before_the_list() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let bots = two(&bench, &discord).await;
        let db = CutoverDb::from_pool(bench.db.pool().clone());
        let (guild, member) = (server().to_string(), MEMBER.to_string());
        opt_out_member(&db, &guild, &member, "handoff-test")
            .await
            .unwrap();
        bench.world().here.remove(&MEMBER);
        bots.old_link.send(left(5, MEMBER)).await;
        let newcomer_at = now_millis_for_test() + 1;
        bench.world().here.insert(NEWCOMER, newcomer_at);
        bots.old_link.send(join(6, NEWCOMER, newcomer_at)).await;
        bench.old_saved(&bots.old, 6).await;
        let (joins, leaves, _, goodbyes) = bench.members().await;
        assert_eq!((joins, leaves, goodbyes), (vec![NEWCOMER], vec![], 0));
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM members WHERE member_id = $1")
            .bind(&member)
            .fetch_one(bench.db.pool())
            .await
            .unwrap();
        assert_eq!(rows, 0);
        bots.new.stop().await;
        bots.old.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member is erased. What the old process hears after that can be from before it, so
/// it stops, and nothing about them comes back.
#[tokio::test]
async fn onboarding_queue_erasure_holds_before_the_list() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let bots = two(&bench, &discord).await;
        bench.erase(MEMBER).await;
        bench.world().here.remove(&MEMBER);
        bots.old_link.send(left(5, MEMBER)).await;
        let refusal = failure(bots.old).await;
        assert!(refusal.contains("record changed from outside"), "{refusal}");
        bots.new.stop().await;
        assert!(bench.recorded("member_join").await.is_empty());
        assert!(bench.recorded("member_leave").await.is_empty());
        assert_eq!(bench.goodbyes(), 0);
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_return_before_leave_receipt_is_still_a_new_stay() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let discord = Discord::new().await;
        let bots = two(&bench, &discord).await;
        bots.link.send(list(2, &[])).await;
        let first = now_millis_for_test() - 950;
        let back = first + 900;
        bench.world().here.insert(NEWCOMER, back);
        bots.link.send(join(3, NEWCOMER, first)).await;
        bots.link.send(left(4, NEWCOMER)).await;
        bots.link.send(join(5, NEWCOMER, back)).await;
        assert!(bench.reaches(&bots.new, "next", 5).await);
        assert_eq!(bench.recorded("member_join").await.len(), 3);
        assert_eq!(bench.jobs().await, 4);
        let present: bool =
            sqlx::query_scalar("SELECT left_at IS NULL FROM members WHERE member_id = $1")
                .bind(NEWCOMER.to_string())
                .fetch_one(bench.db.pool())
                .await
                .unwrap();
        assert!(present);
        bots.new.stop().await;
        bots.old.stop().await;
    })
    .await;
    bench.finish(result).await;
}
