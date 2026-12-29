//! What the operator repeats after a restore, with the real archive, export and
//! import. Each story says what a member did before the backup and after it.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use two_bot_core::backup::dump::{dump, restore};
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::restored::{repeat_after_restore, RepeatError, Repeated};
use two_bot_cutover::privacy::{is_opted_out, opt_back_in, opt_out_member};
use two_bot_cutover::retention::{fulfill_user_deletion, request_user_deletion};
use two_bot_cutover::rollback_delta::export_delta;
use two_bot_cutover::rollback_import::{apply_import, parse_import};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1773000000000000001";
const OTHER_GUILD: &str = "1773000000000000002";
/// Erased by an operator after the backup.
const ERASED: &str = "123456789012345600";
const EXECUTE: ErasureMode = ErasureMode::Execute { actor: "test" };

#[derive(Clone, Copy)]
enum Step {
    Joins,
    OptsOut,
    OptsIn,
    AsksForDeletion,
    IsDeleted,
}
use Step::*;

struct Story {
    member: &'static str,
    before: &'static [Step],
    after: &'static [Step],
    /// Whether the rows from before the backup stay.
    keeps: bool,
    opted_out: bool,
}

const fn story(
    member: &'static str,
    before: &'static [Step],
    after: &'static [Step],
    keeps: bool,
    opted_out: bool,
) -> Story {
    Story {
        member,
        before,
        after,
        keeps,
        opted_out,
    }
}

const OPTED_OUT: Story = story("123456789012345601", &[Joins], &[OptsOut], false, true);
const OUT_AND_IN: Story = story(
    "123456789012345602",
    &[Joins],
    &[OptsOut, OptsIn, Joins],
    false,
    false,
);
const OUT_TWICE: Story = story(
    "123456789012345603",
    &[Joins, OptsOut],
    &[OptsIn, Joins, OptsOut],
    false,
    true,
);
const BACK_IN: Story = story(
    "123456789012345604",
    &[Joins, OptsOut],
    &[OptsIn, Joins],
    false,
    false,
);
/// Asked for the opt-out twice. The second time has no receipt.
const REPEATED_AND_IN: Story = story(
    "123456789012345608",
    &[Joins, OptsOut, OptsOut],
    &[OptsIn, Joins],
    false,
    false,
);
const DELETED: Story = story(
    "123456789012345605",
    &[Joins],
    &[AsksForDeletion, IsDeleted],
    false,
    false,
);
const ASKED_BEFORE: Story = story(
    "123456789012345606",
    &[Joins, AsksForDeletion],
    &[IsDeleted],
    false,
    false,
);
const NOT_DELETED_YET: Story = story(
    "123456789012345607",
    &[Joins],
    &[AsksForDeletion],
    false,
    false,
);
/// Not in [`stories`].
const AGAIN_AND_IN: Story = story(
    "123456789012345609",
    &[Joins, OptsOut],
    &[OptsIn, OptsOut, OptsIn, Joins],
    false,
    false,
);
/// Nothing to repeat for these.
const SETTLED: [Story; 5] = [
    story("123456789012345611", &[Joins], &[], true, false),
    story("123456789012345612", &[Joins, OptsOut], &[], false, true),
    story(
        "123456789012345613",
        &[Joins, OptsOut, OptsIn, Joins],
        &[],
        true,
        false,
    ),
    // The bot deletes them after its next start, as it would have without the restore.
    story(
        "123456789012345614",
        &[Joins, AsksForDeletion],
        &[],
        true,
        false,
    ),
    story(
        "123456789012345615",
        &[Joins, AsksForDeletion, IsDeleted, Joins],
        &[],
        true,
        false,
    ),
];

fn stories() -> Vec<Story> {
    let mut stories = vec![
        OPTED_OUT,
        OUT_AND_IN,
        OUT_TWICE,
        BACK_IN,
        DELETED,
        ASKED_BEFORE,
        NOT_DELETED_YET,
        REPEATED_AND_IN,
    ];
    stories.extend(SETTLED);
    stories
}

fn to_repeat() -> Repeated {
    Repeated {
        opt_outs: 3,
        opt_ins: 2,
        deletions: 3,
        operator_erasures: 1,
        ..Default::default()
    }
}

pub(super) struct Database {
    pub(super) test_db: TestDatabase,
    db: CutoverDb,
}

impl Database {
    pub(super) async fn new() -> Self {
        let url =
            std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
        let test_db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
            .await
            .expect("disposable migrated database");
        // The command has one connection to each database.
        let one = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(test_db.pool().connect_options().as_ref().clone())
            .await
            .unwrap();
        let db = CutoverDb::from_pool(one);
        Self { test_db, db }
    }

