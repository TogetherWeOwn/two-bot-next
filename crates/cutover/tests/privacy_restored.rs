//! What the operator repeats after a restore, with the real archive, export and
//! import. Each story says what a member did before the backup and after it.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use two_bot_core::backup::dump::{dump, restore};
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::self_roles::event_order_for_event_id;
use two_bot_core::{PanelMode, RoleOperation, SettledOutcome};
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::restored::{repeat_after_restore, RepeatError, Repeated};
use two_bot_cutover::privacy::{is_opted_out, opt_back_in, opt_out_member};
use two_bot_cutover::retention::{
    cancel_guild_purge, fulfill_user_deletion, handle_guild_delete, request_user_deletion,
    run_retention, run_retention_with_membership, RetentionMode, V12Cutover, Whereabouts,
};
use two_bot_cutover::retention_unqueued::tables_by_server;
use two_bot_cutover::rollback_delta::export_delta;
use two_bot_cutover::rollback_import::{apply_import, parse_import};
use two_bot_cutover::self_role_store::{AuditEffects, SelfRoleAudit, SelfRoleStore};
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

    // Nobody is left on record there, so the server counts as left until Discord names it.
    for (opt_outs, servers) in [(3, 1), (0, 0)] {
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        let expected = Repeated {
            opt_outs,
            servers,
            ..Default::default()
        };
        assert_eq!(repeated.unwrap(), expected);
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
        for due in [1, 0] {
            let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
            let expected = Repeated {
                opt_outs: due,
                servers: due,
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

/// What is on record about each server, and since when its purge is queued.
async fn servers(database: &Database) -> Vec<(String, bool)> {
    sqlx::query_as(
        "SELECT guild_id, EXISTS (SELECT FROM retention_guild_purge_queue AS queue
                                  WHERE queue.guild_id = events.guild_id)
         FROM events GROUP BY guild_id ORDER BY guild_id",
    )
    .fetch_all(database.pool())
    .await
    .unwrap()
}

/// The next retention run finishes the purge. A server that the bot is back in keeps its
/// data, and so does one that never left.
#[tokio::test]
async fn a_restored_database_gets_the_purges_of_servers() {
    const FINISHED: &str = "1773000000000000003";
    const QUEUED: &str = "1773000000000000004";
    const BACK: &str = "1773000000000000005";
    let member = SETTLED[0].member;
    let (previous, restored) = (Database::new().await, Database::new().await);
    for guild in [GUILD, FINISHED, QUEUED, BACK] {
        previous.joins(guild, member).await;
    }
    let archive = Archive::of(&previous).await;
    for guild in [FINISHED, BACK] {
        handle_guild_delete(previous.pool(), guild, None)
            .await
            .unwrap();
    }
    run_retention(previous.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    previous.joins(BACK, member).await;
    handle_guild_delete(previous.pool(), QUEUED, None)
        .await
        .unwrap();
    restored.bring_back(&archive).await;

    let repeat = |mode| repeat_after_restore(&restored.db, &previous.db, mode);
    let queued = |guild: &str, purge| (guild.to_owned(), purge);
    assert_eq!(repeat(ErasureMode::DryRun).await.unwrap().servers, 2);
    assert!(servers(&restored).await.iter().all(|(_, purge)| !purge));
    assert_eq!(repeat(EXECUTE).await.unwrap().servers, 2);
    let expected = [
        queued(GUILD, false),
        queued(FINISHED, true),
        queued(QUEUED, true),
        queued(BACK, false),
    ];
    assert_eq!(servers(&restored).await, expected);
    assert_eq!(repeat(EXECUTE).await.unwrap(), Repeated::default());
    let purge = "SELECT enqueued_at::text FROM retention_guild_purge_queue
                 WHERE guild_id = $1";
    let mut purges = Vec::new();
    for database in [&previous, &restored] {
        let purge = sqlx::query_scalar::<_, String>(purge).bind(QUEUED);
        purges.push(purge.fetch_one(database.pool()).await.unwrap());
    }
    assert_eq!(purges[0], purges[1], "the deadline stays");

    run_retention(restored.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    let expected = [queued(GUILD, false), queued(BACK, false)];
    assert_eq!(servers(&restored).await, expected);
    previous.close().await;
    restored.close().await;
}

/// The import repeats what the members asked for. No export says that the previous database
/// has finished the purge of a server, so that is left for this command.
#[tokio::test]
async fn after_a_rollback_import_only_servers_are_left_to_purge() {
    const FINISHED: &str = "1773000000000000003";
    const QUEUED: &str = "1773000000000000004";
    let (previous, restored) = (Database::new().await, Database::new().await);
    previous.before_the_backup().await;
    for guild in [FINISHED, QUEUED] {
        previous.joins(guild, SETTLED[0].member).await;
    }
    let archive = Archive::of(&previous).await;
    let since: String = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
        .fetch_one(previous.pool())
        .await
        .unwrap();
    previous.after_the_backup().await;
    handle_guild_delete(previous.pool(), FINISHED, None)
        .await
        .unwrap();
    run_retention(previous.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    handle_guild_delete(previous.pool(), QUEUED, None)
        .await
        .unwrap();
    previous.checkpoint("0").await;
    let rows = parse_import(&previous.export(&since, &archive).await).unwrap();
    restored.bring_back(&archive).await;

    apply_import(restored.pool(), &rows).await.unwrap();
    assert_eq!(
        queue(&restored).await,
        [QUEUED],
        "the import brings this one"
    );
    for (mode, servers) in [
        (ErasureMode::DryRun, 1),
        (EXECUTE, 1),
        (ErasureMode::DryRun, 0),
    ] {
        let repeated = repeat_after_restore(&restored.db, &previous.db, mode).await;
        let only_servers = Repeated {
            servers,
            ..Default::default()
        };
        assert_eq!(repeated.unwrap(), only_servers);
    }
    // The same file again takes nothing back.
    apply_import(restored.pool(), &rows).await.unwrap();
    assert_eq!(queue(&restored).await, [FINISHED, QUEUED]);
    for story in stories() {
        let out = is_opted_out(&restored.db, GUILD, story.member).await;
        assert_eq!(out.unwrap(), story.opted_out, "{}", story.member);
    }

    run_retention(restored.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    for guild in [FINISHED, QUEUED] {
        let left = restored.joined(guild, SETTLED[0].member).await;
        assert!(left.is_empty(), "{guild}");
    }
    previous.close().await;
    restored.close().await;
}

/// Let the queue refuse every new entry, or take them again.
async fn close_queue(database: &Database, closed: bool) {
    sqlx::raw_sql(if closed {
        "ALTER TABLE retention_guild_purge_queue ADD CONSTRAINT closed CHECK (false) NOT VALID"
    } else {
        "ALTER TABLE retention_guild_purge_queue DROP CONSTRAINT closed"
    })
    .execute(database.pool())
    .await
    .unwrap();
}

/// The servers whose purge is queued.
async fn queue(database: &Database) -> Vec<String> {
    sqlx::query_scalar("SELECT guild_id FROM retention_guild_purge_queue ORDER BY 1")
        .fetch_all(database.pool())
        .await
        .unwrap()
}

async fn add_capture(database: &Database, guild: &str, key: &str) {
    sqlx::query(
        "INSERT INTO event_store (event_type, guild_id, event_time, dedup_key)
         VALUES ('VOICE_STATE_UPDATE', $1, now(), $2)",
    )
    .bind(guild)
    .bind(key)
    .execute(database.pool())
    .await
    .unwrap();
}

/// The staff write these, and a purge of the server deletes them.
async fn add_sticky_message(database: &Database, guild: &str) {
    sqlx::query(
        "INSERT INTO sticky_messages
             (guild_id, channel_id, body, created_by, created_at, updated_by, updated_at)
         VALUES ($1, '1', 'b', '5', now(), '5', now())",
    )
    .bind(guild)
    .execute(database.pool())
    .await
    .unwrap();
}

/// Whatever an operator writes about a server after its purge says nothing about the bot.
#[tokio::test]
async fn a_row_from_after_a_purge_does_not_keep_the_server() {
    let member = SETTLED[0].member;
    for later in ["erasure", "capture", "sticky message"] {
        let (previous, restored) = (Database::new().await, Database::new().await);
        for database in [&previous, &restored] {
            database.joins(GUILD, member).await;
        }
        handle_guild_delete(previous.pool(), GUILD, None)
            .await
            .unwrap();
        run_retention(previous.pool(), RetentionMode::Execute)
            .await
            .unwrap();
        match later {
            "capture" => add_capture(&previous, GUILD, "later").await,
            "sticky message" => add_sticky_message(&previous, GUILD).await,
            _ => {
                erase_member(previous.pool(), GUILD, ERASED, EXECUTE)
                    .await
                    .unwrap();
            }
        }
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert_eq!(repeated.unwrap().servers, 1, "{later}");
        run_retention(restored.pool(), RetentionMode::Execute)
            .await
            .unwrap();
        assert!(restored.joined(GUILD, member).await.is_empty(), "{later}");
        previous.close().await;
        restored.close().await;
    }
}

/// Repeating what the members asked for deletes the rows that show that a server was left.
#[tokio::test]
async fn a_server_is_queued_before_its_members_go() {
    let member = SETTLED[0].member;
    for asked in [&[OptsOut][..], &[AsksForDeletion, IsDeleted]] {
        let (previous, restored) = (Database::new().await, Database::new().await);
        previous.joins(GUILD, member).await;
        add_capture(&previous, GUILD, "before").await;
        restored.bring_back(&Archive::of(&previous).await).await;
        for step in asked {
            previous.does(member, *step).await;
        }
        handle_guild_delete(previous.pool(), GUILD, None)
            .await
            .unwrap();
        run_retention(previous.pool(), RetentionMode::Execute)
            .await
            .unwrap();
        add_capture(&previous, GUILD, "later").await;

        // If a server cannot be queued, what shows that it was left has to stay.
        close_queue(&restored, true).await;
        let refused = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert!(refused.is_err());
        assert_eq!(restored.joined(GUILD, member).await.len(), 1);
        close_queue(&restored, false).await;

        let dry_run = repeat_after_restore(&restored.db, &previous.db, ErasureMode::DryRun).await;
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        let repeated = repeated.unwrap();
        assert_eq!(repeated.servers, 1);
        assert_eq!(dry_run.unwrap(), repeated);
        let again = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert_eq!(again.unwrap(), Repeated::default());
        run_retention(restored.pool(), RetentionMode::Execute)
            .await
            .unwrap();
        let captures: i64 = sqlx::query_scalar("SELECT count(*) FROM event_store")
            .fetch_one(restored.pool())
            .await
            .unwrap();
        assert_eq!(captures, 0);
        previous.close().await;
        restored.close().await;
    }
}

/// The databases alone cannot tell such a server from one that the bot left.
#[tokio::test]
async fn a_server_where_everyone_opted_out_keeps_the_rest() {
    let member = SETTLED[0].member;
    let (previous, restored) = (Database::new().await, Database::new().await);
    previous.joins(GUILD, member).await;
    add_capture(&previous, GUILD, "before").await;
    restored.bring_back(&Archive::of(&previous).await).await;
    previous.does(member, OptsOut).await;
    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap().servers, 1);

    let cutover = V12Cutover::default();
    let execute = RetentionMode::Execute;
    run_retention_with_membership(restored.pool(), execute, cutover, |servers| Whereabouts {
        out: HashSet::new(),
        inside: servers.iter().cloned().collect(),
    })
    .await
    .unwrap();
    assert!(cancel_guild_purge(restored.pool(), GUILD, None)
        .await
        .unwrap());
    run_retention(restored.pool(), execute).await.unwrap();
    let captures: i64 = sqlx::query_scalar("SELECT count(*) FROM event_store")
        .fetch_one(restored.pool())
        .await
        .unwrap();
    assert_eq!(captures, 1);
    previous.close().await;
    restored.close().await;
}

/// Such a server has no members and no events that could show it.
#[tokio::test]
async fn a_server_of_which_nothing_is_left_is_queued() {
    for erased_since in [false, true] {
        let (previous, restored) = (Database::new().await, Database::new().await);
        for database in [&previous, &restored] {
            add_capture(database, GUILD, "before").await;
        }
        handle_guild_delete(previous.pool(), GUILD, None)
            .await
            .unwrap();
        run_retention(previous.pool(), RetentionMode::Execute)
            .await
            .unwrap();
        if erased_since {
            erase_member(previous.pool(), GUILD, ERASED, EXECUTE)
                .await
                .unwrap();
        }
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert_eq!(repeated.unwrap().servers, 1, "erased since: {erased_since}");
        assert_eq!(queue(&restored).await, [GUILD]);
        previous.close().await;
        restored.close().await;
    }
}

/// A server purge keeps completed requests. So the backup has only such a request about
/// the server, until a later one is repeated.
#[tokio::test]
async fn a_repeated_deletion_does_not_outlive_its_server() {
    for refused in [false, true] {
        repeated_deletion(refused).await;
    }
}

async fn repeated_deletion(refused: bool) {
    let member = SETTLED[0].member;
    let (previous, restored) = (Database::new().await, Database::new().await);
    let visit = async || {
        for step in [Joins, AsksForDeletion, IsDeleted] {
            previous.does(member, step).await;
        }
        handle_guild_delete(previous.pool(), GUILD, None)
            .await
            .unwrap();
        run_retention(previous.pool(), RetentionMode::Execute)
            .await
            .unwrap();
    };
    visit().await;
    restored.bring_back(&Archive::of(&previous).await).await;
    visit().await;
    let dry_run = repeat_after_restore(&restored.db, &previous.db, ErasureMode::DryRun).await;
    assert_eq!(dry_run.unwrap().deletions, 1);
    if refused {
        // The deletion is done by the time that the server shows. The next run queues it.
        close_queue(&restored, true).await;
        let result = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert!(result.is_err());
        close_queue(&restored, false).await;
    }
    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    let expected = Repeated {
        deletions: usize::from(!refused),
        servers: 1,
        ..Default::default()
    };
    assert_eq!(repeated.unwrap(), expected);
    assert_eq!(queue(&restored).await, [GUILD]);
    previous.close().await;
    restored.close().await;
}

/// The bot came back after the backup, which ends that purge, and left again. The purge
/// of the first time is long overdue by now, but the one of the second time is not. The
/// two databases together report the first one once.
#[tokio::test]
async fn a_later_removal_replaces_the_one_in_the_backup() {
    use Counted::*;
    for native in [false, true] {
        for counted in [Never, BeforeTheReturn, AfterTheReturn, DuringTheCommand] {
            later_removal(counted, native).await;
        }
    }
}

/// When a run in the previous database counted the overdue purge.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Counted {
    Never,
    BeforeTheReturn,
    AfterTheReturn,
    DuringTheCommand,
}

/// How many overdue purges the alerts of a database report.
async fn overdue(database: &Database) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(sum(guild_purges_overdue), 0)::bigint FROM retention_alerts",
    )
    .fetch_one(database.pool())
    .await
    .unwrap()
}

/// A `native` restore keeps the ID of the removal. The queue does not take the return
/// there, so only the checks tell of it.
async fn later_removal(counted: Counted, native: bool) {
    let (previous, restored) = (Database::new().await, Database::new().await);
    let run_without_an_answer = async || {
        let (execute, cutover) = (RetentionMode::Execute, V12Cutover::default());
        run_retention_with_membership(previous.pool(), execute, cutover, |_| {
            Whereabouts::default()
        })
        .await
        .unwrap();
    };
    let since = async |database: &Database| -> String {
        sqlx::query_scalar(
            "SELECT enqueued_at::text FROM retention_guild_purge_queue WHERE guild_id = $1",
        )
        .bind(GUILD)
        .fetch_one(database.pool())
        .await
        .unwrap()
    };
    let leaves = async || {
        handle_guild_delete(previous.pool(), GUILD, None)
            .await
            .unwrap();
    };
    previous.joins(GUILD, SETTLED[0].member).await;
    leaves().await;
    sqlx::raw_sql(
        "UPDATE retention_guild_purge_queue SET enqueued_at = enqueued_at - interval '80 hours'",
    )
    .execute(previous.pool())
    .await
    .unwrap();
    restored.bring_back(&Archive::of(&previous).await).await;
    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap(), Repeated::default(), "the same removal");
    if native {
        let id: String =
            sqlx::query_scalar("SELECT removal_id::text FROM retention_guild_purge_queue")
                .fetch_one(previous.pool())
                .await
                .unwrap();
        sqlx::query("UPDATE retention_guild_purge_queue SET removal_id = $1::uuid")
            .bind(id)
            .execute(restored.pool())
            .await
            .unwrap();
    }
    // A native restore also brings the note of a run that asked about the first removal.
    let cutover = V12Cutover::default();
    run_retention_with_membership(
        restored.pool(),
        RetentionMode::Execute,
        cutover,
        |servers| Whereabouts {
            out: HashSet::new(),
            inside: servers.iter().cloned().collect(),
        },
    )
    .await
    .unwrap();
    sqlx::raw_sql("DELETE FROM retention_alerts")
        .execute(restored.pool())
        .await
        .unwrap();

    if counted == Counted::BeforeTheReturn {
        run_without_an_answer().await;
    }
    if native {
        close_queue(&previous, true).await;
    }
    assert!(cancel_guild_purge(previous.pool(), GUILD, None)
        .await
        .unwrap());
    if native {
        close_queue(&previous, false).await;
    }
    if native && counted == Counted::BeforeTheReturn {
        // Even a late return of another server at the same time cannot override
        // the alert already counted for this removal ID.
        sqlx::query(
            "INSERT INTO retention_guild_purge_queue (guild_id, enqueued_at)
             VALUES ('returned:late:other', $1::timestamptz)",
        )
        .bind(since(&restored).await)
        .execute(previous.pool())
        .await
        .unwrap();
    }
    if counted == Counted::AfterTheReturn {
        run_without_an_answer().await;
    }
    leaves().await;
    if counted == Counted::Never {
        // A refused replacement must not detach the earlier purge from its server.
        let old = since(&restored).await;
        sqlx::raw_sql(
            "CREATE FUNCTION skip_purge() RETURNS trigger LANGUAGE plpgsql
             AS 'BEGIN RETURN NULL; END';
         CREATE TRIGGER skip_purge BEFORE INSERT ON retention_guild_purge_queue
             FOR EACH ROW EXECUTE FUNCTION skip_purge()",
        )
        .execute(restored.pool())
        .await
        .unwrap();
        assert!(repeat_after_restore(&restored.db, &previous.db, EXECUTE)
            .await
            .is_err());
        assert_eq!(since(&restored).await, old);
        sqlx::raw_sql("DROP TRIGGER skip_purge ON retention_guild_purge_queue")
            .execute(restored.pool())
            .await
            .unwrap();
    }
    for servers in [1, 0] {
        let command = repeat_after_restore(&restored.db, &previous.db, EXECUTE);
        let repeated = if counted == Counted::DuringTheCommand && servers == 1 {
            // It has read the previous database when it comes to the restored queue.
            let mut lock = restored.pool().begin().await.unwrap();
            sqlx::raw_sql("LOCK TABLE retention_guild_purge_queue")
                .execute(&mut *lock)
                .await
                .unwrap();
            let run = async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                         AND relation = 'retention_guild_purge_queue'::regclass
                         AND database = (SELECT oid FROM pg_database
                                         WHERE datname = current_database()))",
                )
                .fetch_one(&mut *lock)
                .await
                .unwrap()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                run_without_an_answer().await;
                lock.commit().await.unwrap();
            };
            tokio::join!(command, run).0
        } else {
            command.await
        };
        assert_eq!(repeated.unwrap().servers, servers);
        assert_eq!(since(&restored).await, since(&previous).await);
    }
    sqlx::raw_sql(
        "UPDATE retention_guild_purge_queue SET enqueued_at = enqueued_at - interval '1 hour'
         WHERE NOT starts_with(guild_id, 'returned:')",
    )
    .execute(previous.pool())
    .await
    .unwrap();
    let kept = since(&restored).await;
    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap().servers, 0, "an earlier removal");
    assert_eq!(since(&restored).await, kept);
    run_retention(restored.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert!(restored.joined(GUILD, SETTLED[0].member).await.is_empty());
    let reported = (overdue(&previous).await, overdue(&restored).await);
    let expected = if counted == Counted::Never {
        (0, 1)
    } else {
        (1, 0)
    };
    assert_eq!(reported, expected, "{counted:?}, native: {native}");
    previous.close().await;
    restored.close().await;
}

