//! Runs every command of the restore guides as it is written there, with `sh` and the real
//! programs. A copy of the whole source may start. An older backup may not.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use two_bot_core::backup::dump::dump;

use super::privacy_restored::Database;

const ROLLBACK: &str = include_str!("../../../docs/rollback-delta.md");
const ONBOARDING: &str = include_str!("../../../docs/onboarding-operator-guide.md");

/// The commands under one heading, in the order in which the guide gives them.
struct Guide(VecDeque<(&'static str, String)>);

impl Guide {
    fn section(document: &'static str, heading: &str) -> Self {
        let (_, text) = document.split_once(&format!("\n{heading}\n")).unwrap();
        let level = heading.split(' ').next().unwrap();
        let end = ["\n# ", "\n## ", "\n### "]
            .iter()
            .filter(|next| next.trim().len() <= level.len())
            .filter_map(|next| text.find(next))
            .min();
        let mut blocks = VecDeque::new();
        let mut parts = text[..end.unwrap_or(text.len())].split("```");
        while let (Some(_), Some(block)) = (parts.next(), parts.next()) {
            let (language, commands) = block.split_once('\n').unwrap();
            let indent = commands.len() - commands.trim_start_matches(' ').len();
            let lines = commands
                .lines()
                .map(|line| line.get(indent..).unwrap_or(""));
            blocks.push_back((language, lines.collect::<Vec<_>>().join("\n")));
        }
        Self(blocks)
    }

    fn next(&mut self, language: &str, about: &str) -> String {
        let (found, commands) = self.0.pop_front().expect("one more block of commands");
        assert_eq!(found, language, "{commands}");
        assert!(commands.contains(about), "not {about}: {commands}");
        commands
    }

    /// A command that the test does not know would go to the operator untested.
    fn has_no_more(&self) {
        assert!(self.0.is_empty(), "no test runs these: {:?}", self.0);
    }
}

fn shell_quote(value: &OsStr) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(value.len() + 2);
    quoted.push(b'\'');
    for &byte in value.as_bytes() {
        if byte == b'\'' {
            quoted.extend_from_slice(br"'\''");
        } else {
            quoted.push(byte);
        }
    }
    quoted.push(b'\'');
    quoted
}

fn write_executable(path: &Path, contents: &[u8]) {
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn wrapper_script(program: &Path) -> Vec<u8> {
    let mut script = b"#!/bin/sh\nexec ".to_vec();
    script.extend_from_slice(&shell_quote(program.as_os_str()));
    script.extend_from_slice(b" \"$@\"\n");
    script
}

/// Works in a folder of their own, with the two databases in the variables of the guide.
struct Operator {
    dir: PathBuf,
    source: String,
    restored: String,
}

impl Operator {
    fn new(source: &Database, restored: &Database) -> Self {
        let any = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
        let (server, _) = any.rsplit_once('/').unwrap();
        let name = restored.test_db.name();
        let rollback_delta = PathBuf::from(env!("CARGO_BIN_EXE_rollback-delta"));
        let bot = std::env::var_os("TWO_BOT_TEST_BACKUP_BIN")
            .map_or_else(|| rollback_delta.with_file_name("two-bot"), PathBuf::from);
        assert!(bot.is_file(), "build it first: cargo build -p two-bot");
        let bot = std::path::absolute(&bot).unwrap();
        let dir = std::env::temp_dir().join(format!("restore-guide-{name}"));
        let operator = Self {
            dir,
            source: format!("{server}/{}", source.test_db.name()),
            restored: format!("{server}/{name}"),
        };
        let bin = operator.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, program) in [("rollback-delta", &rollback_delta), ("two-bot", &bot)] {
            write_executable(&bin.join(name), &wrapper_script(program));
        }
        // An operator checkout builds the same program.
        let built = "run -p two-bot-cutover --bin rollback-delta --locked --";
        let script = format!(
            "#!/bin/sh\n[ \"$1 $2 $3 $4 $5 $6 $7\" = '{built}' ] || exit 99\nshift 7\nexec rollback-delta \"$@\"\n"
        );
        write_executable(&bin.join("cargo"), script.as_bytes());
        operator
    }

    fn try_run(&self, commands: &str, variables: &[(&str, &str)]) -> Output {
        let path = std::env::var("PATH").unwrap();
        Command::new("sh")
            .args(["-ec", commands])
            .current_dir(&self.dir)
            .env_clear()
            .env("PATH", format!("{}/bin:{path}", self.dir.display()))
            .env("TWO_DATABASE_TLS", "local-only")
            .env("TWO_PREVIOUS_DATABASE_URL", &self.source)
            .env("TWO_DATABASE_URL", &self.restored)
            .envs(variables.iter().copied())
            .output()
            .unwrap()
    }

    fn run(&self, commands: &str, variables: &[(&str, &str)], exit: i32) -> String {
        let output = self.try_run(commands, variables);
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let (out, error) = (text(&output.stdout), text(&output.stderr));
        assert_eq!(output.status.code(), Some(exit), "{commands}\n{out}{error}");
        out
    }

    fn sql(&self, url: &str, sql: &str) -> String {
        let psql = r#"psql "$DATABASE" -XqAtw1 -v ON_ERROR_STOP=1 -c "$SQL""#;
        self.run(psql, &[("DATABASE", url), ("SQL", sql)], 0)
    }

    fn differences(&self, compare: &str) -> Vec<String> {
        let output = self.try_run(compare, &[]);
        let error = String::from_utf8_lossy(&output.stderr);
        let lines = std::fs::read_to_string(self.dir.join("differences.txt")).unwrap();
        let lines: Vec<String> = lines.lines().map(str::to_owned).collect();
        let expected = if lines.is_empty() { 0 } else { 3 };
        assert_eq!(output.status.code(), Some(expected), "{error}");
        lines
    }
}

impl Drop for Operator {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Rows that an archive leaves out, and rows that a restore changes on purpose.
const BEFORE_THE_BACKUP: &str = r#"
    INSERT INTO event_social_deliveries VALUES ('01ARZ3NDEKTSV4RRFFQ69G5FAV', NULL, '2026-08-01');
    INSERT INTO xp_cooldowns VALUES ('1773000000000000001', '123456789012345611', 'message', '2026-08-01');
    INSERT INTO gateway_onboarding_jobs (guild_id, shard_id, session_id, seq, occurred_at_ms, payload)
    VALUES ('1773000000000000001', 0, 's', 1, 1, '{"kind":"welcome","proven_join_ms":1}');
    INSERT INTO guild_settings (guild_id, key, value, updated_by, updated_at)
    VALUES ('1773000000000000001', 'k', '1', '5', '2026-08-01');
    INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at, reason, state, created_at)
    VALUES ('open', '1773000000000000001', '123456789012345611', '2027-08-01', 'x', 'pending', '2026-08-01');
    INSERT INTO sticky_messages (guild_id, channel_id, body, created_by, created_at, updated_by, updated_at)
    VALUES ('1', '10', 'old', '5', '2026-08-01', '5', '2026-08-01');"#;

/// None of the changes has a new time in the column that the export looks at. The last two
/// rows are the position of an older bot next to a newer one, and a message that waits.
const AFTER_THE_BACKUP: &str = "
    UPDATE moderation_scheduled_unbans SET retry_generation = 2;
    UPDATE sticky_messages SET body = 'new';
    UPDATE gateway_sessions SET verified_checkpoint = 1;
    SELECT nextval('events_id_seq') FROM generate_series(1, 40);
    ALTER SEQUENCE community_facts_id_seq RESTART WITH 42;
    INSERT INTO gateway_sessions (guild_id, shard_id, session_id, seq, resume_url, updated_at, verified_checkpoint)
    SELECT guild_id, shard_id + 1000000, 'older', seq, resume_url, updated_at, 'older' FROM gateway_sessions;
    INSERT INTO backfill_cursors (family, cursor)
    SELECT 'late-message:' || guild_id || ':' || id || ':1', 'channel:1' FROM events ORDER BY id LIMIT 1;";

const UNBAN: &str = "SELECT state, retry_generation FROM moderation_scheduled_unbans";

async fn run_sql(database: &Database, sql: &'static str) {
    sqlx::raw_sql(sql).execute(database.pool()).await.unwrap();
}

#[test]
fn wrapper_scripts_are_regular_files_and_preserve_special_paths() {
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp = TempDir(std::env::temp_dir().join(format!(
        "restore-guide-wrapper-{}-{nanos}",
        std::process::id()
    )));
    let target_dir = temp.0.join("dir with 'quotes' $DOLLAR");
    let bin = temp.0.join("bin");
    std::fs::create_dir_all(&target_dir).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let target = target_dir.join("two-bot");
    write_executable(&target, b"#!/bin/sh\nprintf '%s\\n' \"$@\"\n");
    let wrapper = bin.join("two-bot");
    write_executable(&wrapper, &wrapper_script(&target));

    let metadata = std::fs::symlink_metadata(&wrapper).unwrap();
    assert!(!metadata.file_type().is_symlink());
    assert!(metadata.file_type().is_file());
    assert_eq!(metadata.permissions().mode() & 0o111, 0o111);

    let output = Command::new(&wrapper)
        .args(["one two", "it's", "$HOME"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "one two\nit's\n$HOME\n"
    );
}

/// A command that settles one row fits some tables and harms others. Only the programs,
/// which are tested for every table, may change a restored database.
#[test]
fn no_guide_changes_a_restored_database_by_hand() {
    let (_, restored) = ONBOARDING.split_once("\n### Restored databases\n").unwrap();
    let (restored, _) = restored.split_once("\n### ").unwrap();
    let blocks = [ROLLBACK, restored].map(|guide| guide.split("```").skip(1).step_by(2));
    let by_hand: Vec<&str> = blocks
        .into_iter()
        .flatten()
        .filter(|block| block.starts_with("sql") || block.contains("psql"))
        .collect();
    assert!(by_hand.is_empty(), "{by_hand:#?}");
}

#[tokio::test]
async fn a_copy_of_the_whole_source_may_start_after_every_step() {
    let mut first = Guide::section(ROLLBACK, "## Before the bot starts on a restored database");
    let mut steps = Guide::section(ONBOARDING, "### Restored databases");
    let (source, copy) = (Database::new().await, Database::new().await);
    source.before_the_backup().await;
    run_sql(&source, BEFORE_THE_BACKUP).await;
    source.after_the_backup().await;
    run_sql(&source, AFTER_THE_BACKUP).await;
    let operator = Operator::new(&source, &copy);
    copy.becomes_a_copy_of(&source).await;

    let compare = first.next("sh", "rollback-delta compare");
    first.has_no_more();
    let proofs = operator.differences(&compare);
    let named = |table: &str| proofs.iter().any(|line| line.starts_with(table));
    assert!(named("different gateway_onboarding_jobs id="), "{proofs:?}");
    assert!(named("different gateway_sessions "), "{proofs:?}");

    operator.run(&steps.next("sh", "empty.ndjson"), &[], 0);
    let left = operator.run(&steps.next("sh", "two-bot repeat-privacy"), &[], 0);
    for none in ["opt-outs\t0\n", "requested deletions\t0\n", "DRY RUN"] {
        assert!(left.contains(none), "{left}");
    }
    let actor = [("TWO_ERASURE_ACTOR", "5")];
    let repeated = operator.run(&steps.next("sh", "--execute"), &actor, 0);
    assert!(repeated.contains("REPEATED AND VERIFIED"), "{repeated}");
    assert_eq!(steps.next("sh", "rollback-delta compare"), compare);
    steps.has_no_more();
    assert_eq!(operator.differences(&compare), [""; 0]);

    // By the record of the source it has not run, so the bot still has to do it once.
    assert_eq!(operator.sql(&operator.restored, UNBAN).trim(), "pending|2");
    source.close().await;
    copy.close().await;
}

#[tokio::test]
async fn a_whole_copy_with_no_member_rows_needs_no_server_purges() {
    let (source, copy) = (Database::new().await, Database::new().await);
    run_sql(
        &source,
        "INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ('101', '1');
         INSERT INTO privacy_opt_out_audit (guild_id, member_id) VALUES ('101', '1');
         INSERT INTO event_store (guild_id, event_type, event_time, dedup_key) VALUES
             ('101', 'VOICE_STATE_UPDATE', now(), 'after-opt-out'),
             ('102', 'VOICE_STATE_UPDATE', now(), 'capture-only');
         INSERT INTO music_member_erasure_fences (guild_id, member_key, fenced_at)
             VALUES ('103', decode(repeat('00', 32), 'hex'), now());",
    )
    .await;
    let operator = Operator::new(&source, &copy);
    copy.becomes_a_copy_of(&source).await;

    let mut steps = Guide::section(ONBOARDING, "### Restored databases");
    operator.run(&steps.next("sh", "empty.ndjson"), &[], 0);
    let preview = steps.next("sh", "two-bot repeat-privacy");
    let execute = steps.next("sh", "--execute");
    let compare = steps.next("sh", "rollback-delta compare");
    for _ in 0..2 {
        let dry = operator.run(&preview, &[], 0);
        let done = operator.run(&execute, &[("TWO_ERASURE_ACTOR", "5")], 0);
        let differences = operator.differences(&compare);
        assert!(differences.is_empty(), "{dry}{done}{differences:?}");
        assert!(dry.contains("servers to purge\t0\n"), "{dry}");
        assert!(done.contains("REPEATED AND VERIFIED"), "{done}");
        let queued = operator.sql(
            &operator.restored,
            "SELECT count(*) FROM retention_guild_purge_queue",
        );
        assert_eq!(queued.trim(), "0");
    }
    source.close().await;
    copy.close().await;
}

/// Each step says that it worked, and still the bot would do things again.
#[tokio::test]
async fn an_older_backup_is_refused_also_after_an_import() {
    let mut steps = Guide::section(ONBOARDING, "### Restored databases");
    let mut import = Guide::section(ROLLBACK, "## Importing an export");
    let (source, restored) = (Database::new().await, Database::new().await);
    let operator = Operator::new(&source, &restored);
    source.before_the_backup().await;
    run_sql(&source, BEFORE_THE_BACKUP).await;
    let since = "SELECT to_json(date_trunc('second', clock_timestamp())) #>> '{}'";
    let since = operator.sql(&operator.source, since);
    dump(source.pool(), &operator.dir.join("backup.ndjson.gz"))
        .await
        .unwrap();
    source.after_the_backup().await;
    run_sql(&source, AFTER_THE_BACKUP).await;
    // Both of these run while the variable still names the source.
    let at_source = [
        ("TWO_DATABASE_URL", operator.source.as_str()),
        ("TWO_RESTORE_URL", &operator.restored),
        ("SINCE", since.trim()),
    ];
    operator.run("two-bot restore backup.ndjson.gz --force", &at_source, 0);
    // The guide skips these. The import of the rows does their work.
    steps.next("sh", "empty.ndjson");
    let what_is_left = steps.next("sh", "two-bot repeat-privacy");
    steps.next("sh", "--execute");
    let export = r#"rollback-delta --since "$SINCE" --backup backup.ndjson.gz --export rollback-rows.ndjson"#;
    operator.run(export, &at_source, 0);
    operator.run(&import.next("sh", "rollback-delta import"), &[], 0);
    let imported = operator.try_run(&import.next("sh", "--apply"), &[]);
    assert!(
        matches!(imported.status.code(), Some(0 | 3)),
        "{imported:?}"
    );
    import.has_no_more();
    let left = operator.run(&what_is_left, &[], 0);
    for none in ["opt-outs\t0\n", "requested deletions\t0\n", "by hand\t0\n"] {
        assert!(left.contains(none), "{left}");
    }

    let lines = operator.differences(&steps.next("sh", "rollback-delta compare"));
    for expected in [
        "behind sequence community_facts_id_seq: the source is at 42",
        "behind sequence events_id_seq: ",
        "different moderation_scheduled_unbans request_id=open",
        "different sticky_messages guild_id=1 channel_id=10",
        "missing event_social_deliveries ",
        "missing xp_cooldowns ",
    ] {
        let found = lines.iter().any(|line| line.starts_with(expected));
        assert!(found, "{expected}: {lines:#?}");
    }
    let unban = operator.sql(&operator.restored, UNBAN);
    assert_eq!(unban.trim(), "quarantined|", "as the restore left it");
    source.close().await;
    restored.close().await;
}