    pub(super) fn pool(&self) -> &PgPool {
        self.test_db.pool()
    }

    async fn joins(&self, guild: &str, member: &str) {
        let at: String = sqlx::query_scalar(
            "SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
        )
        .fetch_one(self.pool())
        .await
        .unwrap();
        let join = FunnelWrite {
            member_id: Some(member.to_owned()),
            guild_id: guild.to_owned(),
            event_type: "member_join".to_owned(),
            occurred_at: at,
            source: "test".to_owned(),
            metadata: None,
        };
        assert!(record_event(&self.db, &join).await.unwrap().0, "recorded");
    }

    async fn does(&self, member: &str, step: Step) {
        match step {
            Joins => self.joins(GUILD, member).await,
            OptsOut => {
                opt_out_member(&self.db, GUILD, member, "member:self-serve")
                    .await
                    .unwrap();
            }
            OptsIn => assert!(opt_back_in(&self.db, GUILD, member).await.unwrap()),
            AsksForDeletion => {
                request_user_deletion(self.pool(), GUILD, member)
                    .await
                    .unwrap();
            }
            IsDeleted => {
                let request: String = sqlx::query_scalar(
                    "SELECT request_id FROM retention_deletion_requests
                     WHERE user_id = $1 AND status = 'pending'",
                )
                .bind(member)
                .fetch_one(self.pool())
                .await
                .unwrap();
                fulfill_user_deletion(self.pool(), &request).await.unwrap();
            }
        }
    }

    pub(super) async fn before_the_backup(&self) {
        self.joins(OTHER_GUILD, OPTED_OUT.member).await;
        self.joins(GUILD, ERASED).await;
        for story in stories() {
            for step in story.before {
                self.does(story.member, *step).await;
            }
        }
        self.checkpoint("0").await;
    }

    /// The bot saves its position. Its clock can be ahead of the one here.
    async fn checkpoint(&self, ahead: &str) {
        sqlx::query(
            "INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at)
             VALUES ($1, 0, 'session', 1, 'wss://test', clock_timestamp() + $2::interval)
             ON CONFLICT (guild_id, shard_id) DO UPDATE SET updated_at = EXCLUDED.updated_at",
        )
        .bind(GUILD)
        .bind(ahead)
        .execute(self.pool())
        .await
        .unwrap();
    }

    /// The rows since the backup, as in the order of a rollback.
    async fn export(&self, since: &str, archive: &Archive) -> String {
        let path = archive.0.with_extension("export");
        let base_url = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
        let (server, _) = base_url.rsplit_once('/').unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
            .env_clear()
            .env(
                "TWO_DATABASE_URL",
                format!("{server}/{}", self.test_db.name()),
            )
            .env("TWO_DATABASE_TLS", "local-only")
            .args(["--since", since, "--backup", archive.0.to_str().unwrap()])
            .args(["--export", path.to_str().unwrap()])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{said}");
        let lines = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        lines
    }

    pub(super) async fn after_the_backup(&self) {
        erase_member(
            self.pool(),
            GUILD,
            ERASED,
            ErasureMode::Execute { actor: "1" },
        )
        .await
        .unwrap();
        for story in stories() {
            for step in story.after {
                self.does(story.member, *step).await;
            }
        }
    }

    /// The joins of a member on record, the first one first.
    async fn joined(&self, guild: &str, member: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT occurred_at::text FROM events WHERE guild_id = $1 AND member_id = $2
             ORDER BY occurred_at",
        )
        .bind(guild)
        .bind(member)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    /// A start of the gateway. It reads the saved position, and with the first event from
    /// Discord it saves a new one. After `stale`, it begins a new session.
    async fn gateway_runs(&self, session: &str, sequence: u64, stale: bool) {
        // Positions have no microseconds, so two runs must not share a millisecond.
        tokio::time::sleep(Duration::from_millis(2)).await;
        let store = GatewaySessionStore::new(self.pool().clone(), GUILD.to_owned(), 0);
        store.load_for_boot().await.unwrap();
        if stale {
            store.clear().await.unwrap();
        }
        let updated_at_ms: i64 = sqlx::query_scalar(
            "SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint",
        )
        .fetch_one(self.pool())
        .await
        .unwrap();
        let position = GatewaySession {
            session_id: session.to_owned(),
            sequence,
            resume_url: "wss://gateway.discord.gg".to_owned(),
            updated_at_ms,
        };
        store
            .commit_dispatch(&position, FunnelBatch::default())
            .await
            .unwrap();
    }