/// When two servers share an enqueue time in a native copy and the first removal is
/// already settled in the previous database, the second server's uncounted late return
/// must not raise a second overdue alert for the first server (#3963).
#[tokio::test]
async fn a_settled_removal_does_not_inherit_another_servers_late_marker() {
    let previous = Database::new().await;
    for guild in [GUILD, OTHER_GUILD] {
        previous.joins(guild, SETTLED[0].member).await;
    }
    // Queue both servers in one run so they share the enqueue time.
    let empty = Database::new().await;
    assert_eq!(
        repeat_after_restore(&previous.db, &empty.db, EXECUTE)
            .await
            .unwrap()
            .servers,
        2
    );
    empty.close().await;
    sqlx::raw_sql(
        "UPDATE retention_guild_purge_queue SET enqueued_at = enqueued_at - interval '80 hours'",
    )
    .execute(previous.pool())
    .await
    .unwrap();
    let shared: Vec<String> = sqlx::query_scalar(
        "SELECT enqueued_at::text FROM retention_guild_purge_queue ORDER BY guild_id",
    )
    .fetch_all(previous.pool())
    .await
    .unwrap();
    assert_eq!(shared.len(), 2);
    assert_eq!(shared[0], shared[1]);

    let restored = Database::new().await;
    restored.bring_back(&Archive::of(&previous).await).await;
    let ids: Vec<(String, String)> =
        sqlx::query_as("SELECT guild_id, removal_id::text FROM retention_guild_purge_queue")
            .fetch_all(previous.pool())
            .await
            .unwrap();
    for (guild, id) in ids {
        sqlx::query(
            "UPDATE retention_guild_purge_queue SET removal_id = $1::uuid WHERE guild_id = $2",
        )
        .bind(id)
        .bind(guild)
        .execute(restored.pool())
        .await
        .unwrap();
    }

    // Settle the first server in time so its removal ID leaves the previous database.
    let in_time: sqlx::types::time::OffsetDateTime = sqlx::query_scalar(
        "SELECT enqueued_at + interval '1 hour' FROM retention_guild_purge_queue
         WHERE guild_id = $1",
    )
    .bind(GUILD)
    .fetch_one(previous.pool())
    .await
    .unwrap();
    assert!(cancel_guild_purge(previous.pool(), GUILD, Some(in_time))
        .await
        .unwrap());
    let cutover = V12Cutover::default();
    run_retention_with_membership(
        previous.pool(),
        RetentionMode::Execute,
        cutover,
        |servers| Whereabouts {
            out: HashSet::new(),
            inside: servers.iter().cloned().collect(),
        },
    )
    .await
    .unwrap();
    assert_eq!(overdue(&previous).await, 0);

    // Have the first server leave again, and leave an uncounted late return for the second.
    handle_guild_delete(previous.pool(), GUILD, None)
        .await
        .unwrap();
    assert!(cancel_guild_purge(previous.pool(), OTHER_GUILD, None)
        .await
        .unwrap());
    assert_eq!(overdue(&previous).await, 0);

    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap().servers, 1);
    let queued = queue(&restored).await;
    assert_eq!(queued[..2], [GUILD, OTHER_GUILD]);
    assert!(queued[2].starts_with("returned:in-time:"), "{queued:?}");

    run_retention(restored.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert!(restored.joined(GUILD, SETTLED[0].member).await.is_empty());
    assert!(restored
        .joined(OTHER_GUILD, SETTLED[0].member)
        .await
        .is_empty());
    assert_eq!((overdue(&previous).await, overdue(&restored).await), (0, 1));

    previous.close().await;
    restored.close().await;
}

