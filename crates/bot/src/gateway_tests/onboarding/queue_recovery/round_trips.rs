//! A restore and a rollback import bring back what the bot recorded before an
//! erasure or an opt-out. They must not bring back the proof of a stay.

use std::path::PathBuf;

use two_bot_core::backup::dump::{dump, restore};
use two_bot_core::funnel::now_millis_for_test;
use two_bot_cutover::rollback_delta::export_delta;
use two_bot_cutover::rollback_import::{apply_import, parse_import};

use super::erasure::{opens_the_picker, rules};
use super::lost_session::{start_after, wait_too_long};
use super::restart::{delete_member, joins, leaves, next_start_sends_nothing_more, saved};
use super::*;

#[derive(Clone, Copy, Debug)]
enum Kind {
    Archive,
    RollbackExport,
}

/// What the bot had recorded at one time.
enum Backup {
    Archive(PathBuf),
    RollbackExport(String),
}

impl Backup {
    async fn take(kind: Kind, bench: &Bench) -> Self {
        match kind {
            Kind::Archive => Self::archive(bench).await,
            Kind::RollbackExport => Self::rollback_export(bench).await,
        }
    }

    async fn archive(bench: &Bench) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "two-bot-round-trip-{}-{}.ndjson.gz",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        dump(bench.db.pool(), &path).await.unwrap();
        Self::Archive(path)
    }

    async fn rollback_export(bench: &Bench) -> Self {
        let mut lines = String::new();
        let mut keep = |line: String| {
            lines.push_str(&line);
            lines.push('\n');
            Ok(())
        };
        export_delta(bench.db.pool(), "2020-01-01T00:00:00Z", &mut keep)
            .await
            .unwrap();
        Self::RollbackExport(lines)
    }

    async fn bring_back(&self, bench: &Bench) {
        match self {
            Self::Archive(path) => assert!(restore(bench.db.pool(), path).await.unwrap().ok),
            Self::RollbackExport(lines) => {
                let rows = parse_import(lines).unwrap();
                apply_import(bench.db.pool(), &rows).await.unwrap();
            }
        }
    }
}

