//! Milestones that move to an earlier message after a backup, and then a
//! rollback to that backup (#3507).
//!
//! Two processes with their own memory write to `live`. `target` is restored
//! from a real backup of it. `live` then gets more messages, the real
//! `rollback-delta` program exports what changed since the backup, and imports
//! it into `target`. Message N goes to channel N and is sent before N + 1.

#![allow(clippy::print_stdout)] // The counts are the result.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::Value;
use sqlx::PgPool;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use two_bot_core::backup::dump::{dump, restore};
use two_bot_core::gateway_funnel::GatewayFunnelBuffer;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::{
    format_iso_millis, ChannelClass, EventType, FunnelEvent, FunnelHandlers, FunnelStore,
    MessageInput,
};
use two_bot_cutover::db::CutoverDb;
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::{opt_back_in, opt_out_member};
use two_bot_cutover::{record_earliest, FunnelWrite};
use two_bot_store::journal::{entries_since, watermark_for, JournalOp};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
const MEMBER: u64 = 123_456_789_012_345_678;
const BOT_MEMBER: u64 = 123_456_789_012_345_679;
const RUNGS: [&str; 3] = ["first_message", "second_message", "third_message"];

/// Both ways the gateway commits a message: alone, and with other writes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Path {
    Funnel,
    Full,
}

const PATHS: [Path; 2] = [Path::Funnel, Path::Full];

struct Process {
    handlers: FunnelHandlers<GatewayFunnelBuffer>,
    store: GatewaySessionStore,
    session: &'static str,
    sequence: u64,
}

impl Process {
    /// Start as the bot does, with the milestones stored so far.
    async fn start(pool: &PgPool, session: &'static str) -> Self {
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let mut process = Self {
            handlers: FunnelHandlers::new(GatewayFunnelBuffer::default(), None, None),
            store,
            session,
            sequence: 0,
        };
        process.restart().await;
        process
    }

    /// The same session goes on in a process that knows only what is stored.
    async fn restart(&mut self) {
        let stored = self.store.milestones().await.unwrap();
        let buffer = GatewayFunnelBuffer::from_milestones(stored);
        self.handlers = FunnelHandlers::new(buffer, None, None);
    }

    async fn deliver(
        &mut self,
        member: u64,
        channel: u64,
        sent: OffsetDateTime,
        path: Path,
    ) -> Result<(), sqlx::Error> {
        self.receive(member, channel, sent);
        self.commit(path).await
    }

    fn receive(&mut self, member: u64, channel: u64, sent: OffsetDateTime) {
        self.handlers.on_message(MessageInput {
            guild_id: GUILD.parse().unwrap(),
            member_id: member,
            is_bot: false,
            message_id: None,
            webhook_id: None,
            is_staff_automation: false,
            channel_id: channel,
            channel_class: ChannelClass::Human,
            capture_only: false,
            occurred_at: Some(iso(sent)),
            content_length: None,
            has_embed_or_attachment: false,
        });
    }

    /// One message of each of these members at most, all in one commit.
    async fn deliver_batch(
        &mut self,
        batch: &[Case],
        message: impl Fn(&Case) -> Option<(u64, OffsetDateTime)>,
    ) {
        let mut any = false;
        for case in batch {
            if let Some((message, sent)) = message(case) {
                self.receive(case.member, message, sent);
                any = true;
            }
        }
        assert!(batch.iter().all(|case| case.path == batch[0].path));
        if any {
            self.commit(batch[0].path).await.unwrap();
        }
    }

    /// Store what the handlers have recorded. Each save takes the checkpoint as it finds
    /// it, so both processes can save in turn with what they remember. A bot that is not
    /// the last to have saved is refused; `gateway_shared_milestones` tests that.
    async fn commit(&mut self, path: Path) -> Result<(), sqlx::Error> {
        self.sequence += 1;
        let session = GatewaySession {
            session_id: self.session.into(),
            sequence: self.sequence,
            resume_url: "ws://milestone-rollback".into(),
            updated_at_ms: 1_760_000_000_000,
        };
        let mut batch = self.handlers.store().take_batch();
        if let Path::Full = path {
            batch.bots.push((GUILD.parse().unwrap(), BOT_MEMBER));
        }
        GatewaySessionStore::new(self.store.pool().clone(), GUILD.into(), 0)
            .commit_dispatch(&session, batch)
            .await?;
        Ok(())
    }
}

fn iso(at: OffsetDateTime) -> String {
    format_iso_millis((at.unix_timestamp_nanos() / 1_000_000) as i64)
}

fn scratch(kind: &str) -> std::path::PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "milestone-rollback-{}-{next}.{kind}",
        std::process::id()
    ))
}

/// Every message milestone as stored, by id.
async fn rows(pool: &PgPool) -> BTreeMap<i64, Value> {
    let rows: Vec<(i64, Value)> = sqlx::query_as(
        "SELECT id, to_jsonb(stored) FROM events AS stored WHERE event_type = ANY($1)",
    )
    .bind(RUNGS.map(str::to_owned).to_vec())
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter().collect()
}

/// The messages in each member's milestones, first to third.
async fn ladders(pool: &PgPool) -> HashMap<String, Vec<i32>> {
    let rows: Vec<(String, Vec<i32>)> = sqlx::query_as(
        "SELECT member_id, array_agg(substr(source, 9)::int ORDER BY array_position($1, event_type))
         FROM events WHERE event_type = ANY($1) GROUP BY member_id",
    )
    .bind(RUNGS.map(str::to_owned).to_vec())
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter().collect()
}

async fn ladder(pool: &PgPool) -> Vec<i32> {
    let mut all = ladders(pool).await;
    all.remove(&MEMBER.to_string()).unwrap_or_default()
}

/// Every member row, by member.
async fn member_rows(pool: &PgPool) -> HashMap<String, Value> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT member_id, to_jsonb(stored) FROM members AS stored WHERE NOT is_bot",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter().collect()
}

/// The first and third message of a member row.
fn first_and_third(row: Option<&Value>) -> Option<[&Value; 2]> {
    row.map(|row| [&row["first_message_at"], &row["third_message_at"]])
}

/// The same two times, as the gateway writes them.
fn message_times(row: &Value) -> [String; 2] {
    let times = first_and_third(Some(row)).unwrap();
    times.map(|at| iso(OffsetDateTime::parse(at.as_str().unwrap(), &Rfc3339).unwrap()))
}

/// The rows that the journal marks as moved. Each entry is only a row id.
async fn marked(pool: &PgPool) -> Vec<i64> {
    let entries = entries_since(pool, "events", 0).await.unwrap();
    let last = entries.last().map(|entry| entry.id);
    assert_eq!(watermark_for(pool, "events").await.unwrap(), last);
    assert!(entries.iter().all(|entry| entry.pre_image.is_none()));
    let moved = entries
        .iter()
        .filter(|entry| entry.op == JournalOp::MilestoneMove);
    moved
        .map(|entry| entry.row_identity.parse().unwrap())
        .collect()
}

#[derive(Debug, Default)]
struct Imported {
    exit: i32,
    moved: u64,
    /// Per table: inserted, already present, left out, divergent.
    tables: BTreeMap<String, [u64; 4]>,
}

/// Run `action` whenever a move wants its entry in the journal.
async fn refuse_entries(pool: &PgPool, action: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {action}; RETURN NEW; END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON rollback_journal FOR EACH ROW
         WHEN (NEW.op = 'update') EXECUTE FUNCTION refuse();"
    )))
    .execute(pool)
    .await
    .unwrap();
}

async fn accept_entries(pool: &PgPool) {
    sqlx::raw_sql("DROP FUNCTION refuse() CASCADE")
        .execute(pool)
        .await
        .unwrap();
}

/// The messages that wait for their milestones: what is noted of each.
async fn waiting(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT family, cursor FROM backfill_cursors ORDER BY family")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Every waiting message as stored, with the time of its last try.
async fn noted(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(note) FROM backfill_cursors AS note
         WHERE starts_with(family, 'late-message:') ORDER BY family",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn position(pool: &PgPool) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT session_id, seq FROM gateway_sessions")
        .fetch_all(pool)
        .await
        .unwrap()
}

struct Rollback {
    live: TestDatabase,
    second: PgPool,
    target: TestDatabase,
    base_url: String,
    started: OffsetDateTime,
    /// `T_f`: the time right before the backup.
    cut: String,
    backup: std::path::PathBuf,
}

impl Rollback {
    async fn new() -> Self {
        let base_url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
        let create = || async {
            let db = TestDatabase::create(&base_url, &sqlx::migrate!("./migrations"))
                .await
                .unwrap();
            // Production runs both migration chains; the journal is in this one.
            two_bot_store::migrate(db.pool()).await.unwrap();
            // With both chains, the erasure wants one owner, as in production.
            sqlx::raw_sql("ALTER SCHEMA public OWNER TO CURRENT_USER")
                .execute(db.pool())
                .await
                .unwrap();
            db
        };
        let (live, target) = tokio::join!(create(), create());
        Self {
            second: live.independent_pool().await.unwrap(),
            live,
            target,
            base_url,
            started: OffsetDateTime::now_utc(),
            cut: String::new(),
            backup: scratch("dump"),
        }
    }