/// Only the bot writes captures, so it was in that server. One in the previous database
/// can be from after the purge. A sticky message says nothing
/// about the bot, so that server is not touched.
#[tokio::test]
async fn captures_in_the_backup_show_that_the_bot_was_there() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    for database in [&previous, &restored] {
        add_capture(database, GUILD, "one").await;
        add_sticky_message(database, OTHER_GUILD).await;
    }
    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap().servers, 1);
    assert_eq!(queue(&restored).await, [GUILD]);
    previous.close().await;
    restored.close().await;
}

#[tokio::test]
async fn late_replacements_in_the_same_tables_do_not_hide_a_purge() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    for database in [&previous, &restored] {
        add_capture(database, GUILD, "before").await;
        erase_member(database.pool(), OTHER_GUILD, ERASED, EXECUTE)
            .await
            .unwrap();
    }
    for guild in [GUILD, OTHER_GUILD] {
        handle_guild_delete(previous.pool(), guild, None)
            .await
            .unwrap();
    }
    run_retention(previous.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert!(queue(&previous).await.is_empty());
    add_capture(&previous, GUILD, "later").await;
    erase_member(previous.pool(), OTHER_GUILD, ERASED, EXECUTE)
        .await
        .unwrap();

    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap().servers, 2);
    assert_eq!(queue(&restored).await, [GUILD, OTHER_GUILD]);
    previous.close().await;
    restored.close().await;
}

