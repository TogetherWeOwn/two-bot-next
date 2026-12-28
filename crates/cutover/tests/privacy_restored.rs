//! What the operator repeats after a restore, with the real archive, export and
//! import. Each story says what a member did before the backup and after it.

use std::path::PathBuf;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use two_bot_core::backup::dump::{dump, restore};
use two_bot_cutover::db::{record_event, CutoverDb, FunnelWrite};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::restored::{repeat_after_restore, RepeatError, Repeated};
use two_bot_cutover::privacy::{is_opted_out, opt_back_in, opt_out_member};
use two_bot_cutover::retention::{fulfill_user_deletion, request_user_deletion};
use two_bot_cutover::rollback_compare::{compare, Comparison, Kind};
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
    ];
    stories.extend(SETTLED);
    stories
}

const TO_REPEAT: Repeated = Repeated {
    opt_outs: 3,
    opt_ins: 1,
    deletions: 3,
    operator_erasures: 1,
};

struct Database {
    test_db: TestDatabase,
    db: CutoverDb,
}

impl Database {
    async fn new() -> Self {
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

    fn pool(&self) -> &PgPool {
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

    async fn before_the_backup(&self) {
        self.joins(OTHER_GUILD, OPTED_OUT.member).await;
        self.joins(GUILD, ERASED).await;
        for story in stories() {
            for step in story.before {
                self.does(story.member, *step).await;
            }
        }
    }

    async fn after_the_backup(&self) {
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

    async fn bring_back(&self, archive: &Archive) {
        assert!(restore(self.pool(), &archive.0).await.unwrap().ok);
    }

    async fn close(self) {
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
    assert_eq!(dry_run.unwrap(), TO_REPEAT);
    for (story, had) in std::iter::zip(stories(), &had) {
        assert_eq!(restored.joined(GUILD, story.member).await, *had, "dry run");
    }
    assert!(!is_opted_out(&restored.db, GUILD, OPTED_OUT.member)
        .await
        .unwrap());

    let repeated = repeat_after_restore(&restored.db, &previous.db, EXECUTE).await;
    assert_eq!(repeated.unwrap(), TO_REPEAT);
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

/// The database from before a cutover gets the rows since then from a file. Repeating
/// comes first, because the file also brings the receipts, and then the older one
/// looks as if it had done the purges itself.
#[tokio::test]
async fn an_older_database_gets_them_before_a_rollback_import() {
    for repeat_first in [true, false] {
        let (older, newer) = (Database::new().await, Database::new().await);
        older.before_the_backup().await;
        newer.bring_back(&Archive::of(&older).await).await;
        let since: String = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
            .fetch_one(newer.pool())
            .await
            .unwrap();
        newer.after_the_backup().await;
        let mut lines = String::new();
        let mut keep = |line: String| {
            lines.push_str(&line);
            lines.push('\n');
            Ok(())
        };
        export_delta(newer.pool(), &since, &mut keep).await.unwrap();

        if repeat_first {
            let repeated = repeat_after_restore(&older.db, &newer.db, EXECUTE).await;
            assert_eq!(repeated.unwrap(), TO_REPEAT);
        }
        let imported = apply_import(older.pool(), &parse_import(&lines).unwrap())
            .await
            .unwrap();
        for key in &imported.divergent_keys {
            // The older database keeps its own, later cutoffs.
            assert!(!repeat_first || key.contains("_erasure_fences"), "{key}");
        }
        let then = repeat_after_restore(&older.db, &newer.db, EXECUTE).await;
        let then = then.unwrap();
        if repeat_first {
            assert_eq!(then, Repeated::default());
            for story in stories().iter().filter(|story| !story.keeps) {
                let member = story.member;
                let mut current = newer.joined(GUILD, member).await;
                if member == NOT_DELETED_YET.member {
                    current.clear();
                }
                assert_eq!(older.joined(GUILD, member).await, current, "{member}");
                assert_eq!(
                    is_opted_out(&older.db, GUILD, member).await.unwrap(),
                    story.opted_out,
                    "{member}"
                );
            }
        } else {
            assert!(older.joined(GUILD, OPTED_OUT.member).await.is_empty());
            for missed in [OUT_AND_IN, DELETED] {
                let joined = older.joined(GUILD, missed.member).await;
                let current = newer.joined(GUILD, missed.member).await;
                assert_eq!(joined.len(), current.len() + 1, "too late to tell");
            }
        }
        older.close().await;
        newer.close().await;
    }
}

/// Rows that an archive does not hold, and what a restore changes on purpose.
const LEFT_OUT_OF_ARCHIVES: &str = r#"
    INSERT INTO event_social_deliveries VALUES ('01ARZ3NDEKTSV4RRFFQ69G5FAV', NULL, '2026-08-01');
    INSERT INTO live_sequence_watermarks VALUES ('1773000000000000001', 7);
    INSERT INTO xp_cooldowns VALUES ('1773000000000000001', '123456789012345611', 'message', '2026-08-01');
    INSERT INTO gateway_onboarding_jobs (guild_id, shard_id, session_id, seq, occurred_at_ms, payload)
    VALUES ('1773000000000000001', 0, 's', 1, 1, '{"kind":"welcome","proven_join_ms":1}');
    INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at)
    VALUES ('1773000000000000001', 0, 's', 1, 'wss://example.test', '2026-08-01');
    UPDATE gateway_sessions SET verified_checkpoint = 1;
    INSERT INTO guild_settings (guild_id, key, value, updated_by, updated_at)
    VALUES ('1773000000000000001', 'k', '1', '5', '2026-08-01');
    INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at, reason, state, created_at)
    VALUES ('open', '1773000000000000001', '123456789012345611', '2027-08-01', 'x', 'pending', '2026-08-01');"#;

/// Settle every named row of a table that holds nothing of the recovery itself.
async fn settle(source: &PgPool, restored: &PgPool, table: &str) {
    let rows: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]') FROM {table} t"
    )))
    .fetch_one(source)
    .await
    .unwrap();
    let mut tx = restored.begin().await.unwrap();
    for sql in [
        format!("DELETE FROM {table} WHERE $1::jsonb IS NOT NULL"),
        format!("INSERT INTO {table} SELECT * FROM jsonb_populate_recordset(NULL::{table}, $1)"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&rows)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}