    async fn bring_back(&self, archive: &Archive) {
        assert!(restore(self.pool(), &archive.0).await.unwrap().ok);
    }

    /// As a native copy of all of it. No pool of either one works afterwards.
    pub(super) async fn becomes_a_copy_of(&self, source: &Self) {
        for database in [self, source] {
            database.db.pool().close().await;
            database.pool().close().await;
        }
        let url = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
        let mut admin = PgConnection::connect(&url).await.unwrap();
        let (copy, source) = (self.test_db.name(), source.test_db.name());
        for sql in [
            format!("DROP DATABASE {copy}"),
            format!("CREATE DATABASE {copy} TEMPLATE {source}"),
        ] {
            let sql = sqlx::AssertSqlSafe(sql);
            sqlx::query(sql).execute(&mut admin).await.unwrap();
        }
        admin.close().await.unwrap();
    }

    pub(super) async fn close(self) {
        self.db.close().await;
        self.test_db.close().await.expect("drop the database");
    }
}

struct Archive(PathBuf);

impl Archive {
    async fn of(database: &Database) -> Self {
        let name = format!("two-bot-restored-{}.ndjson.gz", database.test_db.name());
        let path = std::env::temp_dir().join(name);
        dump(database.pool(), &path).await.unwrap();
        Self(path)
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The database that was in use, and one that an archive from earlier brought back.
async fn restored_and_previous() -> (Database, Database) {
    let (previous, restored) = (Database::new().await, Database::new().await);
    previous.before_the_backup().await;
    let archive = Archive::of(&previous).await;
    previous.after_the_backup().await;
    restored.bring_back(&archive).await;
    (restored, previous)
}

#[tokio::test]
async fn a_restored_database_gets_the_later_opt_outs_and_deletions() {
    let (restored, previous) = restored_and_previous().await;
    let mut had = Vec::new();
    for story in stories() {
        had.push(restored.joined(GUILD, story.member).await);
    }
    assert!(!had[0].is_empty() && !had[4].is_empty(), "they are back");

    let dry_run = repeat_after_restore(&restored.db, &previous.db, ErasureMode::DryRun).await;
    assert_eq!(dry_run.unwrap(), to_repeat());
    for (story, had) in std::iter::zip(stories(), &had) {
        assert_eq!(restored.joined(GUILD, story.member).await, *had, "dry run");
    }
    assert!(!is_opted_out(&restored.db, GUILD, OPTED_OUT.member)
        .await
        .unwrap());

    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap(), to_repeat());
    for (story, mut had) in std::iter::zip(stories(), had) {
        let member = story.member;
        if !story.keeps {
            had.clear();
        }
        assert_eq!(restored.joined(GUILD, member).await, had, "{member}");
        let opted_out = is_opted_out(&restored.db, GUILD, member).await.unwrap();
        assert_eq!(opted_out, story.opted_out, "{member}");
    }
    let elsewhere = restored.joined(OTHER_GUILD, OPTED_OUT.member).await;
    assert_eq!(elsewhere.len(), 1, "another server keeps its record");

    let again = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    let only_by_hand = Repeated {
        operator_erasures: 1,
        ..Default::default()
    };
    assert_eq!(again.unwrap(), only_by_hand);
    restored.close().await;
    previous.close().await;
}

/// The database from before a cutover gets the rows since then from a file. The import
/// repeats the purges itself. If they were repeated before it, nothing of a member who
/// came back is lost.
#[tokio::test]
async fn an_older_database_gets_them_from_a_rollback_import() {
    let mut problems = Vec::new();
    for repeat_first in [true, false] {
        let (older, newer) = (Database::new().await, Database::new().await);
        older.before_the_backup().await;
        let archive = Archive::of(&older).await;
        newer.bring_back(&archive).await;
        let since: String = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
            .fetch_one(newer.pool())
            .await
            .unwrap();
        newer.after_the_backup().await;
        newer.checkpoint("0").await;
        let lines = newer.export(&since, &archive).await;

        if repeat_first {
            let repeated = repeat_after_restore(&older.db, &newer.db, EXECUTE).await;
            assert_eq!(repeated.unwrap(), to_repeat());
        }
        let imported = apply_import(older.pool(), &parse_import(&lines).unwrap())
            .await
            .unwrap();
        for key in &imported.divergent_keys {
            // The older database keeps its own, later cutoffs, and its own position.
            if !key.contains("_erasure_fences") && !key.contains("gateway_sessions") {
                problems.push(format!("repeated first: {repeat_first}: {key}"));
            }
        }
        for story in stories() {
            let member = story.member;
            let mut current = newer.joined(GUILD, member).await;
            if repeat_first && member == NOT_DELETED_YET.member {
                current.clear();
            }
            let joined = older.joined(GUILD, member).await;
            let out = is_opted_out(&older.db, GUILD, member).await.unwrap();
            if joined != current || out != story.opted_out {
                problems.push(format!(
                    "repeated first: {repeat_first}: {member} is out: {out}, {joined:?} and not {current:?}"
                ));
            }
        }
        // Nothing is left to do, except for the request that the bot works off.
        let then = repeat_after_restore(&older.db, &newer.db, ErasureMode::DryRun).await;
        if then.as_ref().ok() != Some(&Repeated::default()) {
            problems.push(format!("repeated first: {repeat_first}: then {then:?}"));
        }
        older.close().await;
        newer.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Somebody asks for an opt-out again in the restored database, where the member still
/// is opted out. The previous database cannot know that, so its older opt-in does not
/// count, and neither does the file of a rollback import after it.
#[tokio::test]
async fn an_opt_out_that_was_asked_for_again_here_stays() {
    let mut problems = Vec::new();
    // The second has a later receipt in the previous database, so its purge is repeated.
    let asks = [BACK_IN, REPEATED_AND_IN, AGAIN_AND_IN];
    for ahead in ["0", "1 hour"] {
        let (restored, previous) = (Database::new().await, Database::new().await);
        previous.before_the_backup().await;
        for step in AGAIN_AND_IN.before {
            previous.does(AGAIN_AND_IN.member, *step).await;
        }
        previous.checkpoint(ahead).await;
        let archive = Archive::of(&previous).await;
        let since: String = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
            .fetch_one(previous.pool())
            .await
            .unwrap();
        previous.after_the_backup().await;
        for step in AGAIN_AND_IN.after {
            previous.does(AGAIN_AND_IN.member, *step).await;
        }
        previous.checkpoint(ahead).await;
        restored.bring_back(&archive).await;
        for story in &asks {
            restored.does(story.member, OptsOut).await;
        }
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        let repeated = repeated.unwrap();
        assert_eq!(repeated.kept_opt_outs, asks.len());
        let repeated = format!("{repeated:?}");
        let lines = previous.export(&since, &archive).await;
        let mut check = Vec::new();
        for story in &asks {
            check.push(
                is_opted_out(&restored.db, GUILD, story.member)
                    .await
                    .unwrap(),
            );
        }
        apply_import(restored.pool(), &parse_import(&lines).unwrap())
            .await
            .unwrap();
        for story in &asks {
            check.push(
                is_opted_out(&restored.db, GUILD, story.member)
                    .await
                    .unwrap(),
            );
            check.push(restored.joined(GUILD, story.member).await.is_empty());
        }
        if check.contains(&false) {
            problems.push(format!("clock ahead by {ahead}: {check:?}, {repeated}"));
        }
        let other = is_opted_out(&restored.db, GUILD, OUT_AND_IN.member).await;
        assert!(
            !other.unwrap(),
            "the others are as in the previous database"
        );
        restored.close().await;
        previous.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// `repeat-privacy` stores receipts of its own. Who opts in on the previous database after it
/// is in after the import too, also if their opt-out there was a repeated one and the clock
/// there was ahead.
#[tokio::test]
async fn an_opt_in_after_the_repeat_counts() {
    let member = OPTED_OUT.member;
    for ahead in ["0", "1 hour"] {
        let (restored, previous) = (Database::new().await, Database::new().await);
        previous.before_the_backup().await;
        previous.checkpoint(ahead).await;
        let archive = Archive::of(&previous).await;
        let since: String = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
            .fetch_one(previous.pool())
            .await
            .unwrap();
        restored.bring_back(&archive).await;
        for step in [OptsOut, OptsOut] {
            previous.does(member, step).await;
        }
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        repeated.unwrap();
        assert!(is_opted_out(&restored.db, GUILD, member).await.unwrap());
        for step in [OptsIn, Joins] {
            previous.does(member, step).await;
        }
        let lines = previous.export(&since, &archive).await;
        apply_import(restored.pool(), &parse_import(&lines).unwrap())
            .await
            .unwrap();
        let out = is_opted_out(&restored.db, GUILD, member).await.unwrap();
        assert!(!out, "clock ahead by {ahead}");
        let joined = restored.joined(GUILD, member).await;
        assert_eq!(joined, previous.joined(GUILD, member).await);
        restored.close().await;
        previous.close().await;
    }
}

/// The import writes a receipt for an opt-out that lacks one. The check that comes
/// after it must not take that for a later choice in the older database.
#[tokio::test]
async fn an_imported_opt_out_without_a_receipt_passes_the_check_after_it() {
    let (older, newer) = (Database::new().await, Database::new().await);
    let member = OPTED_OUT.member;
    older.joins(GUILD, member).await;
    sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(member)
        .execute(newer.pool())
        .await
        .unwrap();
    let archive = Archive::of(&older).await;
    let lines = newer.export("2026-01-01T00:00:00Z", &archive).await;
    apply_import(older.pool(), &parse_import(&lines).unwrap())
        .await
        .unwrap();
    assert!(older.joined(GUILD, member).await.is_empty());

    let then = repeat_after_restore(&older.db, &newer.db, ErasureMode::DryRun).await;
    assert_eq!(then.unwrap(), Repeated::default());
    older.close().await;
    newer.close().await;
}

#[tokio::test]
async fn the_wrong_databases_are_refused_and_change_nothing() {
    let (restored, previous) = restored_and_previous().await;
    let same = CutoverDb::from_pool(restored.pool().clone());
    let result = repeat_after_restore(&restored.db, &same, EXECUTE).await;
    assert!(
        matches!(result, Err(RepeatError::SameDatabase)),
        "{result:?}"
    );

    let current = previous.joined(GUILD, OUT_AND_IN.member).await;
    let result = repeat_after_restore(&previous.db, &restored.db, EXECUTE).await;
    assert!(matches!(result, Err(RepeatError::NotLater)), "{result:?}");
    assert_eq!(previous.joined(GUILD, OUT_AND_IN.member).await, current);

    sqlx::query("ALTER TABLE privacy_opt_out_audit RENAME TO gone")
        .execute(previous.pool())
        .await
        .unwrap();
    let result = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert!(
        matches!(result, Err(RepeatError::Database(_))),
        "{result:?}"
    );
    assert_eq!(restored.joined(GUILD, OPTED_OUT.member).await.len(), 1);
    restored.close().await;
    previous.close().await;
}

/// The restore brings back what staff wrote about a temporary ban. Its rows stay after
/// a deletion, so they alone do not show that the deletion must be repeated.
#[tokio::test]
async fn a_repeated_deletion_clears_the_staffs_words_about_a_temporary_ban() {
    const BANNED: &str = "123456789012345620";
    let (previous, restored) = (Database::new().await, Database::new().await);
    sqlx::query(
        "INSERT INTO moderation_scheduled_unbans
           (request_id, guild_id, user_id, execute_at, reason, state, created_at)
         VALUES ('r', $1, $2, now() + interval '300 days', 'Temporary ban expired: staff text',
                 'pending', now())",
    )
    .bind(GUILD)
    .bind(BANNED)
    .execute(previous.pool())
    .await
    .unwrap();
    previous.before_the_backup().await;
    let archive = Archive::of(&previous).await;
    previous.after_the_backup().await;
    for step in [AsksForDeletion, IsDeleted] {
        previous.does(BANNED, step).await;
    }
    restored.bring_back(&archive).await;

    for deletions in [4, 0] {
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert_eq!(repeated.unwrap().deletions, deletions);
    }
    let saved: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' ', user_id, state, reason) FROM moderation_scheduled_unbans",
    )
    .fetch_all(restored.pool())
    .await
    .unwrap();
    let kept = two_bot_core::member_moderation::ERASED_UNBAN_REASON;
    assert_eq!(saved, [format!("{BANNED} quarantined {kept}")]);
    restored.close().await;
    previous.close().await;
}

/// A deletion waits for a moderation step that is not settled. The rest is done, and
/// the result says that one is missing. The next run does it.
#[tokio::test]
async fn what_could_not_be_repeated_is_reported() {
    let (restored, previous) = restored_and_previous().await;
    sqlx::query(
        "INSERT INTO moderation_idempotency
             (guild_id, idempotency_key, action, request_hash, state, claimed_at)
         VALUES ($1, 'ban-' || $2, 'ban', 'hash', 'in_progress', clock_timestamp())",
    )
    .bind(GUILD)
    .bind(DELETED.member)
    .execute(restored.pool())
    .await
    .unwrap();
    let result = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert!(
        matches!(result, Err(RepeatError::Unconfirmed(1))),
        "{result:?}"
    );
    assert_eq!(restored.joined(GUILD, DELETED.member).await.len(), 1);
    assert!(restored.joined(GUILD, OPTED_OUT.member).await.is_empty());

    sqlx::query("UPDATE moderation_idempotency SET state = 'done', completed_at = claimed_at")
        .execute(restored.pool())
        .await
        .unwrap();
    let result = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(result.unwrap().deletions, 1);
    assert!(restored.joined(GUILD, DELETED.member).await.is_empty());
    restored.close().await;
    previous.close().await;
}

/// An opt-out from before XP joined the purge keeps it, as `docs/privacy.md` promises.
/// So the previous database still has it, and a repeat does not take it away.
#[tokio::test]
async fn a_repeated_opt_out_keeps_what_an_older_one_kept() {
    const BEFORE_THE_BACKUP: &str = "123456789012345621";
    const AFTER_THE_BACKUP: &str = "123456789012345622";
    const TODAY: &str = "123456789012345623";
    const BACK_IN_TODAY: &str = "123456789012345624";
    async fn earns(database: &Database, member: &str) {
        sqlx::query(
            "INSERT INTO member_levels (guild_id, member_id, xp, message_xp, updated_at)
             VALUES ($1, $2, 500, 500, clock_timestamp())",
        )
        .bind(GUILD)
        .bind(member)
        .execute(database.pool())
        .await
        .unwrap();
    }
    async fn older_opt_out(database: &Database, member: &str) {
        database.does(member, OptsOut).await;
        earns(database, member).await;
    }
    let (previous, restored) = (Database::new().await, Database::new().await);
    for member in [BEFORE_THE_BACKUP, AFTER_THE_BACKUP, TODAY, BACK_IN_TODAY] {
        previous.does(member, Joins).await;
        earns(&previous, member).await;
    }
    older_opt_out(&previous, BEFORE_THE_BACKUP).await;
    let archive = Archive::of(&previous).await;
    older_opt_out(&previous, AFTER_THE_BACKUP).await;
    for step in [OptsOut, OptsIn] {
        previous.does(BACK_IN_TODAY, step).await;
    }
    previous.does(TODAY, OptsOut).await;
    restored.bring_back(&archive).await;

    let opt_outs = |opt_outs| Repeated {
        opt_outs,
        ..Default::default()
    };
    for due in [3, 0] {
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert_eq!(repeated.unwrap(), opt_outs(due));
        let earned: Vec<String> =
            sqlx::query_scalar("SELECT member_id FROM member_levels ORDER BY 1")
                .fetch_all(restored.pool())
                .await
                .unwrap();
        assert_eq!(earned, [BEFORE_THE_BACKUP, AFTER_THE_BACKUP]);
        for member in [BEFORE_THE_BACKUP, AFTER_THE_BACKUP, TODAY, BACK_IN_TODAY] {
            assert!(restored.joined(GUILD, member).await.is_empty(), "{member}");
        }
    }
    restored.close().await;
    previous.close().await;
}

#[tokio::test]
async fn restored_draws_repeat_deletions_even_without_an_entry() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    sqlx::raw_sql(
        "INSERT INTO giveaways
           (guild_id,id,prize,channel_id,message_id,created_by,winners_count,ends_at,
            status,requirements_json,max_entries,draw_nonce,created_at,updated_at)
         VALUES ('1773000000000000001','g','prize','1','2','3',3,'2020-01-01',
                 'drawn','{}',10,'nonce','2020-01-01','2020-01-01');
         INSERT INTO giveaway_entries VALUES
           ('1773000000000000001','g','123456789012345601',1,'2020-01-01');
         INSERT INTO giveaway_draws VALUES
           ('1773000000000000001','g',1,'2020-01-02T00:00:00Z',4,'hash','seed',
            '[\"123456789012345601\",\"123456789012345602\",\"123456789012345604\"]',
            'single:123456789012345603');",
    )
    .execute(previous.pool())
    .await
    .unwrap();
    let archive = Archive::of(&previous).await;
    for member in [
        "123456789012345601",
        "123456789012345602",
        "123456789012345603",
    ] {
        previous.does(member, AsksForDeletion).await;
        previous.does(member, IsDeleted).await;
    }
    restored.bring_back(&archive).await;
    let since = "2021-01-01T00:00:00Z";
    let report = two_bot_cutover::rollback_delta::report(previous.pool(), since)
        .await
        .unwrap();
    let draws = report
        .tables
        .iter()
        .find(|t| t.table == "giveaway_draws")
        .unwrap();
    for start in [since, "2019-01-01T00:00:00Z"] {
        let mut export = String::new();
        export_delta(previous.pool(), start, &mut |line| {
            export.push_str(&line);
            Ok(())
        })
        .await
        .unwrap();
        assert!(!export.contains("giveaway_draws"));
    }
    assert!(matches!(
        parse_import(r#"{"table":"giveaway_draws","row":{}}"#),
        Err(two_bot_cutover::rollback_import::ImportError::UnknownTable { .. })
    ));
    let dry = repeat_after_restore(&restored.db, &previous.db, ErasureMode::DryRun)
        .await
        .unwrap();
    let done = repeat_after_restore(&restored.db, &previous.db, EXECUTE)
        .await
        .unwrap();
    let again = repeat_after_restore(&restored.db, &previous.db, EXECUTE)
        .await
        .unwrap();
    for db in [&previous, &restored] {
        let row: (serde_json::Value, String, bool) = sqlx::query_as(
            "SELECT winner_ids, reroll_kind, drawn_at = '2020-01-02T00:00:00Z' FROM giveaway_draws",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            row.0,
            serde_json::json!([
                "000000000000000000",
                "000000000000000000",
                "123456789012345604"
            ])
        );
        assert_eq!(row.1, "single:0");
        assert!(row.2);
    }
    assert_eq!((dry.deletions, done.deletions, again.deletions), (3, 3, 0));
    assert_eq!(draws.status, "unmeasurable");
    assert_eq!(draws.count, None);
    assert_eq!(
        draws.disposition.as_deref(),
        Some("manual-reconcile-required")
    );
    restored.close().await;
    previous.close().await;
}

/// Once the gateway has started on the restored database, a member can opt in there, and
/// no receipt says so. A repeat would opt them out again and delete what came since.
#[tokio::test]
async fn a_choice_made_after_the_gateway_started_stays() {
    enum Then {
        Nothing,
        /// Resets the position, so only its time still tells.
        AnErasure,
        /// Clears the saved session row without erasing any member.
        SessionCleared,
        /// The previous database then has the later time, so only the missing reset or
        /// receipt tells.
        ThePreviousOneRuns,
        /// Then no position tells, but the receipt of the opt-out does.
        ThePreviousOneRunsBeforeAnErasure,
        ThePreviousOneForgetsBeforeAnErasure,
    }
    for (stale, then) in [
        (false, Then::Nothing),
        (true, Then::Nothing),
        (false, Then::AnErasure),
        (false, Then::SessionCleared),
        (false, Then::ThePreviousOneRuns),
        (false, Then::ThePreviousOneRunsBeforeAnErasure),
        (false, Then::ThePreviousOneForgetsBeforeAnErasure),
    ] {
        let (previous, restored) = (Database::new().await, Database::new().await);
        let member = OPTED_OUT.member;
        previous.gateway_runs("first", 1, false).await;
        previous.does(member, Joins).await;
        let archive = Archive::of(&previous).await;
        previous.gateway_runs("first", 2, false).await;
        previous.does(member, OptsOut).await;
        restored.bring_back(&archive).await;
        // The gateway has not started yet, so a second run is fine.
        for opt_outs in [1, 0] {
            let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
            let expected = Repeated {
                opt_outs,
                ..Default::default()
            };
            assert_eq!(repeated.unwrap(), expected);
        }

        let session = if stale { "second" } else { "first" };
        restored.gateway_runs(session, 3, stale).await;
        for step in [OptsIn, Joins] {
            restored.does(member, step).await;
        }
        match then {
            Then::Nothing | Then::AnErasure => {}
            Then::SessionCleared => {
                GatewaySessionStore::new(restored.pool().clone(), GUILD.to_owned(), 0)
                    .clear()
                    .await
                    .unwrap();
            }
            Then::ThePreviousOneRuns | Then::ThePreviousOneRunsBeforeAnErasure => {
                previous.gateway_runs("first", 4, false).await;
            }
            Then::ThePreviousOneForgetsBeforeAnErasure => {
                GatewaySessionStore::new(previous.pool().clone(), GUILD.to_owned(), 0)
                    .clear()
                    .await
                    .unwrap();
            }
        }
        if !matches!(
            then,
            Then::Nothing | Then::SessionCleared | Then::ThePreviousOneRuns
        ) {
            erase_member(restored.pool(), GUILD, ERASED, EXECUTE)
                .await
                .unwrap();
        }
        let joined = restored.joined(GUILD, member).await;
        assert_eq!(joined.len(), 1);
        for mode in [EXECUTE, ErasureMode::DryRun] {
            let result = repeat_after_restore(&restored.db, &previous.db, mode).await;
            assert!(!is_opted_out(&restored.db, GUILD, member).await.unwrap());
            assert_eq!(restored.joined(GUILD, member).await, joined);
            assert!(matches!(result, Err(RepeatError::GatewayRan)), "{result:?}");
        }
        restored.close().await;
        previous.close().await;
    }
}

/// They have no receipt of an opt-out, so `gateway_starts` keeps the refusal even after
/// an erasure or session clear (such as Discord close 4007 or 4009).
#[tokio::test]
async fn who_came_back_after_a_repeated_deletion_stays() {
    enum Case {
        AnErasure,
        AnErasureAndSessionCleared,
        SessionClearedAfterPreviousRuns,
        BootClearedWithoutCheckpoint,
    }
    for case in [
        Case::AnErasure,
        Case::AnErasureAndSessionCleared,
        Case::SessionClearedAfterPreviousRuns,
        Case::BootClearedWithoutCheckpoint,
    ] {
        let (previous, restored) = (Database::new().await, Database::new().await);
        let member = DELETED.member;
        previous.gateway_runs("first", 1, false).await;
        previous.does(member, Joins).await;
        let archive = Archive::of(&previous).await;
        previous.gateway_runs("first", 2, false).await;
        for step in [AsksForDeletion, IsDeleted] {
            previous.does(member, step).await;
        }
        restored.bring_back(&archive).await;
        for deletions in [1, 0] {
            let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
            assert_eq!(repeated.unwrap().deletions, deletions);
        }

        match case {
            Case::AnErasure
            | Case::AnErasureAndSessionCleared
            | Case::SessionClearedAfterPreviousRuns => {
                restored.gateway_runs("first", 3, false).await;
                restored.does(member, Joins).await;
                erase_member(restored.pool(), GUILD, ERASED, EXECUTE)
                    .await
                    .unwrap();
                if matches!(
                    case,
                    Case::AnErasureAndSessionCleared | Case::SessionClearedAfterPreviousRuns
                ) {
                    GatewaySessionStore::new(restored.pool().clone(), GUILD.to_owned(), 0)
                        .clear()
                        .await
                        .unwrap();
                }
                if matches!(case, Case::SessionClearedAfterPreviousRuns) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    previous.gateway_runs("first", 4, false).await;
                }
            }
            Case::BootClearedWithoutCheckpoint => {
                tokio::time::sleep(Duration::from_millis(2)).await;
                let store = GatewaySessionStore::new(restored.pool().clone(), GUILD.to_owned(), 0);
                store.load_for_boot().await.unwrap();
                store.clear().await.unwrap();
                restored.does(member, Joins).await;
            }
        }
        let joined = restored.joined(GUILD, member).await;
        assert_eq!(joined.len(), 1);
        for mode in [EXECUTE, ErasureMode::DryRun] {
            let result = repeat_after_restore(&restored.db, &previous.db, mode).await;
            match case {
                Case::SessionClearedAfterPreviousRuns => {
                    assert!(
                        matches!(result, Err(RepeatError::PositionNotReset)),
                        "{result:?}"
                    );
                }
                _ => assert!(matches!(result, Err(RepeatError::GatewayRan)), "{result:?}"),
            }
            assert_eq!(restored.joined(GUILD, member).await, joined);
        }
        restored.close().await;
        previous.close().await;
    }
}

/// The gateway ran on the older database before the cutover. That looks like a start
/// after a restore until the empty import, which the guide asks for first.
#[tokio::test]
async fn an_older_database_needs_the_empty_import_first() {
    for cleared in [false, true] {
        let (older, newer) = (Database::new().await, Database::new().await);
        let member = OPTED_OUT.member;
        older.gateway_runs("first", 1, false).await;
        older.does(member, Joins).await;
        newer.bring_back(&Archive::of(&older).await).await;
        if cleared {
            GatewaySessionStore::new(older.pool().clone(), GUILD.to_owned(), 0)
                .clear()
                .await
                .unwrap();
        }
        newer.gateway_runs("first", 2, false).await;
        newer.does(member, OptsOut).await;

        let result = repeat_after_restore(&older.db, &newer.db, EXECUTE).await;
        assert!(
            matches!(result, Err(RepeatError::PositionNotReset)),
            "{result:?}"
        );
        assert_eq!(older.joined(GUILD, member).await.len(), 1);

        apply_import(older.pool(), &parse_import("").unwrap())
            .await
            .unwrap();
        for opt_outs in [1, 0] {
            let repeated = repeat_after_restore(&older.db, &newer.db, EXECUTE).await;
            assert_eq!(repeated.unwrap().opt_outs, opt_outs);
            assert!(older.joined(GUILD, member).await.is_empty());
        }
        older.close().await;
        newer.close().await;
    }
}