/// Nothing of that server came back, so there is nothing to purge.
#[tokio::test]
async fn a_queued_purge_without_restored_rows_is_no_work() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    restored.bring_back(&Archive::of(&previous).await).await;
    previous.joins(GUILD, SETTLED[0].member).await;
    handle_guild_delete(previous.pool(), GUILD, None)
        .await
        .unwrap();
    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap(), Repeated::default());
    let held = tables_by_server(restored.pool()).await.unwrap();
    assert!(held.is_empty());
    previous.close().await;
    restored.close().await;
}

/// A trigger can silently drop a purge or change its deadline. The member must stay.
#[tokio::test]
async fn a_server_that_is_not_in_the_queue_afterwards_is_reported() {
    for action in [
        "NEW.enqueued_at := NEW.enqueued_at + interval '1 day'; RETURN NEW;",
        "RETURN NULL;",
    ] {
        let (previous, restored) = (Database::new().await, Database::new().await);
        for database in [&previous, &restored] {
            database.joins(GUILD, SETTLED[0].member).await;
        }
        previous.does(SETTLED[0].member, OptsOut).await;
        handle_guild_delete(previous.pool(), GUILD, None)
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION no_entry() RETURNS trigger LANGUAGE plpgsql
             AS $$BEGIN {action} END$$;
         CREATE TRIGGER no_entry BEFORE INSERT ON retention_guild_purge_queue
             FOR EACH ROW EXECUTE FUNCTION no_entry()",
        )))
        .execute(restored.pool())
        .await
        .unwrap();
        let result = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert!(
            matches!(result, Err(RepeatError::Unconfirmed(1))),
            "{result:?}"
        );
        assert_eq!(restored.joined(GUILD, SETTLED[0].member).await.len(), 1);
        assert!(queue(&restored).await.is_empty());
        previous.close().await;
        restored.close().await;
    }
}

