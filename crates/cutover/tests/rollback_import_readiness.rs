//! The readiness probe between a restore or a rollback import and the next id that
//! the target allocates, with the real archives, import and live query.

use std::path::{Path, PathBuf};
use std::process::Command;

use sqlx::PgPool;
use two_bot_core::backup::dump::{dump, restore};
use two_bot_cutover::rollback_import::{apply_import, parse_import};
use two_bot_testsupport::TestDatabase;

const JOURNAL: &str = include_str!("../../store/migrations/0406_rollback_journal.sql");
const ISSUE_THREE_IDS: &str = "
    INSERT INTO events (event_type, guild_id, occurred_at, source, idempotency_key)
    SELECT 'member_joined', '1', now(), 'test', n::text FROM generate_series(1, 3) n;
    INSERT INTO rollback_journal (table_name, row_identity, op)
    SELECT 'events', n::text, 'insert' FROM generate_series(1, 3) n;";

async fn database() -> TestDatabase {
    let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
    TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated database")
}

/// One archive in a directory of its own, which is how the probe finds it.
struct Archive(PathBuf);

impl Archive {
    async fn of(db: &TestDatabase, label: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("{}-{label}", db.name()));
        std::fs::create_dir(&directory).unwrap();
        let archive = Self(directory);
        dump(db.pool(), &archive.path()).await.unwrap();
        archive
    }

    fn path(&self) -> PathBuf {
        self.0.join("two-funnel-saved.ndjson.gz")
    }

    /// What the probe says about this archive and the live sequences of `pool`.
    async fn verdict(&self, pool: &PgPool) -> String {
        let query = probe(&["--print-sequences-query".as_ref()]);
        let query = query.trim().trim_end_matches(';');
        let live: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT live::text FROM ({query}) AS result(live)"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        let sequences = self.0.join("sequences.json");
        std::fs::write(&sequences, live).unwrap();
        probe(&[
            "--backup-dir".as_ref(),
            &self.0,
            "--sequences".as_ref(),
            &sequences,
        ])
        .lines()
        .find(|line| line.contains(" sequences: "))
        .unwrap()
        .to_owned()
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn probe(arguments: &[&Path]) -> String {
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env_remove("STAGING_WORKER_URL")
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/rollback_readiness_probe.py"),
        )
        .args(arguments)
        .output()
        .unwrap();
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// A database that issued three ids, with a v22 archive from before and a v23 archive
/// from after that.
async fn issued_three_ids() -> (TestDatabase, Archive, Archive) {
    let db = database().await;
    // Without the journal table a dump still has the v22 format.
    let v22 = Archive::of(&db, "v22").await;
    sqlx::raw_sql(JOURNAL).execute(db.pool()).await.unwrap();
    let verdict = v22.verdict(db.pool()).await;
    assert!(verdict.starts_with("PASS "), "never used: {verdict}");
    sqlx::raw_sql(ISSUE_THREE_IDS)
        .execute(db.pool())
        .await
        .unwrap();
    let v23 = Archive::of(&db, "v23").await;
    (db, v22, v23)
}

#[tokio::test]
async fn imported_ids_count_as_issued_before_the_next_allocation() {
    let (db, v22, v23) = issued_three_ids().await;
    let export = r#"{"table":"rollback_journal","row":{"id":4,"table_name":"events","row_identity":"4","op":"insert","pre_image":null,"recorded_at":"2026-12-27T12:00:00+00:00"}}"#;
    let outcome = apply_import(db.pool(), &parse_import(export).unwrap())
        .await
        .unwrap();
    assert_eq!(outcome.inserted, 1);
    for (archive, stale) in [
        (&v22, "rollback_journal.id (live 4, not in the backup"),
        (&v23, "rollback_journal.id (live 4 > manifest 3"),
    ] {
        let verdict = archive.verdict(db.pool()).await;
        assert!(verdict.contains(stale), "{verdict}");
    }
    let renewed = Archive::of(&db, "renewed").await;
    let verdict = renewed.verdict(db.pool()).await;
    assert!(verdict.starts_with("PASS "), "{verdict}");

    let next: i64 = sqlx::query_scalar("SELECT nextval('rollback_journal_id_seq')")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(next, 5);
    db.close().await.unwrap();
}

#[tokio::test]
async fn restored_ids_count_as_issued_before_the_next_allocation() {
    let (source, v22, v23) = issued_three_ids().await;
    let target = database().await;
    sqlx::raw_sql(JOURNAL).execute(target.pool()).await.unwrap();
    assert!(restore(target.pool(), &v23.path()).await.unwrap().ok);
    let verdict = v23.verdict(target.pool()).await;
    assert!(verdict.starts_with("PASS "), "{verdict}");
    let verdict = v22.verdict(target.pool()).await;
    for stale in [
        "events.id (live 3 > manifest 1",
        "rollback_journal.id (live 3, not in the backup",
    ] {
        assert!(verdict.contains(stale), "{verdict}");
    }
    for db in [source, target] {
        db.close().await.unwrap();
    }
}