    /// Message `n`, sent in the minute before the test began.
    fn sent(&self, n: u64) -> OffsetDateTime {
        self.started - Duration::minutes(1) + Duration::milliseconds(100 * n as i64)
    }

    async fn processes(&self) -> [Process; 2] {
        [
            Process::start(self.live.pool(), "old").await,
            Process::start(&self.second, "new").await,
        ]
    }

    /// Store messages through both processes in turn, then back up and restore.
    async fn after_backup(messages: &[u64], path: Path) -> (Self, [Process; 2]) {
        let mut run = Self::new().await;
        let mut processes = run.processes().await;
        for (n, message) in messages.iter().enumerate() {
            let sent = run.sent(*message);
            let to = &mut processes[n % 2];
            to.deliver(MEMBER, *message, sent, path).await.unwrap();
        }
        run.back_up().await;
        (run, processes)
    }

    async fn back_up(&mut self) {
        self.back_up_what_is_stored().await;
        assert_eq!(rows(self.live.pool()).await, rows(self.target.pool()).await);
    }

    async fn back_up_what_is_stored(&mut self) {
        self.dump().await;
        self.restore().await;
    }

    async fn restore(&self) {
        restore(self.target.pool(), &self.backup).await.unwrap();
    }

    async fn dump(&mut self) {
        self.cut = sqlx::query_scalar(
            "SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
        )
        .fetch_one(self.live.pool())
        .await
        .unwrap();
        let _ = std::fs::remove_file(&self.backup);
        dump(self.live.pool(), &self.backup).await.unwrap();
    }

    /// Back up while `write` waits in the database at its `statement` on `events`,
    /// in a transaction that began before the backup. It commits after it. The wait
    /// stands for a slow statement, so the limit for locks does not end it.
    async fn back_up_during(
        &mut self,
        statement: &str,
        write: impl Future<Output = Result<(), sqlx::Error>>,
    ) {
        let live = self.second.clone();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION hold() RETURNS trigger LANGUAGE plpgsql SET lock_timeout = 0
                 AS $$ BEGIN PERFORM pg_advisory_xact_lock_shared(3507); RETURN NEW; END $$;
             CREATE TRIGGER hold BEFORE {statement} ON events FOR EACH ROW EXECUTE FUNCTION hold();"
        )))
        .execute(&live)
        .await
        .unwrap();
        let mut hold = live.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(3507)")
            .execute(&mut *hold)
            .await
            .unwrap();
        let backup = async {
            let waits = "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted AND locktype = 'advisory' AND objid = 3507
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))";
            let started = std::time::Instant::now();
            while !sqlx::query_scalar::<_, bool>(waits)
                .fetch_one(&mut *hold)
                .await
                .unwrap()
            {
                let waited = started.elapsed().as_secs();
                assert!(waited < 30, "no {statement} on events to wait for");
                tokio::task::yield_now().await;
            }
            self.dump().await;
            hold.rollback().await.unwrap();
        };
        let (written, ()) = tokio::join!(write, backup);
        written.unwrap();
        self.restore().await;
    }

    /// The export for a rollback to the backup, as `docs/rollback-delta.md` says.
    /// The file decides which events count, so even a `T_f` of now loses none.
    async fn export_for_rollback(&self) -> String {
        let now = iso(OffsetDateTime::now_utc());
        self.export_with(&["--since", &now, "--backup", self.backup.to_str().unwrap()])
            .await
    }

    async fn program(&self, side: &TestDatabase, args: Vec<String>) -> std::process::Output {
        let (server, _) = self.base_url.rsplit_once('/').unwrap();
        let database = format!("{server}/{}", side.name());
        let run = move || {
            Command::new(env!("CARGO_BIN_EXE_rollback-delta"))
                .env_clear()
                .env("TWO_DATABASE_URL", database)
                .env("TWO_DATABASE_TLS", "local-only")
                .env("TWO_DB_POOL_MAX", "1")
                .args(args)
                .output()
                .unwrap()
        };
        tokio::task::spawn_blocking(run).await.unwrap()
    }

    /// Export what changed since `since`, which is right if the bot was stopped.
    async fn export(&self, since: &str) -> String {
        self.export_with(&["--since", since]).await
    }

    /// The report counts what the file has. Only the file has the older rows of
    /// members who were removed.
    async fn export_with(&self, args: &[&str]) -> String {
        let file = scratch("ndjson");
        let mut args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        args.extend(["--export".to_owned(), file.to_str().unwrap().to_owned()]);
        let output = self.program(&self.live, args).await;
        assert!(output.status.success(), "{output:?}");
        let lines = std::fs::read_to_string(&file).unwrap();
        std::fs::remove_file(file).unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        for table in report["tables"].as_array().unwrap() {
            if ["events", "members", "backfill_cursors"].contains(&table["table"].as_str().unwrap())
            {
                let start = format!("{{\"table\":{}", table["table"]);
                let line = |line: &&str| {
                    line.starts_with(&start)
                        || line.ends_with(&format!("\"table\":{}}}", table["table"]))
                };
                let count = lines.lines().filter(line).count();
                let counted = table["count"].as_u64().unwrap() as usize;
                let removed =
                    lines.contains("privacy_opt_out_audit") || lines.contains("erasure_fences");
                assert!(counted == count || removed && counted < count, "{start}");
            }
        }
        lines
    }

    async fn import(&self, lines: &str) -> Imported {
        let file = scratch("ndjson");
        std::fs::write(&file, lines).unwrap();
        let path = file.to_str().unwrap();
        let args = ["import", "--file", path, "--apply", "--allow-live-target"].map(str::to_owned);
        let output = self.program(&self.target, args.into()).await;
        std::fs::remove_file(&file).unwrap();
        let mut imported = Imported {
            exit: output.status.code().unwrap(),
            ..Imported::default()
        };
        for line in String::from_utf8(output.stderr).unwrap().lines() {
            let numbers = |text: &str| -> Vec<u64> {
                text.split_whitespace()
                    .filter_map(|word| word.parse().ok())
                    .collect()
            };
            if let Some(line) = line.strip_prefix("rollback-delta import: table ") {
                let (table, counts) = line.split_once(": ").unwrap();
                let counts = numbers(counts).try_into().unwrap();
                imported.tables.insert(table.to_owned(), counts);
            } else if let Some(line) = line.strip_prefix("rollback-delta import: moved ") {
                imported.moved = numbers(line)[0];
            }
        }
        imported
    }

    async fn close(self) {
        let _ = std::fs::remove_file(&self.backup);
        self.second.close().await;
        self.live.close().await.unwrap();
        self.target.close().await.unwrap();
    }
}