/// Before migration 0513 a queued purge had no ID, and there were no checks. A later
/// version still marks a late return there.
#[tokio::test]
async fn a_queue_without_removal_ids_works_on_either_side() {
    let member = SETTLED[0].member;
    for old_is_restored in [true, false] {
        let (previous, restored) = (Database::new().await, Database::new().await);
        for guild in [GUILD, OTHER_GUILD] {
            restored.joins(guild, member).await;
        }
        previous.joins(GUILD, member).await;
        previous.does(member, OptsOut).await;
        previous.joins(OTHER_GUILD, member).await;
        handle_guild_delete(previous.pool(), OTHER_GUILD, None)
            .await
            .unwrap();
        let old = if old_is_restored {
            &restored
        } else {
            &previous
        };
        for (database, name) in [(&previous, "returned:late:1"), (&restored, OTHER_GUILD)] {
            sqlx::query(
                "INSERT INTO retention_guild_purge_queue VALUES ($1, date_trunc('day', now()) - interval '80 hours')",
            )
            .bind(name)
            .execute(database.pool())
            .await
            .unwrap();
        }
        sqlx::raw_sql(
            "ALTER TABLE retention_guild_purge_queue DROP COLUMN removal_id CASCADE;
             DROP TABLE retention_purge_checks",
        )
        .execute(old.pool())
        .await
        .unwrap();
        let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        let repeated = repeated.unwrap();
        assert_eq!((repeated.opt_outs, repeated.servers), (1, 2));
        assert!(restored.joined(GUILD, member).await.is_empty());
        let queued = queue(&restored).await;
        assert_eq!(queued[..2], [GUILD, OTHER_GUILD]);
        assert!(queued[2].starts_with("returned:late:"), "{queued:?}");
        previous.close().await;
        restored.close().await;
    }
}

