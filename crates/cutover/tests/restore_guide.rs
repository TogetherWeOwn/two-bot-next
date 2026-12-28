//! Runs every command of the restore guides as it is written there, with `sh`, `psql`
//! and the real programs, until `rollback-delta compare` lets the bot start.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use sqlx::PgPool;
use two_bot_core::backup::dump::dump;
use two_bot_cutover::retention::{request_user_deletion, run_retention, RetentionMode};

use super::privacy_restored::{Database, ERASED, GUILD, NOT_DELETED_YET, SETTLED};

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

/// How the guide settles the lines of a comparison.
struct Settle {
    example: String,
    delete: String,
    copy: String,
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
        let dir = std::env::temp_dir().join(format!("restore-guide-{name}"));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let rollback_delta = PathBuf::from(env!("CARGO_BIN_EXE_rollback-delta"));
        let bot = std::env::var_os("TWO_BOT_TEST_BACKUP_BIN")
            .map_or_else(|| rollback_delta.with_file_name("two-bot"), PathBuf::from);
        assert!(bot.is_file(), "build it first: cargo build -p two-bot");
        for (name, program) in [("rollback-delta", &rollback_delta), ("two-bot", &bot)] {
            std::os::unix::fs::symlink(program, dir.join("bin").join(name)).unwrap();
        }
        // An operator checkout builds the same program.
        let cargo = dir.join("bin/cargo");
        let built = "run -p two-bot-cutover --bin rollback-delta --locked --";
        let script = format!(
            "#!/bin/sh\n[ \"$1 $2 $3 $4 $5 $6 $7\" = '{built}' ] || exit 99\nshift 7\nexec rollback-delta \"$@\"\n"
        );
        std::fs::write(&cargo, script).unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            source: format!("{server}/{}", source.test_db.name()),
            restored: format!("{server}/{name}"),
        }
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

    /// Settles each named row with the guide's commands, and returns what PostgreSQL
    /// refused. Rows of one table go together, as the guide allows.
    fn settle(
        &self,
        guide: &Settle,
        lines: &[String],
        columns: &BTreeMap<String, BTreeSet<String>>,
    ) -> Vec<String> {
        let mut work: BTreeMap<(&str, &str), Vec<String>> = BTreeMap::new();
        for line in lines {
            let mut parts = line.splitn(3, ' ');
            let (kind, table) = (parts.next().unwrap(), parts.next().unwrap());
            let key = condition(&columns[table], parts.next().unwrap());
            work.entry((table, kind)).or_default().push(key);
        }
        let mut left: Vec<_> = work.into_iter().collect();
        loop {
            let (before, mut cleared) = (left.len(), false);
            let mut refused = Vec::new();
            left.retain(|((table, kind), keys)| {
                let commands = match *kind {
                    "extra" => guide.delete.clone(),
                    "missing" => guide.copy.clone(),
                    "different" => format!("{}\n{}", guide.delete, guide.copy),
                    other => panic!("no such step: {other} {table}"),
                };
                let example = guide.example.lines().map(|line| match line {
                    l if l.starts_with("table=") => format!("table={table}"),
                    l if l.starts_with("key=") => "key=$KEY".to_owned(),
                    l => l.to_owned(),
                });
                let example: Vec<String> = example.collect();
                let commands = format!("{}\n{commands}", example.join("\n"));
                let done = self.try_run(&commands, &[("KEY", &keys.join(" OR "))]);
                if !done.status.success() {
                    let error = String::from_utf8_lossy(&done.stderr).into_owned();
                    if let Some((child, key)) = self.refers_to_it(&error) {
                        let commands = format!("table={child}\nkey=$KEY\n{}", guide.delete);
                        cleared |= self.try_run(&commands, &[("KEY", &key)]).status.success();
                    }
                    refused.push(format!("{kind} {table}: {error}"));
                }
                !done.status.success()
            });
            // Rows that refer to each other need an order.
            if left.is_empty() || (left.len() == before && !cleared) {
                return refused;
            }
        }
    }

    /// The rows that keep another one from being deleted, as the error describes them.
    fn refers_to_it(&self, error: &str) -> Option<(String, String)> {
        let (_, constraint) = error.split_once("violates foreign key constraint \"")?;
        let (_, detail) = error.split_once("DETAIL:  Key (")?;
        let (_, values) = detail.split_once(")=(")?;
        let (values, child) = values.split_once(") is still referenced from table \"")?;
        let (constraint, child) = (constraint.split('"').next()?, child.split('"').next()?);
        let columns = self.sql(
            &self.restored,
            &format!(
                "SELECT a.attname FROM pg_constraint c, unnest(c.conkey) WITH ORDINALITY k(n, i)
                 JOIN pg_attribute a ON a.attnum = k.n
                 WHERE c.conname = '{constraint}' AND c.conrelid = 'public.{child}'::regclass
                   AND a.attrelid = c.conrelid ORDER BY k.i"
            ),
        );
        let key = columns.lines().zip(values.split(", "));
        let key: Vec<String> = key
            .map(|(name, value)| format!("{name} = '{value}'"))
            .collect();
        Some((child.to_owned(), key.join(" AND ")))
    }
}

