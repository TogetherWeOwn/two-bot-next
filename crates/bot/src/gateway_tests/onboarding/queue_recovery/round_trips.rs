//! A restore and a rollback import bring back what the bot recorded before an
//! erasure or an opt-out. They must not bring back the proof of a stay.

use std::path::PathBuf;

use two_bot_core::backup::dump::{dump, restore};
use two_bot_cutover::rollback_delta::export_delta;
use two_bot_cutover::rollback_import::{apply_import, parse_import};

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
}

impl Meanwhile {
    async fn happens(self, bench: &Bench) {
        match self {
            Self::Nothing => {}
            Self::DeletedAgain => delete_member(bench, "400000000000000001").await,
            Self::ErasedByAnOperator => bench.erase(MEMBER).await,
            Self::OptedOutAndBackIn => bench.opt_out_and_back_in(MEMBER).await,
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
    for meanwhile in [
        Meanwhile::Nothing,
        Meanwhile::DeletedAgain,
        Meanwhile::ErasedByAnOperator,
        Meanwhile::OptedOutAndBackIn,
    ] {
        eprintln!("{meanwhile:?}");
        stay_through_a_round_trip(Kind::Archive, meanwhile).await;
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable agent-testdb; local mock Discord only"]
async fn onboarding_queue_rollback_import_ends_the_proof() {
    for meanwhile in [
        Meanwhile::Nothing,
        Meanwhile::DeletedAgain,
        Meanwhile::ErasedByAnOperator,
        Meanwhile::OptedOutAndBackIn,
    ] {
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