#[tokio::test]
async fn staff_changes_do_not_turn_copied_captures_into_departures() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    for database in [&previous, &restored] {
        sqlx::raw_sql(
            "INSERT INTO event_store (guild_id, event_type, event_time, received_at, dedup_key)
             VALUES ('1773000000000000001', 'VOICE_STATE_UPDATE', '2026-01-01', '2026-01-01', 'a'),
                    ('1773000000000000002', 'VOICE_STATE_UPDATE', '2026-01-01', '2026-01-01', 'b')",
        )
        .execute(database.pool())
        .await
        .unwrap();
    }
    add_sticky_message(&previous, GUILD).await;
    add_sticky_message(&restored, OTHER_GUILD).await;
    let repeat = || repeat_after_restore(&restored.db, &previous.db, EXECUTE);
    assert_eq!(repeat().await.unwrap().servers, 0);
    add_sticky_message(&restored, GUILD).await;
    sqlx::query("UPDATE event_store SET event_time = '2026-01-02' WHERE guild_id = $1")
        .bind(GUILD)
        .execute(previous.pool())
        .await
        .unwrap();
    assert_eq!(repeat().await.unwrap().servers, 1);
    assert_eq!(queue(&restored).await, [GUILD]);
    previous.close().await;
    restored.close().await;
}

#[tokio::test]
async fn a_blocked_inventory_releases_the_restore_locks() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    let mut migration = previous.pool().begin().await.unwrap();
    sqlx::query("LOCK TABLE event_store IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *migration)
        .await
        .unwrap();
    let repeat = || repeat_after_restore(&restored.db, &previous.db, ErasureMode::DryRun);
    let result = tokio::time::timeout(Duration::from_secs(5), repeat()).await;
    migration.rollback().await.unwrap();
    let error = result.expect("the command stops waiting").unwrap_err();
    assert!(error.to_string().contains("event_store"), "{error}");
    assert_eq!(repeat().await.unwrap(), Repeated::default());
    previous.close().await;
    restored.close().await;
}