const GUIDE: &str = include_str!("../../../docs/rollback-delta.md");

async fn compared(source: &Database, restored: &Database) -> (Vec<String>, Comparison) {
    let mut lines = Vec::new();
    let mut keep = |line| {
        lines.push(line);
        Ok(())
    };
    let result = compare(source.pool(), restored.pool(), &mut keep)
        .await
        .unwrap();
    assert_eq!(result.unexplained, lines.len() as u64);
    (lines, result)
}

/// The whole way of the rollback guide, with an archive. The comparison has to become
/// clean once every row is reconciled, or nobody could ever start the bot again.
#[tokio::test]
async fn a_reconciled_database_compares_equal_after_the_whole_guide() {
    let (source, restored) = (Database::new().await, Database::new().await);
    source.before_the_backup().await;
    sqlx::raw_sql(LEFT_OUT_OF_ARCHIVES)
        .execute(source.pool())
        .await
        .unwrap();
    let archive = Archive::of(&source).await;
    let since: String = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
        .fetch_one(source.pool())
        .await
        .unwrap();
    source.after_the_backup().await;
    let by_hand = ErasureMode::Execute { actor: "by hand" };
    // Saved again with the same values. Only the tokens tell.
    sqlx::raw_sql(
        "UPDATE guild_settings SET guild_id = guild_id;
         UPDATE guild_settings SET guild_id = guild_id;
         UPDATE guild_settings SET guild_id = guild_id;",
    )
    .execute(source.pool())
    .await
    .unwrap();
    // Nobody waits for a deletion when the source is frozen.
    let waiting = [NOT_DELETED_YET.member, SETTLED[3].member];
    for member in waiting {
        erase_member(source.pool(), GUILD, member, by_hand)
            .await
            .unwrap();
    }
    let mut export = String::new();
    let mut keep = |line: String| {
        export.push_str(&line);
        export.push('\n');
        Ok(())
    };
    export_delta(source.pool(), &since, &mut keep)
        .await
        .unwrap();
    restored.bring_back(&archive).await;
    repeat_after_restore(&restored.db, &source.db, EXECUTE)
        .await
        .unwrap();
    for member in [&waiting[..], &[ERASED]].concat() {
        erase_member(restored.pool(), GUILD, member, by_hand)
            .await
            .unwrap();
    }
    apply_import(restored.pool(), &parse_import(&export).unwrap())
        .await
        .unwrap();

    let (lines, result) = compared(&source, &restored).await;
    let tables: Vec<&str> = lines
        .iter()
        .map(|line| line.split(' ').nth(1).unwrap())
        .collect();
    let to_copy = [
        "event_social_deliveries",
        "gateway_onboarding_jobs",
        "guild_settings",
        "guild_settings_revision",
        "live_sequence_watermarks",
        "xp_cooldowns",
    ];
    let sequences = ["sequence", "sequence"];
    assert_eq!(tables, [&to_copy[..], &sequences].concat(), "{lines:?}");
    let quarantined = ("moderation_scheduled_unbans".to_owned(), Kind::Different);
    assert_eq!(result.explained[&quarantined].0, 1);

    for table in to_copy
        .into_iter()
        .filter(|table| !table.starts_with("guild_settings"))
    {
        settle(source.pool(), restored.pool(), table).await;
    }
    sqlx::query(
        "SELECT setval('gateway_onboarding_jobs_id_seq', (SELECT last_value FROM gateway_onboarding_jobs_id_seq) + 40)",
    )
    .execute(restored.pool())
    .await
    .unwrap();
    let (revision, token): (i64, i64) = sqlx::query_as(
        "SELECT revision, last_value FROM guild_settings_revision, guild_settings_cas_seq",
    )
    .fetch_one(source.pool())
    .await
    .unwrap();
    let (_, guide) = GUIDE
        .split_once("```sql\n   SELECT setval('public.guild_settings_cas_seq'")
        .unwrap();
    let (tokens, _) = guide.split_once("```").unwrap();
    let tokens = format!("SELECT setval('public.guild_settings_cas_seq'{tokens}")
        .replace("TOKEN_MARK", &token.to_string())
        .replace("REVISION", &revision.to_string());
    sqlx::raw_sql(sqlx::AssertSqlSafe(tokens))
        .execute(restored.pool())
        .await
        .unwrap();
    // The copied queue still trusts its proof.
    let (lines, _) = compared(&source, &restored).await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("different gateway_onboarding_jobs id="));
    apply_import(restored.pool(), &[]).await.unwrap();
    let (lines, result) = compared(&source, &restored).await;
    assert!(lines.is_empty(), "{lines:?}");
    assert!(result.rows > 0 && result.tables > 100 && result.sequences > 10);
    source.close().await;
    restored.close().await;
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