impl Drop for Backup {
    fn drop(&mut self) {
        if let Self::Archive(path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// What happens after the backup was made and before it is brought back.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    Nothing,
    DeletedAgain,
    ErasedByAnOperator,
    OptedOutAndBackIn,
    OptedOut,
}

const ALL: [Meanwhile; 4] = [
    Meanwhile::Nothing,
    Meanwhile::DeletedAgain,
    Meanwhile::ErasedByAnOperator,
    Meanwhile::OptedOutAndBackIn,
];

impl Meanwhile {
    async fn happens(self, bench: &Bench) {
        match self {
            Self::Nothing => {}
            Self::DeletedAgain => delete_member(bench, "400000000000000001").await,
            Self::ErasedByAnOperator => bench.erase(MEMBER).await,
            Self::OptedOutAndBackIn => bench.opt_out_and_back_in(MEMBER).await,
            Self::OptedOut => {
                let db = CutoverDb::from_pool(bench.db.pool().clone());
                let (guild, member) = (server().to_string(), MEMBER.to_string());
                opt_out_member(&db, &guild, &member, "queue-recovery-test")
                    .await
                    .unwrap();
            }
        }
    }
}

async fn proven_stays(bench: &Bench) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM members WHERE stay_proven")
        .fetch_one(bench.db.pool())
        .await
        .unwrap()
}

/// The member stays through all of it, and leaves afterwards.
async fn stay_through_a_round_trip(kind: Kind, meanwhile: Meanwhile) {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        delete_member(&bench, "400000000000000000").await;
        let (ws, runner) = bench.start().await;
        joins(&bench, &ws).await;
        runner.stop().await;
        assert_eq!(proven_stays(&bench).await, 1);

        let backup = Backup::take(kind, &bench).await;
        meanwhile.happens(&bench).await;
        backup.bring_back(&bench).await;
        let joins_on_record: i64 =
            sqlx::query_scalar("SELECT count(*) FROM members WHERE joined_at IS NOT NULL")
                .fetch_one(bench.db.pool())
                .await
                .unwrap();
        assert_eq!(joins_on_record, 1, "the record is back");
        assert_eq!(proven_stays(&bench).await, 0, "but not its proof");

        let (ws, runner) = bench.start().await;
        assert_eq!(leaves(&bench, &ws).await, 0);
        joins(&bench, &ws).await;
        runner.stop().await;
        let (ws, runner) = bench.start().await;
        assert_eq!(leaves(&bench, &ws).await, 1, "a new join has its own proof");
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_restore_ends_the_proof() {
    for meanwhile in ALL {
        eprintln!("{meanwhile:?}");
        stay_through_a_round_trip(Kind::Archive, meanwhile).await;
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_rollback_import_ends_the_proof() {
    for meanwhile in ALL {
        eprintln!("{meanwhile:?}");
        stay_through_a_round_trip(Kind::RollbackExport, meanwhile).await;
    }
}

/// Discord refuses the goodbye, and the bot stops. The queue is not part of a
/// backup, so the goodbye still waits when the record is brought back. Returns
/// how many more goodbyes Discord gets.
async fn goodbyes_after_a_round_trip(kind: Kind, deleted: bool, meanwhile: Meanwhile) -> usize {
    let bench = Bench::new().await;
    let mut sent = 0;
    let result = bounded_by(Duration::from_secs(60), async {
        if deleted {
            delete_member(&bench, "400000000000000000").await;
        }
        let (ws, runner) = bench.start().await;
        joins(&bench, &ws).await;
        bench.world().refuse_posts = true;
        bench.world().here.remove(&MEMBER);
        let seq = bench.sequence().await + 1;
        ws.send(left(seq, MEMBER)).await;
        let reason = failure(runner).await;
        assert!(
            reason.contains("onboarding worker failed (discord)"),
            "{reason}"
        );
        drop(ws);
        bench.world().refuse_posts = false;
        let refused = bench.goodbyes();
        assert_eq!(refused, 1);

        let backup = Backup::take(kind, &bench).await;
        meanwhile.happens(&bench).await;
        backup.bring_back(&bench).await;
        assert_eq!(bench.open_jobs().await, 1);

        let (ws, runner) = bench.start().await;
        ws.send(resumed(seq + 1)).await;
        saved(&bench, seq + 1).await;
        assert_eq!(bench.settled(seq).await, ("completed".into(), 2));
        runner.stop().await;
        sent = bench.goodbyes() - refused;
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    bench.finish(result).await;
    sent
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_round_trip_ends_the_proof_of_a_queued_goodbye() {
    for kind in [Kind::Archive, Kind::RollbackExport] {
        let sent = goodbyes_after_a_round_trip(kind, true, Meanwhile::OptedOutAndBackIn).await;
        assert_eq!(sent, 0, "{kind:?}");
    }
}

/// The record that comes back does not say whether the member opted out since.
#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_round_trip_without_a_deletion_ends_the_proof_too() {
    let mut sent = vec![];
    for kind in [Kind::Archive, Kind::RollbackExport] {
        for meanwhile in [Meanwhile::Nothing, Meanwhile::OptedOutAndBackIn] {
            if goodbyes_after_a_round_trip(kind, false, meanwhile).await > 0 {
                sent.push(format!("{kind:?} {meanwhile:?}"));
            }
        }
    }
    assert!(sent.is_empty(), "goodbyes without proof: {sent:?}");
}

/// Why a welcome is due once the record is back.
#[derive(Clone, Copy, Debug)]
enum Due {
    /// The member accepts the rules only then.
    AcceptedRules,
    /// Discord refused it before, and it waits in the queue.
    StillQueued,
}

/// The member is in one stay all the time, and Discord gives exactly the join time
/// that is on record. Returns the welcomes and goodbyes of that stay from the time
/// when the record is back.
async fn sent_in_the_same_stay(kind: Kind, due: Due, meanwhile: Meanwhile) -> (usize, usize) {
    let bench = Bench::new().await;
    let mut sent = (0, 0);
    let result = bounded_by(Duration::from_secs(60), async {
        let since = now_millis_for_test() + 1;
        bench.world().here.insert(MEMBER, since);
        let (ws, runner) = bench.start().await;
        let mut joined = join(2, MEMBER, since);
        match due {
            Due::AcceptedRules => {
                joined["d"]["pending"] = true.into();
                ws.send(joined).await;
                assert_eq!(bench.settled(2).await, ("completed".into(), 1));
                runner.stop().await;
            }
            Due::StillQueued => {
                bench.world().refuse_posts = true;
                ws.send(joined).await;
                failure(runner).await;
                bench.world().refuse_posts = false;
            }
        }
        drop(ws);
        let refused = bench.welcomed().len();
        assert_eq!(proven_stays(&bench).await, 1);

        let backup = Backup::take(kind, &bench).await;
        meanwhile.happens(&bench).await;
        backup.bring_back(&bench).await;
        let on_record: i64 = sqlx::query_scalar(
            "SELECT (extract(epoch FROM joined_at) * 1000)::bigint FROM members
             WHERE member_id = $1",
        )
        .bind(MEMBER.to_string())
        .fetch_one(bench.db.pool())
        .await
        .unwrap();
        assert_eq!(on_record, since, "exactly what Discord says");

        // The bot notices the accepted rules only if this start describes the server.
        wait_too_long(&bench).await;
        let (ws, runner) = start_after(&bench, &[]).await;
        opens_the_picker(&bench).await;
        if matches!(due, Due::AcceptedRules) {
            let seq = bench.sequence().await;
            ws.send(rules(seq + 1, true, since)).await;
            ws.send(rules(seq + 2, false, since)).await;
            assert_eq!(bench.settled(seq + 2).await, ("completed".into(), 1));
        }
        opens_the_picker(&bench).await;
        let goodbyes = leaves(&bench, &ws).await;
        let welcomes = bench.welcomed().len();
        sent = (welcomes - refused, goodbyes);

        let due = usize::from(!still_opted_out(&bench).await);
        joins(&bench, &ws).await;
        assert_eq!(bench.welcomed().len(), welcomes + due, "one welcome");
        assert_eq!(leaves(&bench, &ws).await, goodbyes + due, "one goodbye");
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
        assert_eq!(bench.welcomed().len(), welcomes + due);
    })
    .await;
    bench.finish(result).await;
    sent
}

/// An archive brings back the opt-outs of its own time too.
async fn still_opted_out(bench: &Bench) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT FROM privacy_opt_outs WHERE member_id = $1)")
        .bind(MEMBER.to_string())
        .fetch_one(bench.db.pool())
        .await
        .unwrap()
}

/// The record that comes back does not say whether the member was erased or opted
/// out since, so the exact join time does not say that either.
async fn round_trip_brings_no_message(due: Due) {
    let mut sent = vec![];
    for kind in [Kind::Archive, Kind::RollbackExport] {
        for meanwhile in ALL.into_iter().chain([Meanwhile::OptedOut]) {
            let case = sent_in_the_same_stay(kind, due, meanwhile).await;
            if case != (0, 0) {
                sent.push(format!("{kind:?} {meanwhile:?} {case:?}"));
            }
        }
    }
    assert!(sent.is_empty(), "welcomes and goodbyes: {sent:#?}");
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_rules_accepted_after_a_round_trip_bring_no_welcome() {
    round_trip_brings_no_message(Due::AcceptedRules).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_round_trip_ends_the_proof_of_a_queued_welcome() {
    round_trip_brings_no_message(Due::StillQueued).await;
}

/// A backup also holds the gateway session. The member joined after it was made,
/// opted out and opted in again, and the server lost all of that with its database.
/// If the bot went on with the session, Discord would replay the join, and it would
/// look like a new one. Returns the welcomes and goodbyes of that stay from the time
/// when the record is in a fresh database.
async fn sent_after_a_fresh_start(kind: Kind) -> (usize, usize) {
    let (lost, bench) = (Bench::new().await, Bench::new().await);
    let mut sent = (0, 0);
    let result = bounded_by(Duration::from_secs(60), async {
        let since = now_millis_for_test() + 1;
        let joined = join(3, MEMBER, since);
        lost.world().here.insert(MEMBER, since);
        let (ws, runner) = lost.start().await;
        ws.send(resumed(2)).await;
        saved(&lost, 2).await;
        let backup = Backup::take(kind, &lost).await;
        ws.send(joined.clone()).await;
        assert_eq!(lost.settled(3).await, ("completed".into(), 1));
        assert_eq!(lost.welcomed(), [MEMBER]);
        runner.stop().await;
        lost.opt_out_and_back_in(MEMBER).await;

        sqlx::query("DELETE FROM gateway_sessions")
            .execute(bench.db.pool())
            .await
            .unwrap();
        backup.bring_back(&bench).await;
        assert_eq!(bench.sequence().await, 2, "the session is back too");

        bench.world().here.insert(MEMBER, since);
        let (ws, runner) = start_after(&bench, &[joined]).await;
        opens_the_picker(&bench).await;
        let goodbyes = leaves(&bench, &ws).await;
        let welcomes = bench.welcomed().len();
        sent = (welcomes, goodbyes);

        joins(&bench, &ws).await;
        assert_eq!(bench.welcomed().len(), welcomes + 1, "one welcome");
        assert_eq!(leaves(&bench, &ws).await, goodbyes + 1, "one goodbye");
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
    })
    .await;
    lost.finish(Ok(())).await;
    bench.finish(result).await;
    sent
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_round_trip_does_not_replay_a_join_from_before_an_opt_out() {
    let mut sent = vec![];
    for kind in [Kind::Archive, Kind::RollbackExport] {
        let case = sent_after_a_fresh_start(kind).await;
        if case != (0, 0) {
            sent.push(format!("{kind:?} {case:?}"));
        }
    }
    assert!(sent.is_empty(), "welcomes and goodbyes: {sent:#?}");
}