/// For a setup statement that fills a table. On a busy machine it takes longer than the
/// limit of the fixture.
async fn without_hurry(pool: &sqlx::PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL statement_timeout = '60s'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// All 24 orders of four messages.
fn orders() -> Vec<[u64; 4]> {
    let mut orders = Vec::new();
    for a in 1..=4 {
        for b in (1..=4).filter(|b| *b != a) {
            for c in (1..=4).filter(|c| *c != a && *c != b) {
                orders.push([a, b, c, 10 - a - b - c]);
            }
        }
    }
    orders
}

struct Case {
    member: u64,
    order: [u64; 4],
    split: u64,
    path: Path,
    /// When each of the four messages is sent.
    times: [OffsetDateTime; 4],
}

/// How many members of [`every_schedule`] share a commit.
const BATCH: usize = 32;

/// What went wrong in one backup point, by kind.
type Wrong = BTreeMap<&'static str, usize>;

/// Every order and split of four messages, backed up after `cut` of them.
/// With `next_day`, both processes are replaced at the backup, and messages
/// later than all stored ones are sent after it. Otherwise all are sent before.
/// Each schedule has a member of its own. Every message of a member is in a commit of its
/// own, with messages of other members. `gateway_shared_milestones` has all orders and
/// splits with a commit for each message.
async fn every_schedule(cut: usize, next_day: bool) -> (String, Wrong) {
    let mut run = Rollback::new().await;
    let mut cases = Vec::new();
    for path in PATHS {
        for order in orders() {
            for split in 0..8 {
                let member = MEMBER + 1_000 + cases.len() as u64;
                let stored = order[..cut].iter().max().copied().unwrap_or(0);
                let times = [1, 2, 3, 4].map(|message| {
                    let later = next_day && message > stored;
                    run.sent(message) + Duration::seconds(if later { 180 } else { 0 })
                });
                cases.push(Case {
                    member,
                    order,
                    split,
                    path,
                    times,
                });
            }
        }
    }
    let message = |case: &Case, message: u64| Some((message, case.times[message as usize - 1]));

    let mut processes = run.processes().await;
    for step in 0..=4 {
        if step == cut {
            run.back_up().await;
            if next_day {
                for process in &mut processes {
                    process.restart().await;
                }
            }
        }
        for batch in cases.chunks(BATCH) {
            for (n, process) in processes.iter_mut().enumerate() {
                let next = |case: &Case| {
                    let mine = (case.split >> step & 1) as usize == n;
                    message(case, *case.order.get(step).filter(|_| mine)?)
                };
                process.deliver_batch(batch, next).await;
            }
        }
    }
    // Everything again to both, newest first.
    for process in &mut processes {
        for batch in cases.chunks(BATCH) {
            for n in (1..=4).rev() {
                process.deliver_batch(batch, |case| message(case, n)).await;
            }
        }
    }

    let mut wrong = Wrong::new();
    let mut count = |what, number| {
        if number > 0 {
            *wrong.entry(what).or_default() += number;
        }
    };
    let live = rows(run.live.pool()).await;
    let not_exact = |ladders: &HashMap<String, Vec<i32>>| {
        let exact = |case: &&Case| ladders.get(&case.member.to_string()) != Some(&vec![1, 2, 3]);
        cases.iter().filter(exact).count()
    };
    count(
        "live is not 1, 2, 3",
        not_exact(&ladders(run.live.pool()).await),
    );
    let marked: BTreeSet<i64> = marked(run.live.pool()).await.into_iter().collect();
    let backup = rows(run.target.pool()).await;
    let changed: BTreeSet<i64> = backup
        .iter()
        .filter(|(id, row)| live.get(id) != Some(row))
        .map(|(id, _)| *id)
        .collect();
    count(
        "moved without a marker",
        changed.difference(&marked).count(),
    );

    let members = member_rows(run.live.pool()).await;
    let not_in_backup = run.export_for_rollback().await;
    let since_backup = run.export(&run.cut).await;
    let everything = run.export("1970-01-01T00:00:00Z").await;
    let to_restore = live
        .iter()
        .filter(|(id, row)| backup.get(id) != Some(row))
        .map(|(id, _)| *id)
        .collect::<BTreeSet<_>>();
    let exported = exported_events(&not_in_backup);
    count(
        "exported against the file, but not needed, or the reverse",
        exported.symmetric_difference(&to_restore).count(),
    );
    let since = exported_events(&since_backup);
    count(
        "needed, but not exported by time",
        to_restore.difference(&since).count(),
    );
    let mut results = Vec::new();
    for file in [&not_in_backup, &not_in_backup, &since_backup, &everything] {
        results.push(run.import(file).await);
        let restored = rows(run.target.pool()).await;
        let differ = live
            .iter()
            .filter(|(id, row)| restored.get(id) != Some(row));
        count("restored event differs", differ.count());
        let restored = member_rows(run.target.pool()).await;
        let differ = members
            .iter()
            .filter(|(id, row)| first_and_third(restored.get(*id)) != first_and_third(Some(row)));
        count("restored member row differs", differ.count());
        count(
            "restored is not 1, 2, 3",
            not_exact(&ladders(run.target.pool()).await),
        );
    }
    let moved_again: u64 = results[1..].iter().map(|result| result.moved).sum();
    count("moved again", moved_again as usize);

    let restored = member_rows(run.target.pool()).await;
    let mut other_columns: BTreeMap<&str, usize> = BTreeMap::new();
    for (member, row) in &members {
        for (column, value) in row.as_object().unwrap() {
            if restored.get(member).is_none_or(|row| row[column] != *value) {
                *other_columns.entry(column).or_default() += 1;
            }
        }
    }

    // A bot on the restored database gets everything again and one more message.
    let before = rows(run.target.pool()).await;
    let mut bot = Process::start(run.target.pool(), "restored").await;
    let next = run.started + Duration::minutes(10);
    for batch in cases.chunks(BATCH) {
        for step in 0..4 {
            bot.deliver_batch(batch, |case| message(case, case.order[step]))
                .await;
        }
        bot.deliver_batch(batch, |_| Some((5, next))).await;
    }
    let after = rows(run.target.pool()).await;
    let changed_again = after.iter().filter(|(id, row)| before.get(id) != Some(row));
    count("changed on the restored database", changed_again.count());
    let first = &results[0];
    let line = format!(
        "TABLE backup after {cut} | {} | members {} | stored rows that moved after it {} | moved by the import {} | exits {:?} | divergent {:?} | member columns that differ {other_columns:?}",
        if next_day { "later ones sent after it, both restarted" } else { "all sent before it" },
        cases.len(),
        changed.len(),
        first.moved,
        results.iter().map(|result| result.exit).collect::<Vec<_>>(),
        first
            .tables
            .iter()
            .filter(|(_, counts)| counts[3] > 0)
            .map(|(table, counts)| format!("{table} {}", counts[3]))
            .collect::<Vec<_>>(),
    );
    run.close().await;
    (line, wrong)
}

/// Both commit paths, all orders, splits, and backup points.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_at_any_point_keeps_the_first_three_messages() {
    let mut results = Vec::new();
    // Two at a time. Each can open 18 connections, and PostgreSQL takes 100 by default.
    for cut in 0..=4 {
        for run in [false, true].map(|next_day| tokio::spawn(every_schedule(cut, next_day))) {
            results.push(run.await.unwrap());
        }
    }
    for (line, wrong) in &results {
        println!("{line} | wrong {wrong:?}");
    }
    assert!(results.iter().all(|(_, wrong)| wrong.is_empty()));
}

/// A bot keeps writing during a backup. What it had begun to store before the
/// backup, and stored after it, is not in the backup.
#[tokio::test]
async fn what_was_being_stored_during_the_backup_is_restored() {
    let mut wrong = Vec::new();
    // The third message is new, or it moves the milestone from the fourth.
    for (before, statement) in [(&[1, 2][..], "INSERT"), (&[1, 2, 4], "UPDATE")] {
        for writer in [Some(Path::Funnel), Some(Path::Full), None] {
            let case = format!("{writer:?} after {before:?}");
            let path = writer.unwrap_or(Path::Full);
            let (mut run, [mut old, _]) = Rollback::after_backup(before, path).await;
            let (live, late) = (run.live.pool().clone(), run.sent(3));
            let db = CutoverDb::from_pool(live.clone());
            run.back_up_during(statement, async {
                match writer {
                    Some(path) => old.deliver(MEMBER, 3, late, path).await,
                    None => record_earliest(&db, &backfilled("third_message", 3, late))
                        .await
                        .map(|_| ()),
                }
            })
            .await;
            assert_eq!(ladder(&live).await, [1, 2, 3], "{case}");
            let in_backup: Vec<i32> = before.iter().map(|message| *message as i32).collect();
            assert_eq!(ladder(run.target.pool()).await, in_backup, "{case}");

            let file = run.export_for_rollback().await;
            for import in 1..=2 {
                run.import(&file).await;
                let target = run.target.pool();
                let [on_live, on_target] = [&live, target].map(member_rows);
                let (on_live, on_target) = tokio::join!(on_live, on_target);
                let member = &MEMBER.to_string();
                if rows(target).await != rows(&live).await
                    || first_and_third(on_target.get(member))
                        != first_and_third(on_live.get(member))
                {
                    let stored = ladder(target).await;
                    wrong.push(format!("{case}, import {import}: {stored:?}"));
                }
            }
            run.close().await;
        }
    }
    assert!(wrong.is_empty(), "{} of 12: {wrong:#?}", wrong.len());
}