#[tokio::test]
async fn starboard_rows_are_purgeable_but_steam_fences_survive_a_server_purge() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    for db in [&previous, &restored] {
        sqlx::raw_sql(
            "INSERT INTO starboard_starrers VALUES (1773000000000000001, 1, 1, 1);
             INSERT INTO steam_member_erasure_fences (guild_id, member_key, erased_at)
             VALUES ('1773000000000000002', sha256('member'), now())",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let held = tables_by_server(db.pool()).await.unwrap();
        assert!(held[GUILD].contains("starboard_starrers"));
        assert!(!held.contains_key(OTHER_GUILD));
    }
    let repeat = || repeat_after_restore(&restored.db, &previous.db, EXECUTE);
    assert_eq!(repeat().await.unwrap().servers, 0);
    for guild in [GUILD, OTHER_GUILD] {
        handle_guild_delete(previous.pool(), guild, None)
            .await
            .unwrap();
    }
    run_retention(previous.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM steam_member_erasure_fences")
            .fetch_one(previous.pool())
            .await
            .unwrap(),
        1
    );
    assert_eq!(repeat().await.unwrap().servers, 1);
    assert_eq!(queue(&restored).await, [GUILD]);
    previous.close().await;
    restored.close().await;
}

#[tokio::test]
async fn capture_comparison_scans_once_for_two_hundred_servers() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    let scans = async || {
        sqlx::raw_sql("SELECT pg_stat_force_next_flush()")
            .execute(restored.db.pool())
            .await
            .unwrap();
        sqlx::query_scalar::<_, i64>(
            "SELECT seq_scan + coalesce(idx_scan, 0) FROM pg_stat_user_tables
             WHERE relname = 'event_store'",
        )
        .fetch_one(restored.db.pool())
        .await
        .unwrap()
    };
    for db in [&previous, &restored] {
        sqlx::raw_sql(
            "INSERT INTO event_store (guild_id, event_type, event_time, received_at, dedup_key)
             SELECT (1773000000000000000 + n)::text, 'VOICE_STATE_UPDATE',
                    '2026-01-01', '2026-01-01', n::text FROM generate_series(1, 200) AS n",
        )
        .execute(db.pool())
        .await
        .unwrap();
    }
    let before = scans().await;
    assert_eq!(
        repeat_after_restore(&restored.db, &previous.db, EXECUTE)
            .await
            .unwrap(),
        Repeated::default()
    );
    // One inventory plus one comparison, regardless of the number of servers.
    assert!(scans().await - before <= 2);
    sqlx::query("UPDATE event_store SET event_time = '2026-01-02' WHERE guild_id = $1")
        .bind(OTHER_GUILD)
        .execute(previous.pool())
        .await
        .unwrap();
    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap().servers, 1);
    assert_eq!(queue(&restored).await, [OTHER_GUILD]);
    previous.close().await;
    restored.close().await;
}

fn waiting_reaction(event_id: &str, member: &str, panel_id: &str) -> SelfRoleAudit {
    SelfRoleAudit {
        event_id: event_id.to_owned(),
        event_order: Some(event_order_for_event_id(event_id, 1_700_000_000_000)),
        guild_id: GUILD.to_owned(),
        panel_id: panel_id.to_owned(),
        member_id: member.to_owned(),
        source_id: "100000000000000001".to_owned(),
        option_key: Some("opt".to_owned()),
        role_id: Some("200000000000000001".to_owned()),
        source: PanelMode::Reaction,
        operation: RoleOperation::Add,
        outcome: SettledOutcome::Rejected,
        code: None,
        reason: None,
        effects: AuditEffects::default(),
        desired_role_ids: vec![],
        pre_mutation_role_ids: vec![],
    }
}

#[tokio::test]
async fn a_waiting_reaction_of_a_deleted_member_is_erased_after_restore() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    let member = DELETED.member;
    let bystander = "123456789012345699";
    previous.joins(GUILD, member).await;
    previous.joins(GUILD, bystander).await;
    let store = SelfRoleStore::new(previous.pool().clone());
    let plain = waiting_reaction("reaction:gateway:sess:1", member, "panel-a");
    let exclusive = waiting_reaction("reaction:gateway:sess:2", member, "panel-b");
    store
        .enqueue_reaction(&plain, 0, false, false, None)
        .await
        .unwrap()
        .unwrap();
    store
        .enqueue_reaction(&exclusive, 0, true, false, None)
        .await
        .unwrap()
        .unwrap();
    previous.checkpoint("0").await;
    let archive = Archive::of(&previous).await;

    sqlx::query("UPDATE self_role_audit SET outcome = 'rejected', processing_expires_at = NULL WHERE guild_id = $1 AND member_id = $2")
        .bind(GUILD)
        .bind(member)
        .execute(previous.pool())
        .await
        .unwrap();
    previous.does(member, AsksForDeletion).await;
    previous.does(member, IsDeleted).await;
    restored.bring_back(&archive).await;

    let audit_count = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM self_role_audit WHERE guild_id = $1 AND member_id = $2",
        )
        .bind(GUILD)
        .bind(member)
        .fetch_one(restored.pool())
        .await
        .unwrap()
    };
    assert_eq!(audit_count().await, 2);

    // Live erasure must still refuse unclaimed waiting reactions.
    assert!(erase_member(restored.pool(), GUILD, member, EXECUTE)
        .await
        .is_err());
    assert_eq!(audit_count().await, 2);

    let dry = repeat_after_restore(&restored.db, &previous.db, ErasureMode::DryRun)
        .await
        .unwrap();
    assert_eq!(
        dry,
        Repeated {
            deletions: 1,
            ..Default::default()
        }
    );
    assert_eq!(audit_count().await, 2);

    let done = repeat_after_restore(&restored.db, &previous.db, EXECUTE)
        .await
        .unwrap();
    assert_eq!(
        done,
        Repeated {
            deletions: 1,
            ..Default::default()
        }
    );
    assert_eq!(audit_count().await, 0);
    assert!(restored.joined(GUILD, member).await.is_empty());
    assert_eq!(restored.joined(GUILD, bystander).await.len(), 1);

    let again = repeat_after_restore(&restored.db, &previous.db, EXECUTE)
        .await
        .unwrap();
    assert_eq!(again, Repeated::default());

    previous.close().await;
    restored.close().await;
}