impl Drop for Operator {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn columns(pool: &PgPool) -> BTreeMap<String, BTreeSet<String>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_name::text, column_name::text FROM information_schema.columns
         WHERE table_schema = 'public'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut columns: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (table, column) in rows {
        columns.entry(table).or_default().insert(column);
    }
    columns
}

/// The key of a line as the condition that the guide describes.
fn condition(columns: &BTreeSet<String>, key: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for word in key.split(' ') {
        let name = word.split('=').next().unwrap();
        // A value such as a time can hold a space.
        if columns.contains(name) || parts.is_empty() {
            parts.push(word.to_owned());
        } else {
            let part = parts.last_mut().unwrap();
            *part = format!("{part} {word}");
        }
    }
    let lookup = ROLLBACK
        .lines()
        .find_map(|line| line.trim().strip_prefix("`encode(sha256("))
        .expect("the guide has to say how to find a hashed value");
    let lookup = format!("encode(sha256({}", lookup.trim_end_matches("`."));
    let sql = parts.iter().map(|part| match part.split_once('=') {
        None => part.clone(),
        Some((column, value)) => match value.strip_prefix("sha256:") {
            Some(digits) => lookup.replace("COLUMN", column).replace("DIGITS", digits),
            None => format!("{column} = '{value}'"),
        },
    });
    format!("({})", sql.collect::<Vec<_>>().join(" AND "))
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
    VALUES ('open', '1773000000000000001', '123456789012345611', '2027-08-01', 'x', 'pending', '2026-08-01');
    INSERT INTO sticky_messages (guild_id, channel_id, body, created_by, created_at, updated_by, updated_at)
    VALUES ('1', '10', 'old', '5', '2026-08-01', '5', '2026-08-01'),
           ('1', '11', 'same', '5', '2026-08-01', '5', '2026-08-01');"#;

/// None of these has a new time in the column that the export looks at. The settings are
/// saved again with the same values, so only the tokens tell.
const AFTER_THE_BACKUP: &str = r#"
    UPDATE sticky_messages SET body = 'new' WHERE channel_id = '10';
    INSERT INTO sticky_messages (guild_id, channel_id, body, created_by, created_at, updated_by, updated_at)
    VALUES ('1', '12', 'later', '5', '2026-08-01', '5', '2026-08-01');
    UPDATE guild_settings SET guild_id = guild_id;
    UPDATE guild_settings SET guild_id = guild_id;
    INSERT INTO guild_settings_audit (guild_id, key, old_value, new_value, actor, at)
    VALUES ('1773000000000000001', 'k', NULL, '1', '5', '2026-08-01');
    SELECT nextval('events_id_seq') FROM generate_series(1, 40);"#;

const REQUESTS: &str = "SELECT count(*), count(receipt_id) FROM retention_deletion_requests";

/// The whole way of both guides after a restore, each block of commands in its order.
#[tokio::test]
async fn every_command_of_the_restore_guides_works_in_order() {
    let mut guide = Guide::section(ROLLBACK, "## Importing an export after a restore");
    let mut privacy = Guide::section(ONBOARDING, "### Restored databases");
    let (source, restored) = (Database::new().await, Database::new().await);
    let operator = Operator::new(&source, &restored);
    source.before_the_backup().await;
    let seed = sqlx::raw_sql(LEFT_OUT_OF_ARCHIVES);
    seed.execute(source.pool()).await.unwrap();
    dump(source.pool(), &operator.dir.join("backup.ndjson.gz"))
        .await
        .unwrap();
    let since = "SELECT to_json(date_trunc('second', clock_timestamp())) #>> '{}'";
    let since = operator.sql(&operator.source, since).trim().to_owned();
    source.after_the_backup().await;
    let later = sqlx::raw_sql(AFTER_THE_BACKUP);
    later.execute(source.pool()).await.unwrap();

    // 1. The bot finishes what waits. One request comes too late for that.
    let pending = guide.next("sql", "retention_deletion_requests");
    let waiting = |operator: &Operator| operator.sql(&operator.source, &pending).lines().count();
    assert_eq!(waiting(&operator), 2);
    run_retention(source.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!(waiting(&operator), 0);
    let late = SETTLED[0].member;
    request_user_deletion(source.pool(), GUILD, late)
        .await
        .unwrap();
    assert_eq!(waiting(&operator), 1);
    let requests = operator.sql(&operator.source, REQUESTS);
    let events = operator.sql(&operator.source, "SELECT last_value FROM events_id_seq");

    // 2. The export, while the variable still names the source.
    let at_source = [
        ("TWO_DATABASE_URL", operator.source.as_str()),
        ("since", &since),
    ];
    operator.run(&guide.next("sh", "--export"), &at_source, 0);
    operator.run(&guide.next("sh", "rollback-delta import"), &[], 0);

    // 3 and 4.
    let target = [
        at_source[0],
        ("TWO_RESTORE_URL", operator.restored.as_str()),
    ];
    operator.run(&guide.next("sh", "two-bot restore"), &target, 0);
    let sequences = guide.next("sh", "pg_sequences");
    operator.run(&sequences, &[], 0);
    let next = "SELECT last_value FROM events_id_seq";
    assert_eq!(operator.sql(&operator.restored, next), events);

    // 5. The steps of the other guide.
    operator.run(&privacy.next("sh", "empty.ndjson"), &[], 0);
    let dry_run = privacy.next("sh", "two-bot repeat-privacy");
    let left = operator.run(&dry_run, &[], 0);
    assert!(left.contains("DRY RUN"), "{left}");
    let actor = [
        ("TWO_ERASURE_ACTOR", "5"),
        ("guild", GUILD),
        ("member", ERASED),
    ];
    let repeated = operator.run(&privacy.next("sh", "--execute"), &actor, 0);
    assert!(repeated.contains("REPEATED AND VERIFIED"), "{repeated}");
    operator.run(&privacy.next("sh", "erase-member"), &actor, 0);
    privacy.has_no_more();

    // 6 and 7. The import keeps the later cutoffs and says so.
    let import = guide.next("sh", "--apply");
    let imported = operator.try_run(&import, &[]);
    assert!(
        matches!(imported.status.code(), Some(0 | 3)),
        "{imported:?}"
    );
    let left = operator.run(&dry_run, &[], 0);
    for none in ["opt-outs\t0\n", "requested deletions\t0\n"] {
        assert!(left.contains(none), "{left}");
    }

    // 8. The example is one of the rows, so it runs as it stands.
    let compare = guide.next("sh", "rollback-delta compare");
    let settle = Settle {
        example: guide.next("sh", "table="),
        delete: guide.next("sh", "DELETE"),
        copy: guide.next("sh", "\\copy"),
    };
    let tokens = guide.next("sql", "guild_settings_revision");
    let end_proofs = guide.next("sh", "empty.ndjson");
    guide.has_no_more();

    let lines = operator.differences(&compare);
    let example = "different sticky_messages guild_id=1 channel_id=10".to_owned();
    assert!(lines.contains(&example), "{lines:?}");
    let commands = [&*settle.example, &settle.delete, &settle.copy].join("\n");
    operator.run(&commands, &[], 0);
    let rest = operator.differences(&compare);
    assert_eq!(rest.len(), lines.len() - 1, "only that row: {rest:?}");

    let columns = columns(source.pool()).await;
    for _ in 0..4 {
        let lines = operator.differences(&compare);
        let settings = |line: &String| line.contains(" guild_settings_revision ");
        let rows: Vec<String> = lines.into_iter().filter(|line| !settings(line)).collect();
        let refused = operator.settle(&settle, &rows, &columns);
        assert!(refused.is_empty(), "{refused:?}");
    }
    let revision = "SELECT revision FROM guild_settings_revision";
    let revision = operator.sql(&operator.source, revision);
    let tokens = tokens.replace("REVISION", revision.trim());
    operator.sql(&operator.restored, &tokens);
    // The copied queue still trusts its proof.
    let lines = operator.differences(&compare);
    let queue = "different gateway_onboarding_jobs id=";
    assert!(
        lines.iter().any(|line| line.starts_with(queue)),
        "{lines:?}"
    );
    operator.run(&end_proofs, &[], 0);
    assert_eq!(operator.differences(&compare), [""; 0]);

    // The members can still see what became of their requests.
    assert_eq!(operator.sql(&operator.restored, REQUESTS), requests);
    let of_one = |member: &str| format!("{REQUESTS} WHERE user_id = '{member}'");
    let (done, open) = (of_one(NOT_DELETED_YET.member), of_one(late));
    assert_eq!(operator.sql(&operator.restored, &done).trim(), "1|1");
    assert_eq!(operator.sql(&operator.restored, &open).trim(), "1|0");
    let mut files: Vec<_> = std::fs::read_dir(&operator.dir)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    let kept = [
        "backup.ndjson.gz",
        "bin",
        "differences.txt",
        "empty.ndjson",
        "rollback-delta.json",
        "rollback-rows.ndjson",
    ];
    assert_eq!(files, kept, "no copied row and no list of sequences stays");
    source.close().await;
    restored.close().await;
}

/// A row that the guide cannot settle would keep the bot off for good.
#[tokio::test]
async fn the_guide_can_settle_a_row_of_every_table() {
    let mut guide = Guide::section(ROLLBACK, "## Importing an export after a restore");
    let mut block = |about: &str| loop {
        let (_, commands) = guide.0.pop_front().expect("such a command");
        if commands.contains(about) {
            return commands;
        }
    };
    let sequences = block("pg_sequences");
    let compare = block("rollback-delta compare");
    let settle = Settle {
        example: block("table="),
        delete: block("DELETE"),
        copy: block("\\copy"),
    };
    let tokens = block("guild_settings_revision");
    let end_proofs = block("empty.ndjson");

    let (full, bare) = (Database::new().await, Database::new().await);
    for seed in [
        include_str!("../../core/tests/fixtures/backup_schema_seed.sql"),
        include_str!("fixtures/voice_seeding_erasure.sql"),
    ] {
        sqlx::raw_sql(seed).execute(full.pool()).await.unwrap();
    }
    let columns = columns(full.pool()).await;
    let steps = |operator: &Operator| {
        operator.run(&sequences, &[], 0);
        for _ in 0..4 {
            let lines = operator.differences(&compare);
            let revision = |line: &String| line.contains(" guild_settings_revision ");
            let rows: Vec<String> = lines.into_iter().filter(|line| !revision(line)).collect();
            let refused = operator.settle(&settle, &rows, &columns);
            let known = |line: &String| line.contains("guild_settings_audit is append-only");
            assert!(refused.iter().all(known), "{refused:#?}");
        }
        let revision = "SELECT revision FROM guild_settings_revision";
        let revision = operator.sql(&operator.source, revision);
        let tokens = tokens.replace("REVISION", revision.trim());
        operator.sql(&operator.restored, &tokens);
        operator.run(&end_proofs, &[], 0);
        operator.differences(&compare)
    };

    // Every row is missing.
    let missing = Operator::new(&full, &bare);
    let lines = missing.differences(&compare);
    let tables: BTreeSet<&str> = lines
        .iter()
        .filter_map(|line| line.strip_prefix("missing ")?.split(' ').next())
        .collect();
    assert!(tables.len() > 100, "{} tables", tables.len());
    assert_eq!(steps(&missing), [""; 0]);
    drop(missing);

    // Every row is extra. Nobody can delete from the log of the settings.
    let new = Database::new().await;
    let extra = Operator::new(&new, &bare);
    let left = steps(&extra);
    let log = |line: &String| line.starts_with("extra guild_settings_audit ");
    assert!(!left.is_empty() && left.iter().all(log), "{left:#?}");
    drop(extra);
    for database in [full, bare, new] {
        database.close().await;
    }
}