/// The stored times are cut to the millisecond. Writes that begin right at
/// `T_f`, or later in the same millisecond, belong to the export.
#[tokio::test]
async fn a_message_stored_in_the_millisecond_of_the_cut_is_exported() {
    let mut missing = Vec::new();
    for before in [&[1, 2][..], &[1, 2, 4]] {
        for path in PATHS {
            let (run, [mut old, _]) = Rollback::after_backup(before, path).await;
            let live = run.live.pool();
            sqlx::raw_sql(
                "CREATE TABLE begun (at timestamptz, stored timestamptz);
                 CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO begun VALUES (now(), NEW.recorded_at); RETURN NEW; END $$;
                 CREATE TRIGGER note BEFORE INSERT ON rollback_journal FOR EACH ROW EXECUTE FUNCTION note();",
            )
            .execute(live)
            .await
            .unwrap();
            old.deliver(MEMBER, 3, run.sent(3), path).await.unwrap();
            let [begun, stored]: [String; 2] = sqlx::query_as::<_, (String, String)>(
                "SELECT to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
                        to_char(stored AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') FROM begun",
            )
            .fetch_one(live)
            .await
            .unwrap()
            .into();
            assert_eq!(begun[..23], stored[..23]);
            for since in [stored, begun] {
                if member_lines(&run.export(&since).await) != 2 {
                    missing.push(format!("{path:?} after {before:?}, since {since}"));
                }
            }
            run.close().await;
        }
    }
    assert!(missing.is_empty(), "{} of 8: {missing:#?}", missing.len());
}

/// While the journal refuses to note a move, only the late message waits. The
/// other messages are stored, and the saved position goes on. The next process
/// moves the milestones once the journal works.
#[tokio::test]
async fn a_refused_entry_holds_back_only_its_own_message() {
    for path in PATHS {
        let (run, mut processes) = Rollback::after_backup(&[1, 2, 4], path).await;
        let live = run.live.pool();
        let before = rows(live).await;
        refuse_entries(live, "RAISE 'no entry'").await;
        let [old, _] = &mut processes;
        let late = old.deliver(MEMBER, 3, run.sent(3), path).await;
        assert!(late.is_ok(), "{path:?}: {late:?}");
        let third: i64 =
            sqlx::query_scalar("SELECT id FROM events WHERE event_type = 'third_message'")
                .fetch_one(live)
                .await
                .unwrap();
        let sent = run.sent(3).unix_timestamp_nanos() / 1_000_000;
        let note = (
            format!("late-message:{GUILD}:{third}:{sent}"),
            "channel:3".to_owned(),
        );
        assert_eq!(waiting(live).await, [note]);

        let other = MEMBER + 10;
        old.deliver(other, 5, run.sent(5), path).await.unwrap();
        assert_eq!(ladders(live).await[&other.to_string()], [5]);
        assert_eq!(
            position(live).await,
            [("old".to_owned(), old.sequence as i64)]
        );
        assert_eq!(old.store.settle_late_messages().await.unwrap(), 1);
        let mut kept = rows(live).await;
        kept.retain(|id, _| before.contains_key(id));
        assert_eq!(kept, before, "{path:?}: no move without an entry");
        assert!(marked(live).await.is_empty(), "{path:?}");

        accept_entries(live).await;
        old.restart().await;
        assert_eq!(old.store.settle_late_messages().await.unwrap(), 0);
        assert!(waiting(live).await.is_empty(), "{path:?}");
        assert_eq!(ladders(live).await[&MEMBER.to_string()], [1, 2, 3]);
        assert_eq!(marked(live).await, [third], "{path:?}");

        // Neither another try nor the same messages again change anything.
        let settled = rows(live).await;
        assert_eq!(old.store.settle_late_messages().await.unwrap(), 0);
        for (member, message) in [(MEMBER, 3), (other, 5)] {
            let sent = run.sent(message);
            old.deliver(member, message, sent, path).await.unwrap();
        }
        assert_eq!(rows(live).await, settled, "{path:?}");
        assert_eq!(marked(live).await, [third], "{path:?}");
        run.close().await;
    }
}

/// A late first message moves two milestones and adds the third. If the second
/// entry is refused, the first move does not stay either.
#[tokio::test]
async fn the_moves_of_one_message_happen_together() {
    for path in PATHS {
        let (run, mut processes) = Rollback::after_backup(&[2, 3], path).await;
        let live = run.live.pool();
        let before = rows(live).await;
        refuse_entries(
            live,
            "IF (SELECT count(*) FROM rollback_journal WHERE op = 'update') = 1 THEN RAISE 'no second entry'; END IF",
        )
        .await;
        let [old, _] = &mut processes;
        old.deliver(MEMBER, 1, run.sent(1), path).await.unwrap();
        assert_eq!(rows(live).await, before, "{path:?}");
        assert!(marked(live).await.is_empty(), "{path:?}");
        assert_eq!(waiting(live).await.len(), 1, "{path:?}");

        accept_entries(live).await;
        assert_eq!(old.store.settle_late_messages().await.unwrap(), 0);
        assert_eq!(ladder(live).await, [1, 2, 3], "{path:?}");
        assert_eq!(marked(live).await.len(), 2, "{path:?}");
        let inserted: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM rollback_journal WHERE table_name = 'events' AND op = 'insert'",
        )
        .fetch_one(live)
        .await
        .unwrap();
        assert_eq!(inserted, 3, "{path:?}: the new row has its entry too");
        run.close().await;
    }
}

/// If the message can't even be noted, or the connection is lost, nothing is
/// saved: the position stays, and Discord can send the message again.
#[tokio::test]
async fn a_message_that_cannot_be_noted_fails_the_commit() {
    for path in PATHS {
        for action in [
            "RAISE 'no entry'",
            "PERFORM pg_terminate_backend(pg_backend_pid()), pg_sleep(5)",
        ] {
            let case = format!("{path:?}: {action}");
            let (run, mut processes) = Rollback::after_backup(&[1, 2, 4], path).await;
            // The first process loses its connection in the second case.
            let live = &run.second;
            let (before, saved) = (rows(live).await, position(live).await);
            refuse_entries(live, action).await;
            sqlx::raw_sql(
                "CREATE TRIGGER refuse BEFORE INSERT ON backfill_cursors FOR EACH ROW EXECUTE FUNCTION refuse()",
            )
            .execute(live)
            .await
            .unwrap();
            let [old, _] = &mut processes;
            let late = run.sent(3);
            assert!(old.deliver(MEMBER, 3, late, path).await.is_err(), "{case}");
            assert_eq!(rows(live).await, before, "{case}");
            assert_eq!(position(live).await, saved, "{case}");
            assert!(marked(live).await.is_empty(), "{case}");
            assert!(waiting(live).await.is_empty(), "{case}");

            accept_entries(live).await;
            old.restart().await;
            old.deliver(MEMBER, 3, late, path).await.unwrap();
            assert_eq!(ladder(live).await, [1, 2, 3], "{case}");
            assert_eq!(marked(live).await.len(), 1, "{case}");
            run.close().await;
        }
    }
}

/// Four messages in every order, through two processes, while the journal refuses
/// every entry or every fourth one. A message needs up to three.
#[tokio::test]
async fn any_order_ends_right_once_the_journal_works() {
    for (action, works) in [
        ("RAISE 'no entry'", false),
        (
            "IF nextval('tries') % 4 = 0 THEN RAISE 'no entry'; END IF",
            true,
        ),
    ] {
        let run = Rollback::new().await;
        let live = run.live.pool();
        sqlx::query("CREATE SEQUENCE tries")
            .execute(live)
            .await
            .unwrap();
        refuse_entries(live, action).await;
        let mut processes = run.processes().await;
        let cases = PATHS
            .into_iter()
            .flat_map(|path| orders().into_iter().map(move |order| (path, order)));
        let mut members = 0;
        for (path, order) in cases {
            for (n, message) in order.into_iter().enumerate() {
                let sent = run.sent(message);
                processes[n % 2]
                    .deliver(MEMBER + members, message, sent, path)
                    .await
                    .unwrap();
            }
            members += 1;
        }
        let late = waiting(live).await.len();
        println!("{action}: {late} of {} messages wait", 4 * members);
        assert!(late > 0);
        if !works {
            accept_entries(live).await;
        }
        for process in &mut processes {
            process.restart().await;
        }
        let mut tries = 0;
        while processes[tries % 2]
            .store
            .settle_late_messages()
            .await
            .unwrap()
            > 0
        {
            tries += 1;
            assert!(tries <= 2 * late, "no progress");
        }
        let ends = ladders(live).await;
        assert_eq!(ends.len() as u64, members);
        let wrong: Vec<_> = ends.iter().filter(|(_, end)| **end != [1, 2, 3]).collect();
        assert!(wrong.is_empty(), "{action}: {wrong:?}");
        let sent = [1, 3].map(|n| iso(run.sent(n)));
        for (member, row) in member_rows(live).await {
            assert_eq!(message_times(&row), sent, "{action}: {member}");
        }
        run.close().await;
    }
}

/// Both processes find the same messages. Each message is settled once.
#[tokio::test]
async fn two_processes_can_settle_at_once() {
    let run = Rollback::new().await;
    let live = run.live.pool();
    refuse_entries(live, "RAISE 'no entry'").await;
    let [mut old, new] = run.processes().await;
    for member in 0..8 {
        for message in [1, 2, 4, 3] {
            let sent = run.sent(message);
            old.deliver(MEMBER + member, message, sent, Path::Funnel)
                .await
                .unwrap();
        }
    }
    assert_eq!(waiting(live).await.len(), 8);
    accept_entries(live).await;
    let settle = tokio::join!(
        old.store.settle_late_messages(),
        new.store.settle_late_messages()
    );
    assert!(matches!(settle, (Ok(0), Ok(0))), "{settle:?}");
    assert!(ladders(live).await.values().all(|end| *end == [1, 2, 3]));
    assert_eq!(marked(live).await.len(), 8);
    run.close().await;
}