#[tokio::test]
async fn a_claimed_or_modified_reaction_still_blocks_repeat_privacy() {
    let (previous, restored) = (Database::new().await, Database::new().await);
    let member = DELETED.member;
    let bystander = "123456789012345699";
    let event_id = "reaction:gateway:sess:1";
    previous.joins(GUILD, member).await;
    previous.joins(GUILD, bystander).await;
    let store = SelfRoleStore::new(previous.pool().clone());
    let waiting = waiting_reaction(event_id, member, "panel-a");
    store
        .enqueue_reaction(&waiting, 0, false, false, None)
        .await
        .unwrap()
        .unwrap();
    previous.checkpoint("0").await;
    let archive = Archive::of(&previous).await;

    sqlx::query("UPDATE self_role_audit SET outcome = 'rejected', processing_expires_at = NULL WHERE event_id = $1")
        .bind(event_id)
        .execute(previous.pool())
        .await
        .unwrap();
    previous.does(member, AsksForDeletion).await;
    previous.does(member, IsDeleted).await;
    restored.bring_back(&archive).await;

    for (change, restore_sql) in [
        (
            "UPDATE self_role_audit SET claim_generation = 1 WHERE event_id = $1",
            "UPDATE self_role_audit SET claim_generation = 0 WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET claim_token = 'tok' WHERE event_id = $1",
            "UPDATE self_role_audit SET claim_token = NULL WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET intent_initialized = TRUE WHERE event_id = $1",
            "UPDATE self_role_audit SET intent_initialized = FALSE WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET exchange_pending = TRUE WHERE event_id = $1",
            "UPDATE self_role_audit SET exchange_pending = FALSE WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET compensating = TRUE WHERE event_id = $1",
            "UPDATE self_role_audit SET compensating = FALSE WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET added_role_ids = '[\"101\"]' WHERE event_id = $1",
            "UPDATE self_role_audit SET added_role_ids = '[]' WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET unresolved_added_role_ids = '[\"101\"]' WHERE event_id = $1",
            "UPDATE self_role_audit SET unresolved_added_role_ids = '[]' WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET code = 'other' WHERE event_id = $1",
            "UPDATE self_role_audit SET code = NULL WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET repair_complete = TRUE WHERE event_id = $1",
            "UPDATE self_role_audit SET repair_complete = FALSE WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET repair_expires_at = now() WHERE event_id = $1",
            "UPDATE self_role_audit SET repair_expires_at = NULL WHERE event_id = $1",
        ),
        (
            "UPDATE self_role_audit SET source = 'button' WHERE event_id = $1",
            "UPDATE self_role_audit SET source = 'reaction' WHERE event_id = $1",
        ),
        (
            "INSERT INTO self_role_exchanges (event_id, origin_generation, role_id, adding, compensating) VALUES ($1, 1, '101', TRUE, FALSE)",
            "DELETE FROM self_role_exchanges WHERE event_id = $1",
        ),
        (
            "INSERT INTO self_role_exchange_baselines (event_id, legacy_pending) VALUES ($1, TRUE)",
            "DELETE FROM self_role_exchange_baselines WHERE event_id = $1",
        ),
        (
            "INSERT INTO self_role_panel_claims (guild_id, member_id, panel_id, claim_token, claim_generation, processing_expires_at, latest_event_id) VALUES ('1773000000000000001', '123456789012345605', 'panel-a', 'tok', 1, '2000-01-01T00:00:00Z', $1)",
            "DELETE FROM self_role_panel_claims WHERE latest_event_id = $1",
        ),
    ] {
        sqlx::query(change)
            .bind(event_id)
            .execute(restored.pool())
            .await
            .unwrap();
        let result = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
        assert!(
            matches!(result, Err(RepeatError::Unconfirmed(1))),
            "{change}: {result:?}"
        );
        assert_eq!(restored.joined(GUILD, member).await.len(), 1, "{change}");
        sqlx::query(restore_sql)
            .bind(event_id)
            .execute(restored.pool())
            .await
            .unwrap();
    }

    let done = repeat_after_restore(&restored.db, &previous.db, EXECUTE)
        .await
        .unwrap();
    assert_eq!(done.deletions, 1);
    assert_eq!(done.servers, 0);
    assert!(restored.joined(GUILD, member).await.is_empty());
    assert_eq!(restored.joined(GUILD, bystander).await.len(), 1);

    previous.close().await;
    restored.close().await;
}