/// A waiting message does not outlive the member's data, even while the journal
/// still refuses every entry and an older message waits before it.
#[tokio::test]
async fn a_waiting_message_goes_with_its_member() {
    let other = MEMBER + 10;
    for path in PATHS {
        for removal in [Removal::OptOut, Removal::Erasure] {
            let case = format!("{path:?} {removal:?}");
            let (run, mut processes) = Rollback::after_backup(&[1, 2, 4], path).await;
            let live = run.live.pool();
            let [old, _] = &mut processes;
            for message in [1, 2, 4] {
                let sent = run.sent(message);
                old.deliver(other, message, sent, path).await.unwrap();
            }
            refuse_entries(live, "RAISE 'no entry'").await;
            old.deliver(other, 3, run.sent(3), path).await.unwrap();
            let before = waiting(live).await;
            old.deliver(MEMBER, 3, run.sent(3), path).await.unwrap();
            let noted = waiting(live).await;
            assert_eq!(noted.len(), 2, "{case}");
            assert!(
                !format!("{noted:?}").contains(&MEMBER.to_string()),
                "{case}"
            );
            remove(&run.live, removal).await;
            let left = rows_about_member(live, MEMBER).await;
            assert_eq!(old.store.settle_late_messages().await.unwrap(), 1);
            assert_eq!(waiting(live).await, before, "{case}");
            assert_eq!(rows_about_member(live, MEMBER).await, left, "{case}");
            assert!(!ladders(live).await.contains_key(&MEMBER.to_string()));
            run.close().await;
        }
    }
}

/// A waiting message crosses with the export, and the bot on the restored
/// database moves the milestones there. So does one of a member that the backup
/// does not know at all.
#[tokio::test]
async fn a_waiting_message_survives_a_rollback() {
    for path in PATHS {
        let (run, mut processes) = Rollback::after_backup(&[1, 2, 4], path).await;
        let (live, target) = (run.live.pool(), run.target.pool());
        refuse_entries(live, "RAISE 'no entry'").await;
        let [old, _] = &mut processes;
        old.deliver(MEMBER, 3, run.sent(3), path).await.unwrap();
        let newcomer = MEMBER + 10;
        for message in [1, 2, 4, 3] {
            let sent = run.sent(message);
            old.deliver(newcomer, message, sent, path).await.unwrap();
        }
        let args = [
            "--since",
            &run.cut,
            "--backup",
            run.backup.to_str().unwrap(),
        ];
        let file = run.export_with(&args).await;
        for _ in 0..2 {
            run.import(&file).await;
            assert_eq!(waiting(target).await, waiting(live).await, "{path:?}");
        }
        let restored = Process::start(target, "restored").await;
        // The second time, the file has brought the note back.
        for _ in 0..2 {
            assert_eq!(restored.store.settle_late_messages().await.unwrap(), 0);
            for member in [MEMBER, newcomer] {
                let end = &ladders(target).await[&member.to_string()];
                assert_eq!(*end, [1, 2, 3], "{path:?} {member}");
            }
            assert_eq!(marked(target).await.len(), 2, "{path:?}");
            assert!(waiting(target).await.is_empty(), "{path:?}");
            run.import(&file).await;
        }
        run.close().await;
    }
}

/// `late` waits on `live` before the backup, and nobody tries it again.
async fn waits_before_the_backup(
    before: [u64; 3],
    late: u64,
    path: Path,
) -> (Rollback, Process, Value) {
    let mut run = Rollback::new().await;
    let live = run.live.pool().clone();
    let [mut old, _] = run.processes().await;
    for message in before {
        let sent = run.sent(message);
        old.deliver(MEMBER, message, sent, path).await.unwrap();
    }
    refuse_entries(&live, "RAISE 'no entry'").await;
    old.deliver(MEMBER, late, run.sent(late), path)
        .await
        .unwrap();
    let mut notes = noted(&live).await;
    assert_eq!(notes.len(), 1);
    run.back_up().await;
    (run, old, notes.remove(0))
}

/// Such a message is in neither the backup nor the changes after it.
#[tokio::test]
async fn a_message_that_waited_before_the_backup_survives_a_rollback() {
    let mut wrong = Vec::new();
    // One milestone moves, or all three.
    for (before, late, moves) in [([1, 2, 4], 3, 1), ([2, 3, 4], 1, 3)] {
        for (path, with_file) in PATHS
            .into_iter()
            .flat_map(|path| [(path, false), (path, true)])
        {
            let case = format!("{late} after {before:?}, {path:?}, backup file {with_file}");
            let (run, _, note) = waits_before_the_backup(before, late, path).await;
            // Cursors of the backfills, as old as the note, are not exported.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "INSERT INTO backfill_cursors SELECT family, '7', '{}'::timestamptz - interval '1 second'
                 FROM unnest(ARRAY['members', 'history-metadata:1:2']) AS family",
                run.cut
            )))
            .execute(run.live.pool())
            .await
            .unwrap();
            let file = match with_file {
                true => run.export_for_rollback().await,
                false => run.export(&run.cut).await,
            };
            assert_eq!(
                noted(run.live.pool()).await,
                std::slice::from_ref(&note),
                "{case}"
            );
            assert!(
                !file.contains("history-metadata") && !file.contains("\"members\",\"updated_at")
            );

            let exits = [run.import(&file).await.exit, run.import(&file).await.exit];
            let target = run.target.pool();
            let crossed = noted(target).await == [note];
            let restored = Process::start(target, "restored").await;
            let mut ends = Vec::new();
            // The second time, the file has brought the note back.
            for _ in 0..2 {
                let left = restored.store.settle_late_messages().await.unwrap();
                let times = message_times(&member_rows(target).await[&MEMBER.to_string()]);
                let right = times == [1, 3].map(|n| iso(run.sent(n)));
                ends.push((
                    left,
                    ladder(target).await,
                    right,
                    marked(target).await.len(),
                ));
                run.import(&file).await;
            }
            let right = (0, vec![1, 2, 3], true, moves);
            if !(exits == [0, 0] && crossed && ends == [right.clone(), right]) {
                wrong.push(format!(
                    "{case}: exits {exits:?}, note crossed {crossed}, \
                     (waiting, milestones, member times right, moves) {ends:?}"
                ));
            }
            run.close().await;
        }
    }
    assert!(wrong.is_empty(), "{} of 8: {wrong:#?}", wrong.len());
}

/// A note names a row by its id. In the target, that id can be another row.
#[tokio::test]
async fn a_waiting_message_goes_only_to_its_own_row() {
    let other = (MEMBER + 10).to_string();
    let mut wrong = Vec::new();
    for case in ["another member", "written again", "opted out", "erased"] {
        let (run, old, _) = waits_before_the_backup([1, 2, 4], 3, Path::Funnel).await;
        // Tried after the backup, so the time alone exports it too.
        assert_eq!(old.store.settle_late_messages().await.unwrap(), 1);
        let file = run.export(&run.cut).await;
        let target = run.target.pool();
        match case {
            "opted out" => remove(&run.target, Removal::OptOut).await,
            "erased" => remove(&run.target, Removal::Erasure).await,
            _ => {
                let change = match case {
                    "another member" => {
                        "member_id = $1, idempotency_key = replace(idempotency_key, member_id, $1)"
                    }
                    _ => "recorded_at = recorded_at + interval '1 millisecond' WHERE $1 <> ''",
                };
                sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE events SET {change}")))
                    .bind(&other)
                    .execute(target)
                    .await
                    .unwrap();
            }
        }
        let before = rows(target).await;
        for import in 1..=2 {
            let result = run.import(&file).await;
            let notes = noted(target).await.len();
            let counts = result.tables.get("backfill_cursors").copied();
            if (result.exit, counts, notes) != (3, Some([0, 1, 0, 1]), 0) {
                wrong.push(format!("{case}, import {import}: exit {}, inserted/present/left out/divergent {counts:?}, notes {notes}", result.exit));
            }
        }
        let restored = Process::start(target, "restored").await;
        restored.store.settle_late_messages().await.unwrap();
        if rows(target).await != before {
            wrong.push(format!(
                "{case}: the message went to {:?}",
                ladders(target).await
            ));
        }
        run.close().await;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Whoever removes the member, and wherever, the message does not come back.
#[tokio::test]
async fn a_message_that_waited_before_the_backup_goes_with_its_member() {
    for removal in [Removal::OptOut, Removal::Erasure] {
        for on_live in [true, false] {
            let case = format!("{removal:?}, on live {on_live}");
            let (run, old, note) = waits_before_the_backup([1, 2, 4], 3, Path::Full).await;
            let target = run.target.pool();
            // Tried after the backup, so the time alone would export it.
            assert_eq!(old.store.settle_late_messages().await.unwrap(), 1);
            if on_live {
                remove(&run.live, removal).await;
            }
            // The bot is stopped, so the note is still there.
            assert_eq!(noted(run.live.pool()).await[0]["family"], note["family"]);
            let backup = run.backup.to_str().unwrap();
            let args = ["--since", &run.cut, "--backup", backup];
            let file = run.export_with(&args).await;
            assert_eq!(file.contains("late-message:"), !on_live, "{case}");
            for _ in 0..2 {
                run.import(&file).await;
            }
            assert_eq!(noted(target).await.len(), usize::from(!on_live), "{case}");
            // An erasure there too, then the same file again.
            remove(&run.target, Removal::Erasure).await;
            let mut restored = Process::start(target, "restored").await;
            assert_eq!(restored.store.settle_late_messages().await.unwrap(), 0);
            run.import(&file).await;
            assert!(noted(target).await.is_empty(), "{case}");
            assert_eq!(restored.store.settle_late_messages().await.unwrap(), 0);
            assert!(ladder(target).await.is_empty(), "{case}");
            assert!(marked(target).await.is_empty(), "{case}");
            // Another member is not affected.
            let (member, sent) = (MEMBER + 10, run.sent(1));
            restored.deliver(member, 1, sent, Path::Full).await.unwrap();
            assert_eq!(ladders(target).await[&member.to_string()], [1], "{case}");
            run.close().await;
        }
    }
}

/// A restore replaces the rows that the notes in the target name.
#[tokio::test]
async fn a_restore_keeps_only_the_messages_that_wait_for_the_same_row() {
    let mut run = Rollback::new().await;
    let target = run.target.pool().clone();
    // Both databases count their rows from 1. The target had its own bot.
    let stranger = MEMBER + 10;
    let mut bot = Process::start(&target, "target").await;
    refuse_entries(&target, "RAISE 'no entry'").await;
    let [mut old, _] = run.processes().await;
    for message in [1, 2, 4] {
        let sent = run.sent(message);
        old.deliver(MEMBER, message, sent, Path::Full)
            .await
            .unwrap();
        bot.deliver(stranger, message, sent, Path::Full)
            .await
            .unwrap();
    }
    bot.deliver(stranger, 3, run.sent(3), Path::Full)
        .await
        .unwrap();
    assert_eq!(noted(&target).await.len(), 1);
    run.back_up().await;
    let after_restore = noted(&target).await;
    accept_entries(&target).await;
    bot.store.settle_late_messages().await.unwrap();
    assert_eq!(ladder(&target).await, [1, 2, 4], "a stranger's message");
    assert!(after_restore.is_empty(), "{after_restore:?}");

    // The same backup again, in place: one member is in it, one is newer.
    refuse_entries(&target, "RAISE 'no entry'").await;
    let mut bot = Process::start(&target, "target").await;
    for message in [1, 2, 4, 3] {
        let sent = run.sent(message);
        bot.deliver(stranger, message, sent, Path::Full)
            .await
            .unwrap();
    }
    let newer = noted(&target).await;
    bot.deliver(MEMBER, 3, run.sent(3), Path::Full)
        .await
        .unwrap();
    let mut kept = noted(&target).await;
    assert_eq!((newer.len(), kept.len()), (1, 2));
    kept.retain(|note| *note != newer[0]);
    restore(&target, &run.backup).await.unwrap();
    assert_eq!(noted(&target).await, kept);
    accept_entries(&target).await;
    assert_eq!(bot.store.settle_late_messages().await.unwrap(), 0);
    assert_eq!(ladder(&target).await, [1, 2, 3]);
    assert_eq!(ladders(&target).await.len(), 1);
    run.close().await;
}

/// Waiting messages count for the limit of an export like any other row.
#[tokio::test]
async fn waiting_messages_keep_the_export_limit() {
    let (run, _, note) = waits_before_the_backup([1, 2, 4], 3, Path::Funnel).await;
    let mut fill = without_hurry(run.live.pool()).await;
    sqlx::query(
        "INSERT INTO backfill_cursors
         SELECT $1 || n, 'channel:3', $2::timestamptz - interval '1 minute' FROM generate_series(1, 50000) AS n",
    )
    .bind(note["family"].as_str().unwrap())
    .bind(&run.cut)
    .execute(&mut *fill)
    .await
    .unwrap();
    fill.commit().await.unwrap();
    let since = ["--since", &run.cut].map(str::to_owned);
    let count = |output: &std::process::Output| {
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let tables = report["tables"].as_array().unwrap();
        let cursors = tables.iter().find(|t| t["table"] == "backfill_cursors");
        cursors.unwrap()["count"].clone()
    };
    let report = run.program(&run.live, since.to_vec()).await;
    assert!(report.status.success());
    assert_eq!(count(&report), 50_001);
    let file = scratch("ndjson");
    let export = ["--export", file.to_str().unwrap()].map(str::to_owned);
    let refused = run.program(&run.live, [since, export].concat()).await;
    let message = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(2), "{message}");
    assert!(message.contains("export row cap exceeded for table backfill_cursors"));
    let _ = std::fs::remove_file(file);
    sqlx::query("DELETE FROM backfill_cursors WHERE family = $1")
        .bind(note["family"].as_str().unwrap())
        .execute(run.live.pool())
        .await
        .unwrap();
    let lines = run.export(&run.cut).await;
    assert_eq!(lines.matches("late-message:").count(), 50_000);
    println!("50000 notes are {} bytes in the export", lines.len());
    run.close().await;
}

/// Neither an older file nor a repeated import undoes what `target` knows.
#[tokio::test]
async fn an_older_export_undoes_nothing() {
    for path in PATHS {
        let (run, mut processes) = Rollback::after_backup(&[2, 3, 5], path).await;
        let target = run.target.pool();
        let [old, new] = &mut processes;
        old.deliver(MEMBER, 4, run.sent(4), path).await.unwrap();
        let older = run.export(&run.cut).await;
        new.deliver(MEMBER, 1, run.sent(1), path).await.unwrap();
        let newer = run.export(&run.cut).await;

        assert_eq!(run.import(&newer).await.moved, 3, "{path:?}");
        assert_eq!(ladder(target).await, [1, 2, 3]);
        let stale = run.import(&older).await;
        assert_eq!((stale.moved, stale.exit), (0, 3), "{path:?}: {stale:?}");
        assert_eq!(ladder(target).await, [1, 2, 3]);

        // The late message reaches only the bot on the restored database.
        let mut bot = Process::start(target, "restored").await;
        bot.deliver(MEMBER, 0, run.sent(0), path).await.unwrap();
        assert_eq!(ladder(target).await, [0, 1, 2]);
        assert_eq!(run.import(&newer).await.moved, 0);
        assert_eq!(ladder(target).await, [0, 1, 2]);
        run.close().await;
    }
}

/// Two messages in the same millisecond count as one, whichever comes first.
#[tokio::test]
async fn messages_of_the_same_millisecond_count_once_through_a_rollback() {
    for (path, [first, second]) in [(Path::Funnel, [2, 9]), (Path::Full, [9, 2])] {
        let (run, mut processes) = Rollback::after_backup(&[4], path).await;
        let live = run.live.pool();
        let [old, new] = &mut processes;
        let same = run.sent(2);
        old.deliver(MEMBER, first, same, path).await.unwrap();
        new.deliver(MEMBER, second, same, path).await.unwrap();
        assert_eq!(ladder(live).await, [first as i32, 4], "{path:?}");
        let marks = marked(live).await.len();
        old.deliver(MEMBER, second, same, path).await.unwrap();
        assert_eq!(marked(live).await.len(), marks, "nothing moved");
        // One millisecond later is another message.
        let next = same + Duration::milliseconds(1);
        new.deliver(MEMBER, 3, next, path).await.unwrap();
        assert_eq!(ladder(live).await, [first as i32, 3, 4], "{path:?}");

        let file = run.export(&run.cut).await;
        for moved in [1, 0] {
            assert_eq!(run.import(&file).await.moved, moved);
            assert_eq!(rows(live).await, rows(run.target.pool()).await);
        }
        run.close().await;
    }
}

/// A milestone as the message backfill writes it.
fn backfilled(rung: &str, message: u64, sent: OffsetDateTime) -> FunnelWrite {
    FunnelWrite {
        member_id: Some(MEMBER.to_string()),
        guild_id: GUILD.into(),
        event_type: rung.into(),
        occurred_at: iso(sent),
        source: format!("channel:{message}"),
        metadata: Some(r#"{"backfill":"message_scan"}"#.into()),
    }
}

/// The backfills move rows in the same way, and now mark them too. They are also
/// the only ones that move a first voice visit.
#[tokio::test]
async fn a_backfilled_message_or_visit_survives_a_rollback() {
    let (mut run, _) = Rollback::after_backup(&[2, 3, 4], Path::Funnel).await;
    let live = CutoverDb::from_pool(run.live.pool().clone());
    let visit = |message| backfilled("first_voice_session", message, run.sent(message));
    record_earliest(&live, &visit(9)).await.unwrap();
    let earlier = visit(8);
    run.back_up().await;
    record_earliest(&live, &earlier).await.unwrap();
    for (rung, message) in RUNGS.into_iter().zip([1, 2, 3]) {
        let write = backfilled(rung, message, run.sent(message));
        record_earliest(&live, &write).await.unwrap();
    }
    assert_eq!(ladder(run.live.pool()).await, [1, 2, 3]);
    let visits = "SELECT source, to_jsonb(members) - 'last_active_at' FROM events
         JOIN members USING (guild_id, member_id)
         WHERE event_type = 'first_voice_session' AND first_voice_at = occurred_at";
    let file = run.export(&run.cut).await;
    for moved in [4, 0] {
        assert_eq!(run.import(&file).await.moved, moved);
        assert_eq!(rows(run.live.pool()).await, rows(run.target.pool()).await);
        let [live, target]: [(String, Value); 2] = [
            sqlx::query_as(visits)
                .fetch_one(run.live.pool())
                .await
                .unwrap(),
            sqlx::query_as(visits)
                .fetch_one(run.target.pool())
                .await
                .unwrap(),
        ];
        assert_eq!(live.0, "channel:8");
        assert_eq!(live, target);
    }
    run.close().await;
}

/// Newest first, one message at a time: every one of them changes the ladder.
#[tokio::test]
async fn messages_in_reverse_order_all_count() {
    for path in PATHS {
        let run = Rollback::new().await;
        let mut processes = run.processes().await;
        let steps: [(u64, &[i32], usize); 4] = [
            (4, &[4], 0),
            (3, &[3, 4], 1),
            (2, &[2, 3, 4], 3),
            (1, &[1, 2, 3], 6),
        ];
        for (message, expected, moves) in steps {
            let to = &mut processes[(message % 2) as usize];
            to.deliver(MEMBER, message, run.sent(message), path)
                .await
                .unwrap();
            assert_eq!(ladder(run.live.pool()).await, expected, "{path:?}");
            assert_eq!(marked(run.live.pool()).await.len(), moves, "{path:?}");
        }
        run.close().await;
    }
}

/// The backfill runs next to the bot. It must take a member and the journal
/// watermark in the same order as a gateway commit, or both wait forever.
#[tokio::test]
async fn the_backfill_and_the_gateway_can_handle_one_member_at_once() {
    for path in PATHS {
        let (run, [mut old, _]) = Rollback::after_backup(&[2], path).await;
        let live = run.live.pool();
        // Hold the gateway between the member and the watermark.
        sqlx::raw_sql(
            "CREATE FUNCTION pause() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(0.5); RETURN NEW; END $$;
             CREATE TRIGGER pause BEFORE INSERT ON rollback_journal FOR EACH ROW
             WHEN (NEW.op = 'insert') EXECUTE FUNCTION pause();",
        )
        .execute(live)
        .await
        .unwrap();
        let join = FunnelEvent {
            guild_id: GUILD.parse().unwrap(),
            member_id: Some(MEMBER),
            event_type: EventType::MemberJoin,
            occurred_at: iso(run.sent(0)),
            source: "test".into(),
            metadata: None,
            dedupe_token: None,
        };
        old.handlers.store().record(join);
        let db = CutoverDb::from_pool(run.second.clone());
        let earlier = backfilled("first_message", 1, run.sent(1));
        let backfill = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            record_earliest(&db, &earlier).await
        };
        let (gateway, backfill) = tokio::join!(old.commit(path), backfill);
        gateway.unwrap();
        backfill.unwrap_or_else(|error| panic!("{path:?}: {error}"));
        assert_eq!(ladder(live).await, [1], "{path:?}");
        assert_eq!(marked(live).await.len(), 1, "{path:?}");
        let joins: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM rollback_journal JOIN events ON events.id::text = row_identity
             WHERE event_type = 'member_join'",
        )
        .fetch_one(live)
        .await
        .unwrap();
        assert_eq!(joins, 1, "{path:?}");
        run.close().await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Removal {
    OptOut,
    Erasure,
}

async fn remove(db: &TestDatabase, removal: Removal) {
    remove_member(db, removal, MEMBER).await;
}

async fn remove_member(db: &TestDatabase, removal: Removal, member: u64) {
    let member = member.to_string();
    match removal {
        Removal::OptOut => {
            let db = CutoverDb::from_pool(db.pool().clone());
            opt_out_member(&db, GUILD, &member, "test").await.unwrap();
        }
        Removal::Erasure => {
            let mode = ErasureMode::Execute { actor: "test" };
            erase_member(db.pool(), GUILD, &member, mode).await.unwrap();
        }
    }
}

/// Lines of the export that hold this member's milestones or member row.
fn member_lines(lines: &str) -> usize {
    let member = MEMBER.to_string();
    let of_member = |line: &&str| {
        let line: Value = serde_json::from_str(line).unwrap();
        ["events", "members"].contains(&line["table"].as_str().unwrap())
            && line["row"]["member_id"] == member
    };
    lines.lines().filter(of_member).count()
}

/// The row ids of the events in an export.
fn exported_events(lines: &str) -> BTreeSet<i64> {
    let lines = lines
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    lines
        .filter(|line| line["table"] == "events")
        .map(|line| line["row"]["id"].as_i64().unwrap())
        .collect()
}

/// An older build, or its backfill, moves a row and tells nobody. The backup
/// file shows it all the same.
#[tokio::test]
async fn a_move_without_an_entry_is_found_in_the_backup_file() {
    let (run, _) = Rollback::after_backup(&[1, 2, 4], Path::Funnel).await;
    let live = run.live.pool();
    let third = "UPDATE events SET occurred_at = $1::timestamptz, source = 'channel:3'
         WHERE event_type = 'third_message'";
    let member = "UPDATE members SET third_message_at = $1::timestamptz";
    for sql in [third, member] {
        let sent = iso(run.sent(3));
        sqlx::query(sql).bind(sent).execute(live).await.unwrap();
    }
    assert!(exported_events(&run.export(&run.cut).await).is_empty());
    let file = run.export_for_rollback().await;
    for moved in [1, 0] {
        assert_eq!(run.import(&file).await.moved, moved);
        assert_eq!(rows(run.target.pool()).await, rows(live).await);
        let [on_live, on_target] = [live, run.target.pool()].map(member_rows);
        let (on_live, on_target) = tokio::join!(on_live, on_target);
        assert_eq!(on_target, on_live);
    }
    run.close().await;
}

/// The marker outlives an opt-out or an erasure, but says nothing of the member.
#[tokio::test]
async fn a_removed_member_leaves_only_a_row_id() {
    for path in PATHS {
        for removal in [Removal::OptOut, Removal::Erasure] {
            let case = format!("{path:?} {removal:?}");
            let (run, mut processes) = Rollback::after_backup(&[1, 2, 4], path).await;
            let live = run.live.pool();
            processes[0]
                .deliver(MEMBER, 3, run.sent(3), path)
                .await
                .unwrap();
            assert_eq!(member_lines(&run.export(&run.cut).await), 2, "{case}");
            remove(&run.live, removal).await;
            assert_eq!(marked(live).await.len(), 1, "{case}");
            let journal: Vec<String> =
                sqlx::query_scalar("SELECT to_jsonb(entry)::text FROM rollback_journal AS entry")
                    .fetch_all(live)
                    .await
                    .unwrap();
            let about =
                |entry: &String| entry.contains(&MEMBER.to_string()) || entry.contains("channel");
            assert!(!journal.iter().any(about), "{case}: {journal:?}");

            // Nothing of the member crosses. The backup still has the old rows, and
            // the import removes them.
            let file = run.export(&run.cut).await;
            assert_eq!(member_lines(&file), 0, "{case}");
            for _ in 0..2 {
                assert_eq!(run.import(&file).await.moved, 0, "{case}");
                assert!(ladder(run.target.pool()).await.is_empty(), "{case}");
            }
            run.close().await;
        }
    }
}

/// How many rows of each table name the member.
async fn rows_about_member(pool: &PgPool, member: u64) -> BTreeMap<String, i64> {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'")
            .fetch_all(pool)
            .await
            .unwrap();
    // One statement for all tables, because one for each of them takes much longer.
    let selects = tables.iter().map(|table| {
        format!(
            "SELECT '{table}', count(*) FROM \"{table}\" AS t
             WHERE strpos(to_jsonb(t)::text, $1) > 0 HAVING count(*) > 0"
        )
    });
    let sql = selects.collect::<Vec<_>>().join(" UNION ALL ");
    let found: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(member.to_string())
        .fetch_all(pool)
        .await
        .unwrap();
    found.into_iter().collect()
}

/// The backup still has a member who was erased or opted out after it. An export from
/// before that also has a member whom the backup does not know, and a message of each
/// that waits for its milestone. Once the last export is there, none of it stays or
/// comes back, in any order.
#[tokio::test]
async fn a_removed_member_stays_out_in_any_order_of_files() {
    let newcomer = MEMBER + 10;
    let orders = [
        ["last", "last", "stale", "stale"],
        ["stale", "stale", "last", "stale"],
    ];
    for path in PATHS {
        for (removal, order) in [Removal::OptOut, Removal::Erasure]
            .into_iter()
            .flat_map(|removal| orders.map(|order| (removal, order)))
        {
            let (run, [mut old, _]) = Rollback::after_backup(&[1, 2, 4], path).await;
            let (live, target) = (run.live.pool(), run.target.pool());
            refuse_entries(live, "RAISE 'no entry'").await;
            old.deliver(MEMBER, 3, run.sent(3), path).await.unwrap();
            for message in [1, 2, 4, 3] {
                let sent = run.sent(message);
                old.deliver(newcomer, message, sent, path).await.unwrap();
            }
            // From the cut on, so that the opt-out crosses too.
            let backup = run.backup.to_str().unwrap();
            let args = ["--since", &run.cut, "--backup", backup];
            let stale = run.export_with(&args).await;
            for member in [MEMBER, newcomer] {
                remove_member(&run.live, removal, member).await;
            }
            let last = run.export_with(&args).await;
            // An erasure never removes the opt-out itself or its receipt.
            let choice = match removal {
                Removal::OptOut => vec!["privacy_opt_out_audit", "privacy_opt_outs"],
                Removal::Erasure => Vec::new(),
            };
            let nothing_else = BTreeMap::from_iter(choice.into_iter().map(|t| (t.to_owned(), 1)));

            let mut known = false;
            for (step, name) in order.into_iter().enumerate() {
                let case = format!("{path:?} {removal:?} {order:?}, step {}", step + 1);
                known |= name == "last";
                let file = if name == "last" { &last } else { &stale };
                let result = run.import(file).await;
                let waiting = noted(target).await.len();
                if !known {
                    // Nothing shows the removal yet.
                    assert_eq!((result.exit, waiting), (0, 2), "{case}");
                    continue;
                }
                assert_eq!(result.exit == 3, name == "stale", "{case}");
                assert_eq!(waiting, 0, "{case}");
                for member in [MEMBER, newcomer] {
                    let left = rows_about_member(target, member).await;
                    assert_eq!(left, nothing_else, "{case}, {member}");
                }
            }
            let restored = Process::start(target, "restored").await;
            assert_eq!(restored.store.settle_late_messages().await.unwrap(), 0);
            assert!(ladders(target).await.is_empty(), "{path:?} {removal:?}");
            run.close().await;
        }
    }
}

/// A member who left the data and came back has new rows under the old keys. They must
/// not be taken for moved ones or stay next to the old ones, and a new message that
/// waits comes along. An erasure in the restored database is newer than all of them.
#[tokio::test]
async fn only_the_new_rows_of_a_returned_member_are_restored() {
    for path in PATHS {
        for erased_there in [false, true] {
            let case = format!("{path:?}, erased in the restored database: {erased_there}");
            let (run, mut processes) = Rollback::after_backup(&[5, 6, 7], path).await;
            let (live, target) = (run.live.pool(), run.target.pool());
            remove(&run.live, Removal::OptOut).await;
            let db = CutoverDb::from_pool(live.clone());
            opt_back_in(&db, GUILD, &MEMBER.to_string()).await.unwrap();
            for process in &mut processes {
                process.restart().await;
            }
            // Earlier times than the old rows, so that only the identity tells.
            for (n, message) in [1, 2, 4, 3].into_iter().enumerate() {
                if message == 3 {
                    refuse_entries(live, "RAISE 'no entry'").await;
                }
                let to = &mut processes[n % 2];
                to.deliver(MEMBER, message, run.sent(message), path)
                    .await
                    .unwrap();
            }
            assert_eq!(ladder(live).await, [1, 2, 4], "{case}");
            assert_eq!(noted(live).await.len(), 1, "{case}");
            if erased_there {
                remove(&run.target, Removal::Erasure).await;
            }
            let file = run.export(&run.cut).await;
            for _ in 0..2 {
                let imported = run.import(&file).await;
                assert_eq!(imported.moved, 0, "{case}");
                if erased_there {
                    // Three events that nobody has to look at.
                    let events = imported.tables["events"];
                    assert_eq!((imported.exit, events), (0, [0, 0, 3, 0]), "{case}");
                    assert!(rows(target).await.is_empty(), "{case}");
                    assert!(member_rows(target).await.is_empty(), "{case}");
                    assert!(noted(target).await.is_empty(), "{case}");
                } else {
                    assert_eq!(rows(target).await, rows(live).await, "{case}");
                    assert_eq!(member_rows(target).await, member_rows(live).await, "{case}");
                    assert_eq!(noted(target).await, noted(live).await, "{case}");
                }
            }
            if !erased_there {
                let restored = Process::start(target, "restored").await;
                assert_eq!(restored.store.settle_late_messages().await.unwrap(), 0);
                assert_eq!(ladder(target).await, [1, 2, 3], "{case}");
            }
            run.close().await;
        }
    }
}

/// XP for a message. Its row has the time of the message and no other.
async fn award(pool: &PgPool, sent: OffsetDateTime) {
    sqlx::query(
        "INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at)
         VALUES ($1, $2, 'message', 5, $3::timestamptz)",
    )
    .bind(GUILD)
    .bind(MEMBER.to_string())
    .bind(iso(sent))
    .execute(pool)
    .await
    .unwrap();
}

/// A member is removed and comes back after `T_f`, and both are in the backup.
/// Discord sends the new messages late, so they are older than the removal. The
/// file that the export compares with has them already.
#[tokio::test]
async fn late_messages_after_a_removal_and_before_the_backup_are_kept() {
    for path in PATHS {
        for removal in [Removal::OptOut, Removal::Erasure] {
            let case = format!("{path:?} {removal:?}");
            let mut run = Rollback::new().await;
            let mut processes = run.processes().await;
            processes[0]
                .deliver(MEMBER, 1, run.sent(1), path)
                .await
                .unwrap();
            let cut = iso(OffsetDateTime::now_utc());
            remove(&run.live, removal).await;
            if let Removal::OptOut = removal {
                let db = CutoverDb::from_pool(run.live.pool().clone());
                opt_back_in(&db, GUILD, &MEMBER.to_string()).await.unwrap();
            }
            for (n, message) in [6, 5, 7].into_iter().enumerate() {
                let process = &mut processes[n % 2];
                process.restart().await;
                let sent = run.sent(message);
                process.deliver(MEMBER, message, sent, path).await.unwrap();
                award(run.live.pool(), sent).await;
            }
            run.back_up_what_is_stored().await;
            let backup = run.backup.to_str().unwrap();
            let file = run
                .export_with(&["--since", &cut, "--backup", backup])
                .await;
            for import in 1..=2 {
                let exit = run.import(&file).await.exit;
                let target = run.target.pool();
                assert_eq!((ladder(target).await, exit), (vec![5, 6, 7], 0), "{case}");
                let there = rows_about_member(target, MEMBER).await;
                let live = rows_about_member(run.live.pool(), MEMBER).await;
                assert_eq!(there, live, "{case}, import {import}");
            }
            run.close().await;
        }
    }
}

/// After the last import, the bot on the restored database gets a message from before
/// the removal, then two new ones, and one more that has to wait. The same file again
/// deletes none of them.
#[tokio::test]
async fn messages_after_the_last_import_survive_the_same_file() {
    for path in PATHS {
        for removal in [Removal::OptOut, Removal::Erasure] {
            let case = format!("{path:?} {removal:?}");
            let (run, _) = Rollback::after_backup(&[1, 2, 4], path).await;
            let target = run.target.pool();
            remove(&run.live, removal).await;
            if let Removal::OptOut = removal {
                let db = CutoverDb::from_pool(run.live.pool().clone());
                opt_back_in(&db, GUILD, &MEMBER.to_string()).await.unwrap();
            }
            let file = run.export_for_rollback().await;
            run.import(&file).await;
            assert!(ladder(target).await.is_empty(), "{case}");

            let mut restored = Process::start(target, "restored").await;
            for message in [5, 8, 9] {
                let sent = run.sent(message);
                restored.deliver(MEMBER, message, sent, path).await.unwrap();
                award(target, sent).await;
            }
            refuse_entries(target, "RAISE 'no entry'").await;
            let sent = run.sent(7);
            restored.deliver(MEMBER, 7, sent, path).await.unwrap();
            accept_entries(target).await;
            let before = rows_about_member(target, MEMBER).await;
            assert_eq!(noted(target).await.len(), 1, "{case}");

            run.import(&file).await;
            assert_eq!(ladder(target).await, [5, 8, 9], "{case}");
            let after = rows_about_member(target, MEMBER).await;
            assert_eq!(after, before, "{case}");
            assert_eq!(restored.store.settle_late_messages().await.unwrap(), 0);
            assert_eq!(ladder(target).await, [5, 7, 8], "{case}");
            run.close().await;
        }
    }
}
