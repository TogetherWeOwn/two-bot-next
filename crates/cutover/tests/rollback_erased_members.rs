//! A rollback must not bring back a member who was erased or opted out after the
//! backup, not even with an export from before that. A member who came back keeps
//! what was stored since, also what the bot stores after the rollback, and the opt-in.

#[path = "support/hide_revision.rs"]
mod hide_revision;
use hide_revision::take_revision;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::{Command, Output};

use two_bot_core::backup::dump::{dump, restore};
use two_bot_core::member_moderation::ERASED_UNBAN_REASON;
use two_bot_cutover::db::CutoverDb;
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::restored::{repeat_after_restore, Repeated};
use two_bot_cutover::privacy::{
    is_opted_out, opt_back_in, opt_out_member, opt_out_member_with_cooldown, OptOutOutcome,
};
use two_bot_cutover::retention::{
    fulfill_user_deletion, request_user_deletion, run_retention, RetentionMode,
};
use two_bot_cutover::rollback_import::{apply_import, parse_import, ApplyOutcome};
use two_bot_cutover::{record_event, FunnelWrite};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
/// In the backup, then writes and is erased.
const ANN: &str = "200000000000000001";
/// Not in the backup. Wrote before it, and that was stored after it.
const BEN: &str = "200000000000000002";
/// Not in the backup. Was in voice before it, and that was stored after it.
const CAT: &str = "200000000000000003";
/// In the backup, writes and stays.
const DAN: &str = "200000000000000004";
const MESSAGES: [&str; 3] = ["first_message", "second_message", "third_message"];

async fn database() -> TestDatabase {
    let base_url = std::env::var("TWO_TEST_DATABASE_URL").expect("TWO_TEST_DATABASE_URL");
    let db = TestDatabase::create(&base_url, &sqlx::migrate!("./migrations"))
        .await
        .unwrap();
    // Production runs both migration chains, and one role owns everything.
    two_bot_store::migrate(db.pool()).await.unwrap();
    sqlx::raw_sql("ALTER SCHEMA public OWNER TO CURRENT_USER")
        .execute(db.pool())
        .await
        .unwrap();
    db
}

/// The live database and the one that the backup goes to.
struct Rollback {
    live: TestDatabase,
    target: TestDatabase,
    backup: PathBuf,
    cut: String,
}

impl Rollback {
    async fn new() -> Self {
        let (live, target) = tokio::join!(database(), database());
        let name = format!("{}.ndjson.gz", live.name());
        Self {
            live,
            target,
            backup: std::env::temp_dir().join(name),
            cut: String::new(),
        }
    }

    async fn store(&self, member: &str, event_type: &str, seconds: i32) {
        store(&self.live, member, event_type, seconds).await;
    }

    async fn messages(&self, member: &str, seconds: i32) {
        for (n, event) in MESSAGES.into_iter().enumerate() {
            self.store(member, event, seconds + n as i32).await;
        }
    }

    async fn ticket(&self, id: &str, opener: &str, claimed_by: Option<&str>) {
        ticket(&self.live, id, opener, claimed_by).await;
    }

    async fn back_up(&mut self) {
        dump(self.live.pool(), &self.backup).await.unwrap();
        self.restore().await;
        self.cut = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
            .fetch_one(self.live.pool())
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    async fn restore(&self) {
        restore(self.target.pool(), &self.backup).await.unwrap();
    }

    /// As in the order of a rollback, with the backup file.
    async fn export(&self) -> String {
        let backup = self.backup.to_str().unwrap();
        self.export_with(&["--backup", backup]).await
    }

    async fn export_with(&self, more: &[&str]) -> String {
        let path = self.backup.with_extension("export");
        let mut args = vec!["--since", &self.cut, "--export", path.to_str().unwrap()];
        args.extend(more);
        let output = program(&self.live, &args).await;
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{said}");
        let file = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        file
    }

    async fn import(&self, file: &str) -> ApplyOutcome {
        apply_import(self.target.pool(), &parse_import(file).unwrap())
            .await
            .unwrap()
    }

    /// The same with the program.
    async fn program_import(&self, file: &str) -> Output {
        let path = self.backup.with_extension("import");
        std::fs::write(&path, file).unwrap();
        let args = ["import", "--apply", "--allow-live-target", "--file"];
        let args = [&args[..], &[path.to_str().unwrap()]].concat();
        let output = program(&self.target, &args).await;
        std::fs::remove_file(&path).unwrap();
        output
    }

    /// Another one in the same state, so that several cases can share one setup.
    async fn copy(&mut self) -> Self {
        let live = self.live.copy().await.unwrap();
        let target = self.target.copy().await.unwrap();
        let backup = std::env::temp_dir().join(format!("{}.ndjson.gz", live.name()));
        std::fs::copy(&self.backup, &backup).unwrap();
        Self {
            live,
            target,
            backup,
            cut: self.cut.clone(),
        }
    }

    /// Go on with a copy of `restored`, which nothing was imported into.
    async fn start_again(&mut self, restored: &mut TestDatabase) {
        let used = std::mem::replace(&mut self.target, restored.copy().await.unwrap());
        used.close().await.unwrap();
    }

    async fn close(self) {
        std::fs::remove_file(&self.backup).unwrap();
        self.live.close().await.unwrap();
        self.target.close().await.unwrap();
    }
}

/// Run `rollback-delta` on this database.
async fn program(db: &TestDatabase, args: &[&str]) -> Output {
    let base_url = std::env::var("TWO_TEST_DATABASE_URL").unwrap();
    let (server, _) = base_url.rsplit_once('/').unwrap();
    let mut program = Command::new(env!("CARGO_BIN_EXE_rollback-delta"));
    program
        .env_clear()
        .env("TWO_DATABASE_URL", format!("{server}/{}", db.name()))
        .env("TWO_DATABASE_TLS", "local-only")
        .args(args);
    // This process may still have to roll back a refused import.
    let output = tokio::task::spawn_blocking(move || program.output());
    output.await.unwrap().unwrap()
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

/// Something that happened `seconds` from now.
async fn store(db: &TestDatabase, member: &str, event_type: &str, seconds: i32) {
    let occurred_at = sqlx::query_scalar(
        "SELECT to_char((now() + make_interval(secs => $1)) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')",
    )
    .bind(seconds)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let event = FunnelWrite {
        member_id: Some(member.into()),
        guild_id: GUILD.into(),
        event_type: event_type.into(),
        occurred_at,
        source: "test".into(),
        metadata: None,
    };
    let funnel = CutoverDb::from_pool(db.pool().clone());
    assert!(
        record_event(&funnel, &event).await.unwrap().0,
        "{event_type}"
    );
}

/// A closed ticket with its transcript.
async fn ticket(db: &TestDatabase, id: &str, opener: &str, claimed_by: Option<&str>) {
    sqlx::query(
        "WITH ticket AS (
             INSERT INTO tickets (id, guild_id, opener_id, claimed_by, status, created_at, closed_at)
             SELECT $1, $2, $3, $4, 'closed', at, at FROM to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS at
             RETURNING *)
         INSERT INTO ticket_transcripts (ticket_id, guild_id, channel_id, opener_id, claimed_by, content, message_count, created_at, purge_after)
         SELECT id, guild_id, '1', opener_id, claimed_by, 'text', 1, created_at, '2099-01-01T00:00:00.000Z' FROM ticket",
    )
    .bind(id)
    .bind(GUILD)
    .bind(opener)
    .bind(claimed_by)
    .execute(db.pool())
    .await
    .unwrap();
}

async fn erase(db: &TestDatabase, member: &str) {
    let mode = ErasureMode::Execute { actor: "test" };
    erase_member(db.pool(), GUILD, member, mode).await.unwrap();
}

async fn all_tables(db: &TestDatabase) -> Vec<String> {
    sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'")
        .fetch_all(db.pool())
        .await
        .unwrap()
}

/// The rows of each table that contain `text`, without the column `left_out`. One statement
/// reads all tables, because one for each of them takes much longer.
async fn rows_with(
    db: &TestDatabase,
    tables: impl IntoIterator<Item = &String>,
    text: &str,
    left_out: &str,
) -> BTreeMap<String, Vec<String>> {
    let mut found = BTreeMap::new();
    let mut selects = Vec::new();
    for table in tables {
        found.insert(table.clone(), Vec::new());
        selects.push(format!(
            "SELECT '{table}', (to_jsonb(t) - $2)::text FROM \"{table}\" AS t
             WHERE $1 = '' OR strpos(to_jsonb(t)::text, $1) > 0"
        ));
    }
    let sql = format!("{} ORDER BY 1, 2", selects.join(" UNION ALL "));
    let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(text)
        .bind(left_out)
        .fetch_all(db.pool())
        .await
        .unwrap();
    for (table, row) in rows {
        found.get_mut(&table).unwrap().push(row);
    }
    found
}

/// Every row that names the member, by table. The last activity of a member row
/// that is already there is never imported, so it is left out.
async fn about(db: &TestDatabase, member: &str) -> BTreeMap<String, Vec<String>> {
    let mut found = rows_with(db, &all_tables(db).await, member, "last_active_at").await;
    found.retain(|_, rows| !rows.is_empty());
    found
}

fn counts(rows: &BTreeMap<String, Vec<String>>) -> BTreeMap<&str, usize> {
    rows.iter()
        .map(|(table, rows)| (table.as_str(), rows.len()))
        .collect()
}

/// `stale` is from before the removals and `last` from after them. `restore` puts
/// the backup in the same database again.
const ORDERS: [&[&str]; 5] = [
    &["last", "last"],
    &["last", "stale", "stale"],
    &["stale", "last", "last"],
    &["stale", "stale", "last", "stale"],
    &["last", "restore", "last", "stale"],
];

#[tokio::test]
async fn an_erased_member_stays_erased_in_any_order_of_files() {
    let mut problems = Vec::new();
    let mut run = Rollback::new().await;
    run.store(DAN, "member_join", -3000).await;
    // The restored database has this older erasure. The later one must replace it.
    erase(&run.live, ANN).await;
    run.ticket("801", ANN, None).await;
    run.back_up().await;
    run.messages(ANN, -40).await;
    run.messages(BEN, -900).await;
    run.store(CAT, "first_voice_session", -600).await;
    run.messages(DAN, -30).await;
    run.ticket("802", BEN, None).await;
    run.ticket("803", DAN, Some(ANN)).await;
    run.ticket("804", DAN, None).await;
    let stale = run.export().await;
    for member in [ANN, BEN, CAT] {
        erase(&run.live, member).await;
        assert_eq!(about(&run.live, member).await, BTreeMap::new());
    }
    let last = run.export().await;
    let mut restored = run.target.copy().await.unwrap();
    for order in ORDERS {
        run.start_again(&mut restored).await;

        // Nothing in the restored database shows an erasure until `last` comes.
        let mut known = false;
        for (n, step) in order.iter().enumerate() {
            let case = format!("{order:?}, step {}", n + 1);
            let outcome = match *step {
                "restore" => {
                    run.restore().await;
                    continue;
                }
                "last" => {
                    known = true;
                    run.import(&last).await
                }
                _ => run.import(&stale).await,
            };
            for (name, member) in [("Ann", ANN), ("Ben", BEN), ("Cat", CAT)] {
                let rows = about(&run.target, member).await;
                if known && !rows.is_empty() {
                    problems.push(format!("{case}: {name} is back: {:?}", counts(&rows)));
                }
                assert!(known || !rows.is_empty(), "{case}: {name}");
            }
            let dan = about(&run.target, DAN).await;
            let expected = about(&run.live, DAN).await;
            if known && dan != expected {
                problems.push(format!(
                    "{case}: Dan {:?}, not {:?}",
                    counts(&dan),
                    counts(&expected)
                ));
            }
            // A file that would bring somebody back is reported, and not only once.
            if known && *step == "stale" && outcome.left_out == 0 {
                problems.push(format!("{case}: nothing was reported"));
            }
        }
    }
    restored.close().await.unwrap();
    run.close().await;
    assert!(problems.is_empty(), "{problems:#?}");
}

/// An opt-out deletes less than an erasure: tickets stay, and so does the opt-out.
#[tokio::test]
async fn an_opted_out_member_stays_out_in_any_order_of_files() {
    let mut problems = Vec::new();
    let mut run = Rollback::new().await;
    for member in [ANN, CAT, DAN] {
        run.store(member, "member_join", -3000).await;
    }
    run.back_up().await;
    for member in [ANN, CAT, DAN] {
        run.messages(member, -40).await;
    }
    run.messages(BEN, -900).await;
    run.ticket("801", ANN, None).await;
    let stale = run.export().await;
    let live = CutoverDb::from_pool(run.live.pool().clone());
    for member in [ANN, BEN, CAT] {
        opt_out_member(&live, GUILD, member, "test").await.unwrap();
    }
    assert!(opt_back_in(&live, GUILD, CAT).await.unwrap());
    run.store(CAT, "first_message", -10).await;
    let last = run.export().await;
    let mut restored = run.target.copy().await.unwrap();
    for order in ORDERS {
        run.start_again(&mut restored).await;

        let mut known = false;
        for (n, step) in order.iter().enumerate() {
            match *step {
                "restore" => run.restore().await,
                "last" => drop(run.import(&last).await),
                _ => drop(run.import(&stale).await),
            }
            // Unlike an erasure, an opt-out does not outlast a restore.
            known = *step == "last" || known && *step != "restore";
            for (name, member) in [("Ann", ANN), ("Ben", BEN), ("Cat", CAT), ("Dan", DAN)] {
                let rows = about(&run.target, member).await;
                let expected = about(&run.live, member).await;
                if known && rows != expected {
                    problems.push(format!(
                        "{order:?}, step {}: {name} {:?}, not {:?}",
                        n + 1,
                        counts(&rows),
                        counts(&expected)
                    ));
                }
            }
        }
    }
    restored.close().await.unwrap();
    run.close().await;
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Erased, back with three new messages, and all of that once more, with a file from
/// each of the three times. The backup has one message, and it must not stay the
/// first one next to the new second and third. The restored database always has what
/// the newest file so far shows.
#[tokio::test]
async fn a_member_who_came_back_has_only_the_new_rows() {
    let mut problems = Vec::new();
    let mut run = Rollback::new().await;
    run.store(ANN, "member_join", -3000).await;
    run.store(ANN, "first_message", -2900).await;
    run.back_up().await;
    let (mut files, mut states) = (Vec::new(), Vec::new());
    for round in 0..3 {
        if round > 0 {
            erase(&run.live, ANN).await;
            run.store(ANN, "member_join", -60 + round).await;
            run.messages(ANN, -50 + round).await;
        }
        // Late: from before the erasure, but it arrived after it.
        run.store(ANN, "first_voice_session", -100 + round).await;
        files.push(run.export().await);
        states.push(about(&run.live, ANN).await);
    }
    let mut restored = run.target.copy().await.unwrap();
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        run.start_again(&mut restored).await;
        let mut newest = 0;
        for (n, &file) in order.iter().chain(&[2, 2]).enumerate() {
            newest = newest.max(file);
            run.import(&files[file]).await;
            let rows = about(&run.target, ANN).await;
            if rows != states[newest] {
                problems.push(format!(
                    "{order:?}, import {}: {rows:#?}, not {:#?}",
                    n + 1,
                    states[newest]
                ));
            }
        }
    }
    restored.close().await.unwrap();
    run.close().await;
    assert!(
        problems.is_empty(),
        "{} of 30: {problems:#?}",
        problems.len()
    );
}

/// The backup has the erasure and what the member stored since, also a row whose
/// write began before the erasure and waited for it. Later rows still cross,
/// although the erasure is older than the cut.
#[tokio::test]
async fn a_member_who_came_back_before_the_backup_is_restored() {
    let mut run = Rollback::new().await;
    run.store(ANN, "first_message", -3000).await;
    erase(&run.live, ANN).await;
    run.store(ANN, "member_join", -60).await;
    sqlx::query("UPDATE events SET recorded_at = recorded_at - interval '5 s'")
        .execute(run.live.pool())
        .await
        .unwrap();
    run.back_up().await;
    run.messages(ANN, -40).await;
    let file = run.export().await;
    for _ in 0..2 {
        // The last activity of the stored member row is all that differs.
        let outcome = run.import(&file).await;
        assert_eq!(outcome.divergent, 1, "{:?}", outcome.divergent_keys);
        assert_eq!(about(&run.target, ANN).await, about(&run.live, ANN).await);
    }
    run.close().await;
}

/// An erasure in the restored database itself, long after the rollback. No file
/// of the rollback can undo it.
#[tokio::test]
async fn an_erasure_after_the_rollback_stays() {
    let mut run = Rollback::new().await;
    run.back_up().await;
    run.messages(ANN, -40).await;
    run.messages(DAN, -40).await;
    let file = run.export().await;
    run.import(&file).await;
    erase(&run.target, ANN).await;
    let outcome = run.import(&file).await;
    assert_eq!(about(&run.target, ANN).await, BTreeMap::new());
    assert_eq!(about(&run.target, DAN).await, about(&run.live, DAN).await);
    let keys = outcome.divergent_keys;
    assert_eq!((outcome.left_out, outcome.divergent), (4, 0), "{keys:?}");
    run.close().await;
}

/// Ann opts out on the restored database and in again. The file is from before that.
#[tokio::test]
async fn the_program_counts_left_out_rows_without_naming_the_member() {
    let mut run = Rollback::new().await;
    run.back_up().await;
    for member in [ANN, DAN] {
        run.messages(member, -40).await;
        award(&run.live, member, 0).await;
    }
    let file = run.export().await;
    opt_out(&run.target, GUILD, ANN).await;
    opt_in(&run.target, ANN).await;
    for (events, all) in [
        (
            "inserted 3 already present 0",
            "applied 6 of 12 rows (0 already present",
        ),
        (
            "inserted 0 already present 3",
            "applied 0 of 12 rows (6 already present",
        ),
    ] {
        let output = run.program_import(&file).await;
        let said = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(0), "{said}");
        let events = format!("table events: {events} left out 3 divergent 0\n");
        let all = format!("{all}, 6 left out, 0 divergent)\n");
        assert!(said.contains(&events) && said.contains(&all), "{said}");
        let plan = String::from_utf8(output.stdout).unwrap();
        assert!(!said.contains(ANN) && !plan.contains(ANN), "{said}{plan}");
    }
    assert_eq!(about(&run.target, DAN).await, about(&run.live, DAN).await);
    run.close().await;
}

/// Dan signed up for a group post of Ann, and that went with the erasure. A file
/// from before it has the signup but not the post, which is older than the cut.
#[tokio::test]
async fn an_old_file_with_a_row_under_an_erased_one_changes_nothing() {
    let mut run = Rollback::new().await;
    let post = format!(
        "INSERT INTO lfg_posts (id, guild_id, channel_id, title, starts_at, status, created_by, created_at)
             VALUES ('post', '{GUILD}', '1', 'raid', now(), 'open', '{ANN}', now());
         INSERT INTO lfg_roles (lfg_id, role_key, label, slots, position) VALUES ('post', 'any', 'Any', 5, 0)"
    );
    let signup = format!(
        "INSERT INTO lfg_signups (lfg_id, user_id, role_key, joined_at) VALUES ('post', '{DAN}', 'any', now())"
    );
    let live = run.live.pool().clone();
    sqlx::raw_sql(sqlx::AssertSqlSafe(post))
        .execute(&live)
        .await
        .unwrap();
    run.back_up().await;
    run.messages(DAN, -40).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(signup))
        .execute(&live)
        .await
        .unwrap();
    let stale = parse_import(&run.export().await).unwrap();
    erase(&run.live, ANN).await;
    run.import(&run.export().await).await;
    let refused = apply_import(run.target.pool(), &stale).await.unwrap_err();
    assert!(refused.to_string().contains("'lfg_signups'"), "{refused}");
    assert_eq!(about(&run.target, ANN).await, BTreeMap::new());
    assert_eq!(about(&run.target, DAN).await, about(&run.live, DAN).await);
    run.close().await;
}

/// The three ways to remove a member. Each leaves its own receipt.
#[derive(Clone, Copy, Debug)]
enum Removal {
    Operator,
    OwnRequest,
    OptOut,
}

const REMOVALS: [Removal; 3] = [Removal::Operator, Removal::OwnRequest, Removal::OptOut];

/// Remove the member, who can come back at once.
async fn remove(db: &TestDatabase, member: &str, removal: Removal) {
    match removal {
        Removal::Operator => erase(db, member).await,
        Removal::OwnRequest => {
            let request = request_user_deletion(db.pool(), GUILD, member)
                .await
                .unwrap();
            fulfill_user_deletion(db.pool(), &request).await.unwrap();
        }
        Removal::OptOut => {
            let db = CutoverDb::from_pool(db.pool().clone());
            opt_out_member(&db, GUILD, member, "test").await.unwrap();
            assert!(opt_back_in(&db, GUILD, member).await.unwrap());
        }
    }
}

/// XP for a message that was sent `seconds` from now. Its row has no other time.
async fn award(db: &TestDatabase, member: &str, seconds: i32) {
    sqlx::query(
        "WITH award AS (
             INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at)
             VALUES ($1, $2, 'message', 5, clock_timestamp() + make_interval(secs => $3))
             RETURNING *)
         INSERT INTO member_levels AS level (guild_id, member_id, xp, message_xp, updated_at)
         SELECT guild_id, member_id, xp, xp, occurred_at FROM award
         ON CONFLICT (guild_id, member_id) DO UPDATE SET xp = level.xp + 5,
             message_xp = level.message_xp + 5,
             updated_at = GREATEST(level.updated_at, EXCLUDED.updated_at)",
    )
    .bind(GUILD)
    .bind(member)
    .bind(seconds)
    .execute(db.pool())
    .await
    .unwrap();
}

/// The bot saves its place in the gateway session with every event.
async fn checkpoint(db: &TestDatabase) {
    sqlx::query(
        "INSERT INTO gateway_sessions VALUES ($1, 0, 'session', 1, 'wss://test', clock_timestamp())
         ON CONFLICT (guild_id, shard_id) DO UPDATE SET updated_at = clock_timestamp()",
    )
    .bind(GUILD)
    .execute(db.pool())
    .await
    .unwrap();
}

/// What the bot stores for a member: a message from before the removal that comes
/// late, with its XP, then new messages with theirs, and a ticket.
async fn bot_runs(db: &TestDatabase, member: &str, ticket_id: &str) {
    for (event, seconds) in [
        ("first_message", -700),
        ("second_message", 0),
        ("third_message", 1),
    ] {
        store(db, member, event, seconds).await;
        award(db, member, seconds).await;
    }
    ticket(db, ticket_id, member, None).await;
    // No backup has this table, and a restore leaves it alone.
    sqlx::query("INSERT INTO member_catchup_members (guild_id, member_id, updated_at) VALUES ($1, $2, clock_timestamp())")
        .bind(GUILD)
        .bind(member)
        .execute(db.pool())
        .await
        .unwrap();
    checkpoint(db).await;
}

/// The whole database, to show that nothing at all has changed.
async fn everything(db: &TestDatabase) -> BTreeMap<String, Vec<String>> {
    rows_with(db, &all_tables(db).await, "", "").await
}

/// If the rows differ, how many there are and should be.
fn difference(
    name: &str,
    found: &BTreeMap<String, Vec<String>>,
    expected: &BTreeMap<String, Vec<String>>,
) -> Option<String> {
    let (rows, wanted) = (counts(found), counts(expected));
    (found != expected).then(|| format!("{name} {rows:?}, not {wanted:?}"))
}

/// The restored database has the last file, and the bot runs there. The same file
/// again must delete nothing of that. Only a restore puts older rows back.
#[tokio::test]
async fn what_the_bot_stores_after_the_last_import_stays() {
    let mut problems = Vec::new();
    for removal in REMOVALS {
        let mut run = Rollback::new().await;
        for member in [ANN, BEN] {
            run.store(member, "member_join", -3000).await;
            run.store(member, "first_message", -2900).await;
            award(&run.live, member, -2900).await;
        }
        // The time in this row is the end of a lease. The backup has it as it was
        // then, long after the removal. An opt-out keeps the row.
        if !matches!(removal, Removal::OptOut) {
            sqlx::query("INSERT INTO self_role_panel_claims (guild_id, member_id, panel_id, claim_token, claim_generation, processing_expires_at)
                 VALUES ($1, $2, 'panel', 'token', 1, now() + interval '1 day')")
                .bind(GUILD)
                .bind(ANN)
                .execute(run.live.pool())
                .await
                .unwrap();
        }
        checkpoint(&run.live).await;
        run.back_up().await;
        // The bot is done with the panel and gives up the lease.
        sqlx::query(
            "UPDATE self_role_panel_claims SET processing_expires_at = now() - interval '1 second'",
        )
        .execute(run.live.pool())
        .await
        .unwrap();
        remove(&run.live, ANN, removal).await;
        // Another member's receipt is the newest one.
        erase(&run.live, BEN).await;
        run.store(ANN, "member_join", -5).await;
        // Sent before the backup, stored after the removal.
        award(&run.live, ANN, -2000).await;
        checkpoint(&run.live).await;
        let file = run.export().await;
        let live = about(&run.live, ANN).await;
        for round in ["first import", "after a second restore"] {
            run.import(&file).await;
            let ann = about(&run.target, ANN).await;
            problems.extend(difference(
                &format!("{removal:?}, {round}: Ann"),
                &ann,
                &live,
            ));
            assert_eq!(about(&run.target, BEN).await, BTreeMap::new());

            bot_runs(&run.target, ANN, "901").await;
            store(&run.target, BEN, "member_join", 0).await;
            bot_runs(&run.target, BEN, "902").await;
            for (name, member) in [("Ann", ANN), ("Ben", BEN)] {
                let before = about(&run.target, member).await;
                let erased = run.import(&file).await.erased;
                let after = about(&run.target, member).await;
                let case =
                    format!("{removal:?}, {round}, bot, same file ({erased} erased): {name}");
                problems.extend(difference(&case, &after, &before));
            }
            run.restore().await;
        }
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The member was removed after `T_f` and came back, both before the backup was
/// taken. The backup has the removal, so there is nothing to repeat.
#[tokio::test]
async fn a_removal_right_before_the_backup_deletes_nothing() {
    let mut problems = Vec::new();
    for removal in REMOVALS {
        let mut run = Rollback::new().await;
        for member in [ANN, BEN] {
            run.store(member, "member_join", -3000).await;
            run.store(member, "first_message", -2900).await;
        }
        let cut: String = sqlx::query_scalar("SELECT to_json(clock_timestamp()) #>> '{}'")
            .fetch_one(run.live.pool())
            .await
            .unwrap();
        remove(&run.live, ANN, removal).await;
        bot_runs(&run.live, ANN, "801").await;
        run.back_up().await;
        run.cut = cut;
        erase(&run.live, BEN).await;
        checkpoint(&run.live).await;
        let file = run.export().await;
        let live = about(&run.live, ANN).await;
        for n in 1..=2 {
            let erased = run.import(&file).await.erased;
            let ann = about(&run.target, ANN).await;
            let case = format!("{removal:?}, import {n} ({erased} erased): Ann");
            problems.extend(difference(&case, &ann, &live));
            assert_eq!(about(&run.target, BEN).await, BTreeMap::new());
        }
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The removal took its time before `T_f` and committed after the backup, so the
/// backup lacks it.
#[tokio::test]
async fn a_removal_that_was_open_during_the_backup_is_repeated() {
    let mut problems = Vec::new();
    for removal in REMOVALS {
        let mut run = Rollback::new().await;
        run.store(ANN, "member_join", -3000).await;
        run.messages(ANN, -2900).await;
        award(&run.live, ANN, -2900).await;
        run.store(DAN, "member_join", -3000).await;
        run.back_up().await;
        remove(&run.live, ANN, removal).await;
        let live = CutoverDb::from_pool(run.live.pool().clone());
        opt_out_member(&live, GUILD, DAN, "test").await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "UPDATE steam_member_erasure_fences SET erased_at = '{0}'::timestamptz - interval '3 ms';
             UPDATE member_erasure_audit SET erased_at = '{0}'::timestamptz - interval '2 ms';
             UPDATE retention_deletion_requests SET requested_at = '{0}'::timestamptz - interval '4 ms',
                 completed_at = '{0}'::timestamptz - interval '2 ms';
             UPDATE privacy_opt_out_audit SET opted_out_at = '{0}'::timestamptz - interval '2 ms';
             UPDATE privacy_opt_outs SET opted_out_at = '{0}'::timestamptz - interval '2 ms'",
            run.cut
        )))
        .execute(run.live.pool())
        .await
        .unwrap();
        run.store(ANN, "member_join", -5).await;
        let file = run.export().await;
        run.import(&file).await;
        for (name, member) in [("Ann", ANN), ("Dan", DAN)] {
            let live = about(&run.live, member).await;
            let there = about(&run.target, member).await;
            problems.extend(difference(&format!("{removal:?}: {name}"), &there, &live));
        }
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The live database can still have rows that its removal did not cover, for example
/// because an older version ran it. The import has to end with the same rows.
#[tokio::test]
async fn a_repeated_removal_leaves_what_the_live_database_still_has() {
    let mut run = Rollback::new().await;
    run.store(ANN, "member_join", -3000).await;
    award(&run.live, ANN, -2900).await;
    let kept: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('a', to_jsonb(a), 'l', to_jsonb(l)) FROM xp_awards a JOIN member_levels l USING (guild_id, member_id)",
    )
    .fetch_all(run.live.pool())
    .await
    .unwrap();
    run.back_up().await;
    remove(&run.live, ANN, Removal::OptOut).await;
    sqlx::query(
        "WITH a AS (INSERT INTO xp_awards SELECT (jsonb_populate_record(NULL::xp_awards, $1 -> 'a')).*)
         INSERT INTO member_levels SELECT (jsonb_populate_record(NULL::member_levels, $1 -> 'l')).*",
    )
    .bind(&kept[0])
    .execute(run.live.pool())
    .await
    .unwrap();
    let file = run.export().await;
    for _ in 0..2 {
        run.import(&file).await;
        assert_eq!(about(&run.target, ANN).await, about(&run.live, ANN).await);
    }
    run.close().await;
}

/// Two databases with the same rows of Ann and the same erasure: in one, a second
/// restore put her old XP back, in the other, the bot stored it late. Neither the
/// time of the erasure nor that of the row can tell them apart. The receipt can.
#[tokio::test]
async fn an_old_row_alone_does_not_show_a_second_restore() {
    let mut run = Rollback::new().await;
    run.store(DAN, "member_join", -3000).await;
    award(&run.live, ANN, -2900).await;
    run.back_up().await;
    erase(&run.live, ANN).await;
    let file = run.export().await;
    let state = || async {
        let mut rows = about(&run.target, ANN).await;
        let fences: Vec<String> =
            sqlx::query_scalar("SELECT to_jsonb(f)::text FROM steam_member_erasure_fences AS f")
                .fetch_all(run.target.pool())
                .await
                .unwrap();
        rows.insert("fences".into(), fences);
        rows
    };

    run.import(&file).await;
    run.restore().await;
    let put_back = state().await;
    assert_eq!(put_back["xp_awards"].len(), 1);
    run.import(&file).await;
    assert_eq!(about(&run.target, ANN).await, BTreeMap::new());

    // The same rows again, as a message that Discord sends late.
    for table in ["xp_awards", "member_levels"] {
        let sql = format!(
            "INSERT INTO {table} SELECT * FROM jsonb_populate_record(NULL::{table}, $1::jsonb)"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&put_back[table][0])
            .execute(run.target.pool())
            .await
            .unwrap();
    }
    assert_eq!(state().await, put_back, "the two states differ");
    let outcome = run.import(&file).await;
    assert_eq!((outcome.erased, state().await), (0, put_back));
    run.close().await;
}

/// The bot ran on the restored database before the import. Then some rows of a
/// removed member are old and some are new, and nothing tells which. The import
/// must change nothing. The message names the only way back to a bot that may start.
#[tokio::test]
async fn an_import_after_the_bot_ran_is_refused_as_a_whole() {
    for removal in REMOVALS {
        let mut run = Rollback::new().await;
        for member in [ANN, BEN] {
            run.store(member, "member_join", -3000).await;
            award(&run.live, member, -2900).await;
        }
        checkpoint(&run.live).await;
        run.back_up().await;
        run.messages(DAN, -40).await;
        remove(&run.live, ANN, removal).await;
        run.messages(ANN, -5).await;
        checkpoint(&run.live).await;
        let file = run.export().await;
        let mut restored = run.target.copy().await.unwrap();
        for only_late in [false, true] {
            let case = format!("{removal:?}, only a late message: {only_late}");
            run.start_again(&mut restored).await;

            // Ben is not removed, and Ann may only have something old. The new rows get
            // ids that the file does not have. If they are the same, the import keeps
            // the row that is there and reports the other one, whoever it belongs to.
            sqlx::query("SELECT setval('events_id_seq', 1000)")
                .execute(run.target.pool())
                .await
                .unwrap();
            store(&run.target, BEN, "first_message", 0).await;
            if only_late {
                award(&run.target, ANN, -700).await;
                checkpoint(&run.target).await;
            } else {
                store(&run.target, ANN, "first_message", 0).await;
            }
            let before = everything(&run.target).await;
            let rows = parse_import(&file).unwrap();
            let refused = apply_import(run.target.pool(), &rows).await;
            let refused = refused.expect_err(&case).to_string();
            assert!(refused.contains(ANN) && !refused.contains(BEN), "{refused}");
            assert!(refused.contains("into an empty database"), "{refused}");
            assert!(!refused.contains("erase-member"), "{refused}");
            let program = run.program_import(&file).await;
            assert_eq!(program.status.code(), Some(1), "{case}");
            let said = String::from_utf8(program.stderr).unwrap();
            assert!(said.contains(&refused), "{said}");
            assert_eq!(everything(&run.target).await, before, "{case}");

            // After an erasure here, the import keeps this member out and the others in.
            erase(&run.target, ANN).await;
            let outcome = run.import(&file).await;
            assert!(outcome.left_out > 0, "{case}");
            for table in ["events", "xp_awards", "members"] {
                assert!(!about(&run.target, ANN).await.contains_key(table), "{case}");
            }
            let messages = about(&run.target, BEN).await["events"].len();
            assert_eq!(messages, 2, "{case}");
            assert_eq!(about(&run.target, DAN).await, about(&run.live, DAN).await);

            // Start again, and give up what the bot stored there.
            run.restore().await;
            sqlx::query("TRUNCATE steam_member_erasure_fences")
                .execute(run.target.pool())
                .await
                .unwrap();
            run.import(&file).await;
            assert_eq!(about(&run.target, ANN).await, about(&run.live, ANN).await);
        }
        restored.close().await.unwrap();
        run.close().await;
    }
}

/// A removed member who has nothing in the restored database does not stop an
/// import after the bot ran there, and neither does an old row of somebody else.
#[tokio::test]
async fn an_import_after_the_bot_ran_is_fine_without_rows_of_removed_members() {
    let mut run = Rollback::new().await;
    run.store(BEN, "member_join", -3000).await;
    run.back_up().await;
    run.messages(ANN, -40).await;
    remove(&run.live, ANN, Removal::Operator).await;
    run.messages(ANN, -5).await;
    let file = run.export().await;
    bot_runs(&run.target, BEN, "901").await;
    let ben = about(&run.target, BEN).await;
    assert_eq!(run.import(&file).await.erased, 0);
    assert_eq!(about(&run.target, ANN).await, about(&run.live, ANN).await);
    assert_eq!(about(&run.target, BEN).await, ben);
    run.close().await;
}

/// The same if the restored database has something of the removed member in another server
/// only: a row of their own, or their ID in the text of somebody else's. A win here still
/// stops the import after an erasure, which takes it out of the draw.
#[tokio::test]
async fn an_import_after_the_bot_ran_is_fine_with_rows_in_another_server() {
    const OTHER: &str = "100000000000000002";
    let mut problems = Vec::new();
    for removal in REMOVALS {
        for (named, member, metadata) in [
            ("own row", ANN, None),
            ("text", BEN, Some(format!("{{\"inviterId\":\"{ANN}\"}}"))),
        ] {
            for won_here in [false, true] {
                let case = format!("{removal:?}, {named}, won here: {won_here}");
                let mut run = Rollback::new().await;
                run.store(BEN, "member_join", -3000).await;
                let elsewhere = FunnelWrite {
                    member_id: Some(member.into()),
                    guild_id: OTHER.into(),
                    event_type: "member_join".into(),
                    occurred_at: "2026-10-13T00:00:01.000Z".into(),
                    source: "test".into(),
                    metadata: metadata.clone(),
                };
                let live = CutoverDb::from_pool(run.live.pool().clone());
                assert!(record_event(&live, &elsewhere).await.unwrap().0);
                if won_here {
                    draw(&run.live, "draw", DAN, &[ANN], None).await;
                }
                run.back_up().await;
                run.messages(ANN, -40).await;
                remove(&run.live, ANN, removal).await;
                run.messages(ANN, -5).await;
                let file = run.export().await;
                bot_runs(&run.target, BEN, "901").await;
                let rows = parse_import(&file).unwrap();
                let imported = apply_import(run.target.pool(), &rows).await;
                let refused = won_here && !matches!(removal, Removal::OptOut);
                match imported {
                    Err(error) if !refused => problems.push(format!("{case}: {error}")),
                    Ok(_) if refused => problems.push(format!("{case}: not refused")),
                    Ok(_) => {
                        let (there, live) =
                            tokio::join!(about(&run.target, ANN), about(&run.live, ANN));
                        problems.extend(difference(&case, &there, &live));
                    }
                    Err(_) => {}
                }
                run.close().await;
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The bot is storing something of a removed member at the moment of the import. The
/// file also has a removal from after that.
#[tokio::test]
async fn an_import_waits_for_what_is_being_stored() {
    let mut run = Rollback::new().await;
    run.store(ANN, "member_join", -3000).await;
    award(&run.live, ANN, -2900).await;
    run.store(BEN, "member_join", -3000).await;
    run.back_up().await;
    erase(&run.live, ANN).await;
    let mut bot = run.target.pool().begin().await.unwrap();
    sqlx::query("INSERT INTO xp_awards (guild_id, member_id, source, xp, occurred_at) VALUES ($1, $2, 'message', 5, clock_timestamp())")
        .bind(GUILD)
        .bind(ANN)
        .execute(&mut *bot)
        .await
        .unwrap();
    erase(&run.live, BEN).await;
    let rows = parse_import(&run.export().await).unwrap();
    let import = apply_import(run.target.pool(), &rows);
    let commit = async {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        bot.commit().await.unwrap();
    };
    let (import, ()) = tokio::join!(import, commit);
    let refused = import.expect_err("the new row was not seen").to_string();
    assert!(refused.contains(ANN) && !refused.contains(BEN), "{refused}");
    assert_eq!(about(&run.target, ANN).await["xp_awards"].len(), 2);
    run.close().await;
}

/// Dan opted out on the live database, one time before the backup and one time after
/// it, and asked for that twice. He opts in again on the restored one. The same file must
/// not undo that. After a second restore he is opted out, as on the live database.
#[tokio::test]
async fn an_opt_out_that_was_taken_back_after_the_rollback_stays_so() {
    for before_backup in [true, false] {
        let mut run = Rollback::new().await;
        run.store(DAN, "member_join", -3000).await;
        let live = CutoverDb::from_pool(run.live.pool().clone());
        if !before_backup {
            run.back_up().await;
        }
        for _ in 0..2 {
            opt_out_member(&live, GUILD, DAN, "test").await.unwrap();
        }
        if before_backup {
            run.back_up().await;
        }
        let file = run.export().await;
        let target = CutoverDb::from_pool(run.target.pool().clone());
        for _ in 0..2 {
            run.import(&file).await;
            // The time is that of the receipt, because he did not ask again here.
            let (mut there, mut live) =
                tokio::join!(about(&run.target, DAN), about(&run.live, DAN));
            let there_out = there.remove("privacy_opt_outs").unwrap();
            let live_out = live.remove("privacy_opt_outs").unwrap();
            assert_eq!((there_out.len(), live_out.len()), (1, 1));
            assert_eq!(there, live);
            assert!(opt_back_in(&target, GUILD, DAN).await.unwrap());
            store(&run.target, DAN, "member_join", 0).await;
            let mut before = everything(&run.target).await;
            let revision = take_revision(&mut before);
            let outcome = run.import(&file).await;
            let keys = outcome.divergent_keys;
            assert_eq!((outcome.left_out, outcome.divergent), (1, 0), "{keys:?}");
            let mut after = everything(&run.target).await;
            assert_eq!(
                take_revision(&mut after),
                revision + 2,
                "replay inserts and removes the withdrawn opt-out, before_backup={before_backup}"
            );
            assert_eq!(after, before, "{before_backup}");
            run.restore().await;
        }
        run.close().await;
    }
}

/// Another server, where the choice of the same member is a separate one.
const OTHER_GUILD: &str = "1545644954272137999";

/// What the bot has captured of the member. A trigger drops it while they are opted out.
async fn capture(db: &TestDatabase, member: &str) {
    sqlx::query(
        "INSERT INTO event_store (event_type, guild_id, user_id, event_time, dedup_key)
         VALUES ('MESSAGE_CREATE', $1, $2, clock_timestamp(), clock_timestamp()::text)",
    )
    .bind(GUILD)
    .bind(member)
    .execute(db.pool())
    .await
    .unwrap();
}

async fn opt_out(db: &TestDatabase, guild: &str, member: &str) {
    let db = CutoverDb::from_pool(db.pool().clone());
    opt_out_member(&db, guild, member, "test").await.unwrap();
    assert!(is_opted_out(&db, guild, member).await.unwrap());
}

async fn opt_in(db: &TestDatabase, member: &str) {
    let db = CutoverDb::from_pool(db.pool().clone());
    assert!(opt_back_in(&db, GUILD, member).await.unwrap());
}

/// The backup is from while Ann and Ben are opted out. Ann opts in again after it,
/// and `stale` is from before that. If `dan` is set, he opts out after the backup and
/// is in again too. The live bot saved its position last between the opt-outs of Ann
/// and Ben and the backup.
async fn opted_out_during_the_backup(dan: bool) -> (Rollback, String) {
    let mut run = Rollback::new().await;
    for member in [ANN, BEN, CAT, DAN] {
        run.store(member, "member_join", -3000).await;
    }
    for member in [ANN, BEN] {
        opt_out(&run.live, GUILD, member).await;
    }
    opt_out(&run.live, OTHER_GUILD, ANN).await;
    checkpoint(&run.live).await;
    run.back_up().await;
    if dan {
        opt_out(&run.live, GUILD, DAN).await;
    }
    run.store(CAT, "first_message", -50).await;
    let stale = run.export().await;
    for member in [ANN, DAN] {
        if dan || member == ANN {
            opt_in(&run.live, member).await;
        }
        run.store(member, "first_message", -20).await;
        run.store(member, "second_message", -10).await;
        capture(&run.live, member).await;
    }
    (run, stale)
}

const EVERYBODY: [(&str, &str); 4] = [("Ann", ANN), ("Ben", BEN), ("Cat", CAT), ("Dan", DAN)];

/// Everybody has what the live database has, also their choice and their captures.
async fn as_on_live(run: &Rollback, case: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, member) in EVERYBODY {
        let (there, live) = tokio::join!(about(&run.target, member), about(&run.live, member));
        problems.extend(difference(&format!("{case}: {name}"), &there, &live));
    }
    problems
}

/// An opt-in leaves no receipt. Without more, the restored opt-out stays, and the bot
/// stores nothing of a member who wants it to.
#[tokio::test]
async fn an_opt_in_after_the_backup_is_kept_in_any_order_of_files() {
    let mut problems = Vec::new();
    let (mut run, stale) = opted_out_during_the_backup(true).await;
    let last = run.export().await;
    let mut restored = run.target.copy().await.unwrap();
    for order in [
        &["last", "last"][..],
        &["stale", "last", "last"],
        &["last", "stale", "last"],
        &["last", "restore", "last", "stale"],
        &["stale", "restore", "last"],
    ] {
        run.start_again(&mut restored).await;
        let mut known = false;
        for (n, step) in order.iter().enumerate() {
            match *step {
                "restore" => run.restore().await,
                "last" => drop(run.import(&last).await),
                _ => drop(run.import(&stale).await),
            }
            known = *step == "last" || known && *step != "restore";
            if known {
                problems.extend(as_on_live(&run, &format!("{order:?}, step {}", n + 1)).await);
            }
        }
        // The bot goes on where it was, and only for those who want it.
        let target = CutoverDb::from_pool(run.target.pool().clone());
        for (name, member) in EVERYBODY {
            let out = is_opted_out(&target, GUILD, member).await.unwrap();
            if out != (member == BEN) {
                problems.push(format!("{order:?}: {name} is opted out: {out}"));
            }
        }
        assert!(is_opted_out(&target, OTHER_GUILD, ANN).await.unwrap());
    }
    restored.close().await.unwrap();
    run.close().await;
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Ann opts out once more, on the live database or on the restored one. No older file
/// ends that, whatever came before it. `others` opt out on the restored database, and
/// their receipts have the ids that later ones have in the file.
#[tokio::test]
async fn a_newer_opt_out_is_never_undone() {
    let mut problems = Vec::new();
    let (mut run, stale) = opted_out_during_the_backup(true).await;
    let last = run.export().await;
    opt_out(&run.live, GUILD, ANN).await;
    let newest = run.export().await;
    let mut restored = run.target.copy().await.unwrap();
    for order in [
        &["in", "out"][..],
        &["out", "in"],
        &["out", "stale", "in", "out", "in"],
        &["in", "restore", "out", "in"],
        &["in", "here", "in", "stale", "in"],
        &["here", "in", "stale"],
        &["others", "out", "in"],
    ] {
        run.start_again(&mut restored).await;
        let mut out = false;
        for (n, step) in order.iter().enumerate() {
            let outcome = match *step {
                "restore" => {
                    run.restore().await;
                    continue;
                }
                "here" => {
                    let target = CutoverDb::from_pool(run.target.pool().clone());
                    opt_back_in(&target, GUILD, ANN).await.unwrap();
                    opt_out(&run.target, GUILD, ANN).await;
                    out = true;
                    continue;
                }
                "others" => {
                    opt_out(&run.target, GUILD, CAT).await;
                    opt_out(&run.target, OTHER_GUILD, CAT).await;
                    continue;
                }
                "in" => run.import(&last).await,
                "stale" => run.import(&stale).await,
                _ => {
                    out = true;
                    run.import(&newest).await
                }
            };
            let ann = about(&run.target, ANN).await;
            let opted_out = ann["privacy_opt_outs"].len() == 2;
            if opted_out != out || out && ann.contains_key("events") {
                let ann = counts(&ann);
                problems.push(format!("{order:?}, step {}: Ann {ann:?}", n + 1));
            }
            // The operator hears that the file does not have this opt-out.
            let named = outcome.divergent_keys.iter().any(|key| key.contains(ANN));
            if out && *step == "in" && !named {
                problems.push(format!("{order:?}, step {}: Ann is not named", n + 1));
            }
        }
    }
    restored.close().await.unwrap();
    run.close().await;
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Files that lack something: an older version made them, or a part is gone. They
/// end no opt-out, and the import says so. The whole file does it after them.
#[tokio::test]
async fn a_file_that_does_not_show_the_opt_in_ends_no_opt_out() {
    let edit = |file: &str, change: &dyn Fn(&mut serde_json::Value) -> bool| -> String {
        let lines = file.lines().filter_map(|line| {
            let mut line = serde_json::from_str(line).unwrap();
            change(&mut line).then(|| format!("{line}\n"))
        });
        lines.collect()
    };
    let without = |table: &'static str| {
        move |line: &mut serde_json::Value| line["table"].as_str() != Some(table)
    };
    let statement = |line: &mut serde_json::Value| -> bool {
        line["row"]
            .as_object_mut()
            .unwrap()
            .remove("still_opted_out");
        true
    };
    let (run, _) = opted_out_during_the_backup(true).await;
    let last = run.export().await;
    for member in [ANN, DAN] {
        opt_out(&run.live, GUILD, member).await;
    }
    let newest = run.export().await;
    for member in [ANN, DAN] {
        opt_in(&run.live, member).await;
        run.store(member, "first_message", -5).await;
    }
    let back_again = run.export().await;
    let mut problems = Vec::new();
    let no_receipts = without("privacy_opt_out_audit");
    for (case, member, files) in [
        ("no receipts", ANN, vec![edit(&last, &no_receipts)]),
        ("older version", ANN, vec![edit(&last, &statement)]),
        (
            "still out, but the opt-out is missing",
            ANN,
            vec![edit(&newest, &without("privacy_opt_outs"))],
        ),
        // The backup does not have this opt-out.
        (
            "an opt-out without its receipt, then the older file",
            DAN,
            vec![edit(&newest, &no_receipts), last.clone()],
        ),
        ("nothing at all", ANN, vec![String::new()]),
    ] {
        run.restore().await;
        let mut output = None;
        for file in &files {
            output = Some(run.program_import(file).await);
        }
        let output = output.unwrap();
        let said = String::from_utf8(output.stderr).unwrap();
        let target = CutoverDb::from_pool(run.target.pool().clone());
        if !is_opted_out(&target, GUILD, member).await.unwrap() {
            problems.push(format!("{case}: opted in"));
        }
        let named = format!("guild_id={GUILD} member_id={member}");
        let named = said
            .lines()
            .any(|line| line.contains("still opted out here") && line.contains(&named));
        // An empty file names nobody. The program says that it is empty.
        let empty = files.iter().all(String::is_empty);
        let wanted = if empty { Some(0) } else { Some(3) };
        if output.status.code() != wanted
            || named == empty
            || said.contains("the file is empty") != empty
        {
            problems.push(format!("{case}: {:?}, {said}", output.status.code()));
        }
        // Whoever is opted out in the file too needs no mention.
        assert!(case != "older version" || !said.contains(BEN), "{said}");

        run.import(&back_again).await;
        problems.extend(as_on_live(&run, &format!("{case}, then the whole file")).await);
    }
    run.close().await;
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The bot ran on the restored database first. If Ann asked it there to opt her out and
/// it was an older version, it told her that she is, and stored nothing of that. So
/// nothing shows which choice is the newer one. The import must change nothing, and the
/// message names the only way back to a bot that may start.
#[tokio::test]
async fn an_opt_in_is_not_taken_over_after_the_bot_ran() {
    let (run, stale) = opted_out_during_the_backup(false).await;
    let last = run.export().await;
    checkpoint(&run.target).await;
    let before = everything(&run.target).await;
    let refused = apply_import(run.target.pool(), &parse_import(&last).unwrap()).await;
    let refused = refused.expect_err("the bot ran here").to_string();
    // Also if the live bot was not stopped, and has saved a later position.
    checkpoint(&run.live).await;
    let later = parse_import(&run.export().await).unwrap();
    let also = apply_import(run.target.pool(), &later).await;
    assert_eq!(also.expect_err("the live bot went on").to_string(), refused);
    assert!(refused.contains(ANN), "{refused}");
    for member in [BEN, CAT, DAN, OTHER_GUILD] {
        assert!(!refused.contains(member), "{refused}");
    }
    assert!(refused.contains("into an empty database"), "{refused}");
    assert!(!refused.contains("/privacy"), "{refused}");
    let program = run.program_import(&last).await;
    assert_eq!(program.status.code(), Some(1));
    let said = String::from_utf8(program.stderr).unwrap();
    assert!(said.contains(&refused), "{said}");
    assert!(everything(&run.target).await == before);
    // If Discord does not resume the session, a bot of an earlier version deletes the old
    // position before it saves a new one. It can be killed in between.
    sqlx::query("DELETE FROM gateway_sessions")
        .execute(run.target.pool())
        .await
        .unwrap();
    let killed = apply_import(run.target.pool(), &parse_import(&last).unwrap()).await;
    assert_eq!(killed.expect_err("no position").to_string(), refused);
    checkpoint(&run.target).await;
    // A file that has her opted out changes nothing about her.
    run.import(&stale).await;

    // She asks this version once more to stay out, opts in here too, or in and out again.
    opt_out(&run.target, GUILD, ANN).await;
    run.import(&last).await;
    assert_eq!(about(&run.target, ANN).await["privacy_opt_outs"].len(), 2);
    opt_in(&run.target, ANN).await;
    run.import(&last).await;
    assert_eq!(as_on_live(&run, "opted in here").await, [""; 0]);
    opt_out(&run.target, GUILD, ANN).await;
    run.import(&last).await;
    assert_eq!(about(&run.target, ANN).await["privacy_opt_outs"].len(), 2);

    // Start again. The program says what it did.
    run.restore().await;
    let program = run.program_import(&last).await;
    let said = String::from_utf8(program.stderr).unwrap();
    assert!(said.contains("1 members opted in again"), "{said}");
    assert!(!said.contains("still opted out here"), "{said}");
    assert_eq!(as_on_live(&run, "started again").await, [""; 0]);

    // A bot started, Discord did not resume the session, and it was killed before it had
    // one of its own.
    run.restore().await;
    let bot = GatewaySessionStore::new(run.target.pool().clone(), GUILD.into(), 0);
    assert!(bot.load_for_boot().await.unwrap().0.is_some());
    bot.session_ended().await.unwrap();
    let killed = apply_import(run.target.pool(), &parse_import(&last).unwrap()).await;
    assert_eq!(killed.expect_err("a bot ran").to_string(), refused);
    run.close().await;
}

/// A bot has no saved position before its first start. One of an earlier version has none
/// for a moment when Discord refuses to resume. In a target from such a backup, a missing
/// position does not show that a bot ran. Neither does the one of the live bot, which an
/// import brings. Another one does.
#[tokio::test]
async fn a_backup_without_a_saved_position_is_no_sign_of_a_bot() {
    let mut run = Rollback::new().await;
    for member in [ANN, BEN] {
        run.store(member, "member_join", -3000).await;
        opt_out(&run.live, GUILD, member).await;
    }
    run.back_up().await;
    checkpoint(&run.live).await;
    let first = run.export().await;
    opt_in(&run.live, ANN).await;
    run.store(ANN, "first_message", -20).await;
    checkpoint(&run.live).await;
    let last = run.export().await;
    // Without the backup file, the export cannot say that the backup had no position.
    let without = parse_import(&run.export_with(&[]).await).unwrap();
    let refused = apply_import(run.target.pool(), &without).await;
    let refused = refused.expect_err("a bot can have run here").to_string();
    assert!(refused.contains(ANN) && !refused.contains(BEN), "{refused}");
    for older in [false, true] {
        run.restore().await;
        sqlx::query("TRUNCATE gateway_sessions")
            .execute(run.target.pool())
            .await
            .unwrap();
        if older {
            run.import(&first).await;
        }
        for _ in 0..2 {
            run.import(&last).await;
            assert_eq!(as_on_live(&run, "no bot ran").await, [""; 0]);
        }
    }

    run.restore().await;
    checkpoint(&run.target).await;
    // Discord gives each new session an ID of its own.
    sqlx::query("UPDATE gateway_sessions SET session_id = 'another'")
        .execute(run.target.pool())
        .await
        .unwrap();
    checkpoint(&run.live).await;
    let later = parse_import(&run.export().await).unwrap();
    let ran = apply_import(run.target.pool(), &later).await;
    assert_eq!(ran.expect_err("the bot ran here").to_string(), refused);
    run.close().await;
}

/// Two live bots overlapped after the backup, so the live database keeps a second position. A
/// part of the file can bring that here. It is in the whole file too, so it does not show that
/// a bot ran here, and Ann stays opted in. A position that has moved since does show it.
#[tokio::test]
async fn a_position_from_a_part_of_the_file_is_no_sign_of_a_bot() {
    let (mut run, _) = opted_out_during_the_backup(false).await;
    let mut restored = run.target.copy().await.unwrap();
    for session in ["first", "second"] {
        let bot = GatewaySessionStore::new(run.live.pool().clone(), GUILD.into(), 0);
        let mut saved = bot.load_for_boot().await.unwrap().0.unwrap();
        bot.session_ended().await.unwrap();
        saved.session_id = session.into();
        saved.updated_at_ms = two_bot_core::funnel::now_millis_for_test();
        bot.commit_dispatch(&saved, Default::default())
            .await
            .unwrap();
    }
    let file = run.export().await;
    let whole = parse_import(&file).unwrap();
    let lines: Vec<&str> = file.lines().collect();
    let positions = "SELECT count(*) FROM gateway_sessions";
    let (mut problems, mut brought) = (Vec::new(), 0);
    for cut in 0..=lines.len() {
        let case = format!("{cut} of {} lines", lines.len());
        for bot_ran in [false, true] {
            run.start_again(&mut restored).await;
            run.import(&lines[..cut].join("\n")).await;
            let there: i64 = sqlx::query_scalar(positions)
                .fetch_one(run.target.pool())
                .await
                .unwrap();
            brought += i32::from(there > 1);
            if bot_ran {
                sqlx::query("UPDATE gateway_sessions SET updated_at = clock_timestamp()")
                    .execute(run.target.pool())
                    .await
                    .unwrap();
            }
            // A part with the receipts has ended her opt-out already.
            let target = CutoverDb::from_pool(run.target.pool().clone());
            let still_out = is_opted_out(&target, GUILD, ANN).await.unwrap();
            match apply_import(run.target.pool(), &whole).await {
                Ok(_) if !bot_ran => problems.extend(as_on_live(&run, &case).await),
                Ok(_) if still_out => problems.push(format!("{case}: the bot was not seen")),
                Err(error) if !bot_ran => problems.push(format!("{case}: {error}")),
                _ => {}
            }
        }
    }
    assert!(brought > 0, "no part has brought a position");
    assert!(problems.is_empty(), "{}: {problems:#?}", problems.len());
    restored.close().await.unwrap();
    run.close().await;
}

/// Ben and Eve have no row of their own in the backup. Only the texts of other members'
/// rows name Ben, and Eve once started a vote about Dan.
#[tokio::test]
async fn a_removed_member_goes_from_the_rows_of_others_too() {
    let mut problems = Vec::new();
    for removal in REMOVALS {
        let mut run = Rollback::new().await;
        for member in [ANN, CAT, DAN] {
            run.store(member, "member_join", -3000).await;
        }
        for (member, text) in [
            (ANN, "metadata = '{\"inviterId\":\"' || $2 || '\"}'"),
            (CAT, "idempotency_key = idempotency_key || ':' || $2"),
        ] {
            let sql = format!("UPDATE events SET {text} WHERE member_id = $1");
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(member)
                .bind(BEN)
                .execute(run.live.pool())
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO voice_vote_kick_audit (guild_id, vote_id, event, room_id, initiator_id,
                 target_id, outcome, occurred_at)
             VALUES ($1, '1', 'vote_started', '1', $2, $3, 'started', clock_timestamp())",
        )
        .bind(GUILD)
        .bind(EVE)
        .bind(DAN)
        .execute(run.live.pool())
        .await
        .unwrap();
        run.back_up().await;
        for member in [BEN, EVE] {
            remove(&run.live, member, removal).await;
        }
        let last = run.export().await;
        // An opt-out leaves the vote.
        let covered = if let Removal::OptOut = removal { 2 } else { 3 };
        for (n, wanted) in [(1, covered), (2, 0)] {
            let outcome = run.import(&last).await;
            if outcome.erased != wanted {
                problems.push(format!(
                    "{removal:?}, import {n}: {} erased",
                    outcome.erased
                ));
            }
            for (name, member) in EVERYBODY.into_iter().chain([("Eve", EVE)]) {
                let (there, live) =
                    tokio::join!(about(&run.target, member), about(&run.live, member));
                let case = format!("{removal:?}, import {n}: {name}");
                problems.extend(difference(&case, &there, &live));
            }
        }
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// A giveaway with one draw.
async fn draw(db: &TestDatabase, id: &str, host: &str, winners: &[&str], replaces: Option<&str>) {
    sqlx::query(
        "WITH giveaway AS (
             INSERT INTO giveaways VALUES ($1, $2, 'prize', '1', '1', $3, 1, clock_timestamp(),
                 'ended', '{}', 9, 'nonce', NULL, NULL, NULL, clock_timestamp(), clock_timestamp())
             RETURNING *)
         INSERT INTO giveaway_draws
         SELECT guild_id, id, 0, updated_at, 3, 'hash', 'seed', to_jsonb($4::text[]), 'single:' || $5
         FROM giveaway",
    )
    .bind(GUILD)
    .bind(id)
    .bind(host)
    .bind(winners)
    .bind(replaces)
    .execute(db.pool())
    .await
    .unwrap();
}

async fn draws(db: &TestDatabase) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT concat_ws(' ', giveaway_id, winner_ids, reroll_kind) FROM giveaway_draws ORDER BY 1",
    )
    .fetch_all(db.pool())
    .await
    .unwrap()
}

/// An erasure keeps the draws of giveaways that somebody else created, and takes the
/// member out of them. An opt-out leaves them alone. Ann is in no other row at all. A file
/// has no draws, so the ones from after the backup are not here.
#[tokio::test]
async fn an_erased_winner_does_not_come_back_in_the_draws_of_others() {
    let mut problems = Vec::new();
    for removal in REMOVALS {
        let mut run = Rollback::new().await;
        run.store(BEN, "member_join", -3000).await;
        draw(&run.live, "before", DAN, &[ANN, BEN, DAN], None).await;
        draw(&run.live, "reroll before", DAN, &[DAN], Some(ANN)).await;
        run.back_up().await;
        let stale = run.export().await;
        for member in [ANN, BEN] {
            remove(&run.live, member, removal).await;
        }
        let last = run.export().await;
        let mut restored = run.target.copy().await.unwrap();
        for order in ORDERS {
            let case = format!("{removal:?}, {order:?}");
            run.start_again(&mut restored).await;
            for (n, step) in order.iter().enumerate() {
                let outcome = match *step {
                    "restore" => {
                        run.restore().await;
                        continue;
                    }
                    "stale" => run.import(&stale).await,
                    _ => run.import(&last).await,
                };
                if outcome.divergent > 0 {
                    let keys = outcome.divergent_keys;
                    problems.push(format!("{case}, step {}: {keys:?}", n + 1));
                }
            }
            let (there, live) = tokio::join!(draws(&run.target), draws(&run.live));
            if there != live {
                problems.push(format!("{case}: {there:?}, live {live:?}"));
            }
        }
        restored.close().await.unwrap();
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// A ban for 300 days, with what staff wrote about it.
async fn temporary_ban(db: &TestDatabase, member: &str, request: &str) {
    sqlx::query(
        "WITH ban AS (
             INSERT INTO moderation_member_bans (request_id, guild_id, user_id, state, created_at, completed_at)
             VALUES ($1, $2, $3, 'accepted', clock_timestamp(), clock_timestamp()) RETURNING *)
         INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at, reason, state, created_at)
         SELECT request_id, guild_id, user_id, created_at + interval '300 days', 'staff text', 'pending', created_at
         FROM ban",
    )
    .bind(request)
    .bind(GUILD)
    .bind(member)
    .execute(db.pool())
    .await
    .unwrap();
}

/// The bans, and the saved unbans with their reason.
async fn bans(db: &TestDatabase) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT concat_ws(' ', request_id, 'ban', state) FROM moderation_member_bans
         UNION ALL
         SELECT concat_ws(' ', request_id, 'unban', state, reason) FROM moderation_scheduled_unbans
         ORDER BY 1",
    )
    .fetch_all(db.pool())
    .await
    .unwrap()
}

/// Only these two rows lift a temporary ban, so an erasure keeps them and clears what staff
/// wrote. The restore sets the unban of Ann aside for staff. An earlier one did that with the
/// unban of Cat. Dan is not erased.
#[tokio::test]
async fn what_staff_wrote_about_a_temporary_ban_does_not_come_back() {
    let mut problems = Vec::new();
    for removal in [Removal::Operator, Removal::OwnRequest] {
        let mut run = Rollback::new().await;
        temporary_ban(&run.live, ANN, "before").await;
        temporary_ban(&run.live, CAT, "aside").await;
        sqlx::query(
            "UPDATE moderation_scheduled_unbans SET state = 'quarantined' WHERE user_id = $1",
        )
        .bind(CAT)
        .execute(run.live.pool())
        .await
        .unwrap();
        temporary_ban(&run.live, DAN, "dan").await;
        run.back_up().await;
        temporary_ban(&run.live, BEN, "after").await;
        let stale = run.export().await;
        for member in [ANN, BEN, CAT] {
            remove(&run.live, member, removal).await;
        }
        let last = run.export().await;
        let mut restored = run.target.copy().await.unwrap();
        // A database with moderation history does not take a second restore.
        for order in ORDERS.iter().filter(|order| !order.contains(&"restore")) {
            run.start_again(&mut restored).await;
            let mut known = false;
            for (n, step) in order.iter().enumerate() {
                let is_last = *step == "last";
                known |= is_last;
                let outcome = run.import(if is_last { &last } else { &stale }).await;
                let there = bans(&run.target).await;
                let wanted = [
                    "after ban accepted".to_owned(),
                    format!("after unban pending {ERASED_UNBAN_REASON}"),
                    "aside ban accepted".to_owned(),
                    format!("aside unban quarantined {ERASED_UNBAN_REASON}"),
                    "before ban accepted".to_owned(),
                    format!("before unban quarantined {ERASED_UNBAN_REASON}"),
                    "dan ban accepted".to_owned(),
                    "dan unban quarantined staff text".to_owned(),
                ];
                if known && (there != wanted || outcome.divergent > 0) {
                    problems.push(format!(
                        "{removal:?}, {order:?}, step {}: {there:?}, divergent {:?}",
                        n + 1,
                        outcome.divergent_keys
                    ));
                }
            }
        }
        restored.close().await.unwrap();
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The other way round: they are erased here, and the live database still has the text.
#[tokio::test]
async fn what_staff_wrote_stays_away_after_an_erasure_in_the_restored_database() {
    let mut problems = Vec::new();
    for imported_before in [false, true] {
        let mut run = Rollback::new().await;
        temporary_ban(&run.live, ANN, "before").await;
        run.back_up().await;
        temporary_ban(&run.live, BEN, "after").await;
        let file = run.export().await;
        if imported_before {
            run.import(&file).await;
        }
        for member in [ANN, BEN] {
            erase(&run.target, member).await;
        }
        for n in 1..=2 {
            let outcome = run.import(&file).await;
            let there = bans(&run.target).await;
            let wanted = [
                "after ban accepted".to_owned(),
                format!("after unban pending {ERASED_UNBAN_REASON}"),
                "before ban accepted".to_owned(),
                format!("before unban quarantined {ERASED_UNBAN_REASON}"),
            ];
            if there != wanted || outcome.divergent > 0 {
                problems.push(format!(
                    "imported before {imported_before}, import {n}: {there:?}, divergent {:?}",
                    outcome.divergent_keys
                ));
            }
        }
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// What an erasure kept goes when that ban is over, with the bans from before the erasure. A
/// ban from after it stays, with its text, also if a part of the file came first.
#[tokio::test]
async fn a_ban_from_after_the_erasure_outlasts_what_the_erasure_kept() {
    let mut run = Rollback::new().await;
    temporary_ban(&run.live, ANN, "old").await;
    run.back_up().await;
    erase(&run.live, ANN).await;
    let over = "UPDATE moderation_scheduled_unbans SET state = 'superseded', completed_at = now()";
    sqlx::query(over).execute(run.live.pool()).await.unwrap();
    temporary_ban(&run.live, ANN, "new").await;
    let file = run.export().await;
    let part: Vec<&str> = file
        .lines()
        .filter(|line| line.contains(r#""new""#))
        .collect();
    assert_eq!(part.len(), 2);
    for file in [&part.join("\n"), &file, &file] {
        run.import(file).await;
    }
    sqlx::query(
        "UPDATE moderation_scheduled_unbans SET execute_at = now() WHERE request_id = 'old'",
    )
    .execute(run.target.pool())
    .await
    .unwrap();
    run_retention(run.target.pool(), RetentionMode::Execute)
        .await
        .unwrap();
    assert_eq!(
        bans(&run.target).await,
        ["new ban accepted", "new unban pending staff text"]
    );
    run.close().await;
}

/// Nothing has changed since the backup. But the export has every opt-out, whatever its
/// time, and the import has to take what the export writes.
#[tokio::test]
async fn an_export_with_many_opt_outs_can_be_imported() {
    let mut run = Rollback::new().await;
    let mut fill = without_hurry(run.live.pool()).await;
    sqlx::query(
        "WITH held AS (
             INSERT INTO privacy_opt_outs
             SELECT $1, 300000000000000000 + n, now() - interval '2 days' FROM generate_series(1, 12000) AS n
             RETURNING *)
         INSERT INTO privacy_opt_out_audit (guild_id, member_id, actor, opted_out_at)
         SELECT guild_id, member_id, 'member:self-serve', opted_out_at FROM held",
    )
    .bind(GUILD)
    .execute(&mut *fill)
    .await
    .unwrap();
    fill.commit().await.unwrap();
    run.back_up().await;
    let file = run.export().await;
    assert_eq!(file.lines().count(), 24_000);
    for _ in 0..2 {
        let output = run.program_import(&file).await;
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{} bytes: {said}",
            file.len()
        );
    }
    run.close().await;
}

/// It is refused before the rollback, and not when the restored database already waits
/// for it.
#[tokio::test]
async fn an_export_that_no_import_would_take_is_refused() {
    let mut run = Rollback::new().await;
    run.back_up().await;
    let mut fill = without_hurry(run.live.pool()).await;
    sqlx::query(
        "INSERT INTO events (guild_id, member_id, event_type, occurred_at, source, idempotency_key, metadata)
         SELECT $1, 300000000000000000 + n, 'first_message', '2026-01-01T00:00:00.000Z', 'test',
             'first_message:' || n, repeat('x', 1500)
         FROM generate_series(1, 45000) AS n",
    )
    .bind(GUILD)
    .execute(&mut *fill)
    .await
    .unwrap();
    fill.commit().await.unwrap();
    let path = run.backup.with_extension("export");
    let args = ["--since", &run.cut, "--export", path.to_str().unwrap()];
    let output = program(&run.live, &args).await;
    let size = std::fs::metadata(&path).unwrap().len();
    std::fs::remove_file(&path).unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{size} bytes: {said}");
    assert!(said.contains("64 MiB"), "{said}");
    run.close().await;
}

/// After a native restore, an operator imports an empty file to end the trust in the saved
/// position. It says nothing about who is opted out.
#[tokio::test]
async fn an_empty_file_names_nobody() {
    let mut run = Rollback::new().await;
    run.store(ANN, "member_join", -3000).await;
    opt_out(&run.live, GUILD, ANN).await;
    checkpoint(&run.live).await;
    run.back_up().await;
    sqlx::query("UPDATE gateway_sessions SET verified_checkpoint = 'trusted'")
        .execute(run.target.pool())
        .await
        .unwrap();
    let output = run.program_import("").await;
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(!said.contains(ANN), "{said}");
    assert!(said.contains("the file is empty"), "{said}");
    let trusted: i64 =
        sqlx::query_scalar("SELECT count(verified_checkpoint) FROM gateway_sessions")
            .fetch_one(run.target.pool())
            .await
            .unwrap();
    assert_eq!(trusted, 0);
    let target = CutoverDb::from_pool(run.target.pool().clone());
    assert!(is_opted_out(&target, GUILD, ANN).await.unwrap());
    run.close().await;
}

/// Each statement of the program has a time limit. An export that looks for all removed
/// members in one statement does not finish in time.
#[tokio::test]
async fn an_export_with_many_removals_finishes_in_time() {
    let mut run = Rollback::new().await;
    run.back_up().await;
    // Everything is from before the export's start, so only the removals bring rows into
    // the file. 200 members opted out and in again and have one row left.
    let events = "INSERT INTO events (guild_id, member_id, event_type, occurred_at, recorded_at,
             source, idempotency_key, metadata)
         SELECT $1, 300000000000000000 + n, 'first_message', '2026-01-01T00:00:00.000Z',
             '2026-01-01T00:00:00.000Z', 'test', 'first_message:' || (300000000000000000 + n),
             'message ' || (400000000000000000 + n)
         FROM generate_series(1, 30000) AS n";
    let receipts = "INSERT INTO privacy_opt_out_audit (guild_id, member_id, actor, opted_out_at)
         SELECT $1, 300000000000000000 + n * 100, 'member:self-serve', clock_timestamp()
         FROM generate_series(1, 200) AS n";
    let mut fill = without_hurry(run.live.pool()).await;
    for sql in [events, receipts] {
        sqlx::query(sql)
            .bind(GUILD)
            .execute(&mut *fill)
            .await
            .unwrap();
    }
    fill.commit().await.unwrap();
    run.cut = "2026-06-01T00:00:00Z".to_owned();
    let rows = parse_import(&run.export_with(&[]).await).unwrap();
    let events = rows.iter().filter(|row| row.table == "events");
    let members: BTreeSet<_> = events
        .map(|row| row.row["member_id"].as_str().unwrap().to_owned())
        .collect();
    let removed = (1..=200).map(|n| (300_000_000_000_000_000_i64 + n * 100).to_string());
    assert_eq!(members, removed.collect());
    run.close().await;
}

/// Every row of these tables, without the last activity of a member row. An import
/// never changes that in a row that is already there.
async fn rows_of(db: &TestDatabase, tables: &BTreeSet<String>) -> BTreeMap<String, Vec<String>> {
    rows_with(db, tables, "", "last_active_at").await
}

/// Dump the restored database and put it back, as somebody does who moves it.
async fn move_target(run: &Rollback) {
    let path = run.backup.with_extension("moved");
    dump(run.target.pool(), &path).await.unwrap();
    restore(run.target.pool(), &path).await.unwrap();
    std::fs::remove_file(&path).unwrap();
}

/// Ann is out in the restored database, and in again on the live one. Before the import,
/// she or an operator asks for the opt-out again. She is told that she is opted out, so
/// no import may end that, although a repeated opt-out has no receipt. That also holds
/// after the restored database was moved, whatever the live bot did in the meantime.
#[tokio::test]
async fn an_opt_out_that_was_asked_for_again_is_never_undone() {
    let mut problems = Vec::new();
    let (mut setup, _) = opted_out_during_the_backup(true).await;
    for by_operator in [true, false] {
        for case in [
            "no bot",
            "the bot ran before",
            "clock behind",
            "moved",
            "after another opt-out",
            "live went on",
            "live went on, moved",
            "clock behind, live went on, moved",
            "live went on, moved, no backup file",
            "live went on, moved, another opt-out there",
        ] {
            let has = |part: &str| case.split(", ").any(|name| name == part);
            let (moved, live_went_on) = (has("moved"), has("live went on"));
            let (no_backup_file, another) = (has("no backup file"), has("another opt-out there"));
            let case = format!("{case}, by an operator: {by_operator}");
            let run = setup.copy().await;
            if case.starts_with("clock behind") {
                // The live server was an hour ahead, so the receipts are from later on.
                for db in [&run.live, &run.target] {
                    sqlx::raw_sql(
                        "UPDATE privacy_opt_outs SET opted_out_at = opted_out_at + interval '1 hour';
                         UPDATE privacy_opt_out_audit SET opted_out_at = opted_out_at + interval '1 hour';
                         UPDATE gateway_sessions SET updated_at = updated_at + interval '1 hour'",
                    )
                    .execute(db.pool())
                    .await
                    .unwrap();
                }
            }
            if case.starts_with("after another opt-out") {
                opt_out(&run.live, GUILD, ANN).await;
                opt_in(&run.live, ANN).await;
                run.store(ANN, "first_message", -20).await;
            }
            if case.starts_with("the bot ran before") {
                // Its saved position is older than the last one on the live database.
                checkpoint(&run.target).await;
                checkpoint(&run.live).await;
            }
            let mut stale = run.export().await;
            run.store(ANN, "third_message", -5).await;
            let mut last = run.export().await;
            let target = CutoverDb::from_pool(run.target.pool().clone());
            let receipts = "SELECT count(*) FROM privacy_opt_out_audit";
            let before: i64 = sqlx::query_scalar(receipts)
                .fetch_one(run.target.pool())
                .await
                .unwrap();
            for _ in 0..2 {
                let counts = if by_operator {
                    opt_out_member(&target, GUILD, ANN, "operator:owner-approved").await
                } else {
                    match opt_out_member_with_cooldown(&target, GUILD, ANN, "self-service", 10)
                        .await
                    {
                        Ok(OptOutOutcome::AlreadyOptedOut) => Ok(Default::default()),
                        other => panic!("{case}: {other:?}"),
                    }
                };
                assert!(
                    counts.unwrap().iter().all(|count| count.rows == 0),
                    "{case}"
                );
            }
            let after: i64 = sqlx::query_scalar(receipts)
                .fetch_one(run.target.pool())
                .await
                .unwrap();
            assert_eq!(after, before, "{case}: a repeated opt-out has no receipt");
            if live_went_on {
                if another {
                    opt_out(&run.live, GUILD, ANN).await;
                    stale = run.export().await;
                    opt_in(&run.live, ANN).await;
                    run.messages(ANN, -5).await;
                }
                sqlx::query(
                    "UPDATE gateway_sessions SET updated_at = updated_at + interval '2 hours'",
                )
                .execute(run.live.pool())
                .await
                .unwrap();
                last = if no_backup_file {
                    run.export_with(&[]).await
                } else {
                    run.export().await
                };
            }
            if moved {
                move_target(&run).await;
            }
            for (n, file) in [&last, &last, &stale, &last].into_iter().enumerate() {
                let program = run.program_import(file).await;
                let said = String::from_utf8(program.stderr).unwrap();
                capture(&run.target, ANN).await;
                let ann = about(&run.target, ANN).await;
                let out = is_opted_out(&target, GUILD, ANN).await.unwrap();
                if !out || ann.contains_key("events") || ann.contains_key("event_store") {
                    let ann = counts(&ann);
                    problems.push(format!("{case}, import {}: out {out}, {ann:?}", n + 1));
                }
                let named = said
                    .lines()
                    .any(|line| line.contains("still opted out here") && line.contains(ANN));
                // `stale` is from during the other opt-out, so she is out in the file too.
                let only_here = !(another && n == 2);
                if program.status.code() != Some(3) || named != only_here {
                    let code = program.status.code();
                    problems.push(format!("{case}, import {}: {code:?}, {said}", n + 1));
                }
            }
            // The others have what the live database has.
            for (name, member) in EVERYBODY.into_iter().filter(|(_, member)| *member != ANN) {
                let (there, live) =
                    tokio::join!(about(&run.target, member), about(&run.live, member));
                problems.extend(difference(&format!("{case}: {name}"), &there, &live));
            }
            // It is her choice, so she can still end it here, and then has all her rows.
            opt_in(&run.target, ANN).await;
            run.import(&last).await;
            let (ann, live) = tokio::join!(about(&run.target, ANN), about(&run.live, ANN));
            if ann.get("events") != live.get("events") {
                problems.push(format!("{case}: opted in here, {:?}", counts(&ann)));
            }
            run.close().await;
        }
    }
    setup.close().await;
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The same request, and somebody runs `repeat-privacy` after the import. By then the
/// restored database can have a saved position of the live bot, from after her request.
/// Ben did not ask again, so his later opt-in still counts.
#[tokio::test]
async fn an_opt_out_that_was_asked_for_again_outlasts_repeat_privacy() {
    let mut problems = Vec::new();
    for case in ["no position", "one position", "an older bot as well"] {
        let mut run = Rollback::new().await;
        for member in [ANN, BEN] {
            run.store(member, "member_join", -3000).await;
            opt_out(&run.live, GUILD, member).await;
        }
        if case != "no position" {
            checkpoint(&run.live).await;
        }
        run.back_up().await;
        for member in [ANN, BEN] {
            opt_in(&run.live, member).await;
        }
        opt_out(&run.target, GUILD, ANN).await;
        checkpoint(&run.live).await;
        if case == "an older bot as well" {
            sqlx::query(
                "INSERT INTO gateway_sessions
                 SELECT guild_id, 1000000, 'older', seq, resume_url, updated_at FROM gateway_sessions",
            )
            .execute(run.live.pool())
            .await
            .unwrap();
        }
        let last = run.export().await;
        let [target, live] =
            [&run.target, &run.live].map(|db| CutoverDb::from_pool(db.pool().clone()));
        for n in 1..=2 {
            run.import(&last).await;
            for mode in [
                ErasureMode::DryRun,
                ErasureMode::Execute { actor: "test" },
                ErasureMode::DryRun,
            ] {
                let repeated = repeat_after_restore(&target, &live, mode).await.unwrap();
                let kept_only = Repeated {
                    kept_opt_outs: 1,
                    ..Repeated::default()
                };
                if repeated != kept_only {
                    problems.push(format!("{case}, import {n}, {mode:?}: {repeated:?}"));
                }
            }
            for (name, member, wanted) in [("Ann", ANN, true), ("Ben", BEN, false)] {
                if is_opted_out(&target, GUILD, member).await.unwrap() != wanted {
                    problems.push(format!("{case}, import {n}: {name} is out: {}", !wanted));
                }
            }
        }
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// She renewed her opt-out before the backup, the live bot saved its position after that, and
/// then she opted in. The empty import after a native restore must not make the old request
/// look like one from the restored database. A request that is from there still counts.
#[tokio::test]
async fn an_empty_import_makes_no_opt_out_look_asked_for_again() {
    let mut problems = Vec::new();
    for asks_here in [false, true] {
        for empty_import in [false, true] {
            let mut run = Rollback::new().await;
            run.store(ANN, "member_join", -3000).await;
            for _ in 1..=2 {
                opt_out(&run.live, GUILD, ANN).await;
            }
            checkpoint(&run.live).await;
            run.back_up().await;
            opt_in(&run.live, ANN).await;
            if asks_here {
                opt_out(&run.target, GUILD, ANN).await;
            }
            if empty_import {
                run.import("").await;
            }
            let [target, live] =
                [&run.target, &run.live].map(|db| CutoverDb::from_pool(db.pool().clone()));
            let mode = ErasureMode::Execute { actor: "test" };
            let repeated = repeat_after_restore(&target, &live, mode).await.unwrap();
            let out = is_opted_out(&target, GUILD, ANN).await.unwrap();
            if (repeated.kept_opt_outs, out) != (usize::from(asks_here), asks_here) {
                problems.push(format!(
                    "asks here: {asks_here}, empty import: {empty_import}: {repeated:?}, out: {out}"
                ));
            }
            run.close().await;
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// A new opt-out in the restored database has a receipt that the previous one lacks. The
/// import keeps it, and `repeat-privacy` cannot check anything after that.
#[tokio::test]
async fn a_new_opt_out_in_the_restored_database_ends_the_check_after_the_import() {
    let mut run = Rollback::new().await;
    for member in [ANN, BEN] {
        run.store(member, "member_join", -3000).await;
    }
    run.back_up().await;
    opt_out(&run.live, GUILD, BEN).await;
    opt_out(&run.target, GUILD, ANN).await;
    run.import(&run.export().await).await;
    let [target, live] = [&run.target, &run.live].map(|db| CutoverDb::from_pool(db.pool().clone()));
    let refused = repeat_after_restore(&target, &live, ErasureMode::DryRun).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("knows of later changes"), "{refused}");
    for member in [ANN, BEN] {
        assert!(is_opted_out(&target, GUILD, member).await.unwrap());
    }
    run.close().await;
}

/// She asks for it right before the import takes the table of the opt-outs, or right
/// after. Then the import ends the old one first, and hers is a new one with a receipt.
#[tokio::test]
async fn an_opt_out_that_is_asked_for_during_the_import_lasts() {
    for (taken, ended) in [("members", 0), ("gateway_sessions", 1)] {
        let (run, _) = opted_out_during_the_backup(false).await;
        let rows = parse_import(&run.export().await).unwrap();
        // The import has every table before this one, and waits.
        let mut other = run.target.pool().begin().await.unwrap();
        let lock = format!("LOCK TABLE {taken} IN ROW EXCLUSIVE MODE");
        sqlx::query(sqlx::AssertSqlSafe(lock))
            .execute(&mut *other)
            .await
            .unwrap();
        let wait = |ms| tokio::time::sleep(std::time::Duration::from_millis(ms));
        let target = CutoverDb::from_pool(run.target.pool().clone());
        let ask = async {
            wait(500).await;
            opt_out_member(&target, GUILD, ANN, "test").await.unwrap()
        };
        let go_on = async {
            wait(1500).await;
            other.rollback().await.unwrap();
        };
        let (import, _, ()) = tokio::join!(apply_import(run.target.pool(), &rows), ask, go_on);
        assert_eq!(import.unwrap().opted_in, ended, "{taken}");
        capture(&run.target, ANN).await;
        assert!(is_opted_out(&target, GUILD, ANN).await.unwrap(), "{taken}");
        let ann = about(&run.target, ANN).await;
        // A receipt from the live database, one for the other server, and the new one.
        let receipts = 2 + ended as usize;
        let expected = [("privacy_opt_out_audit", receipts), ("privacy_opt_outs", 2)];
        assert_eq!(counts(&ann), expected.into(), "{taken}");
        run.close().await;
    }
}

/// The same request on the live database, before the opt-in there. That one is newer.
#[tokio::test]
async fn an_opt_in_after_a_repeated_opt_out_is_kept() {
    let mut problems = Vec::new();
    for before_backup in [2, 1, 0] {
        let mut run = Rollback::new().await;
        for member in [ANN, BEN] {
            run.store(member, "member_join", -3000).await;
            for _ in 0..before_backup {
                opt_out(&run.live, GUILD, member).await;
            }
        }
        run.back_up().await;
        for member in [ANN, BEN] {
            for _ in before_backup..2 {
                opt_out(&run.live, GUILD, member).await;
            }
        }
        let stale = run.export().await;
        opt_in(&run.live, ANN).await;
        run.store(ANN, "first_message", -20).await;
        // The bot saves its position with the event that it gets for the opt-in.
        checkpoint(&run.live).await;
        let last = run.export().await;
        let mut restored = run.target.copy().await.unwrap();
        for moved in [true, false] {
            let case = format!("asked {before_backup} times before the backup, moved: {moved}");
            run.start_again(&mut restored).await;
            for (n, file) in [&stale, &last, &last].into_iter().enumerate() {
                if moved {
                    move_target(&run).await;
                }
                let outcome = run.import(file).await;
                // Ben asked again too, and is still out on both sides.
                if outcome.divergent != 0 {
                    let keys = outcome.divergent_keys;
                    problems.push(format!("{case}, import {}: {keys:?}", n + 1));
                }
            }
            let target = CutoverDb::from_pool(run.target.pool().clone());
            for (name, member, wanted) in [("Ann", ANN, false), ("Ben", BEN, true)] {
                if is_opted_out(&target, GUILD, member).await.unwrap() != wanted {
                    problems.push(format!("{case}: {name} is opted out: {}", !wanted));
                }
            }
            let (ann, live) = tokio::join!(about(&run.target, ANN), about(&run.live, ANN));
            problems.extend(difference(&format!("{case}: Ann"), &ann, &live));
        }
        restored.close().await.unwrap();
        run.close().await;
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Erased by an operator or on their own request, one of them for good.
const EVE: &str = "200000000000000005";
const FAY: &str = "200000000000000006";
const GUS: &str = "200000000000000007";

/// Every kind of removal since the backup, some of them with a return. `stale` is from
/// before them, and `last` from after them.
async fn removed_and_back() -> (Rollback, String, String) {
    let mut run = Rollback::new().await;
    for member in [ANN, BEN, CAT, DAN, EVE, FAY, GUS] {
        run.store(member, "member_join", -3000).await;
    }
    for member in [CAT, DAN] {
        opt_out(&run.live, GUILD, member).await;
    }
    run.back_up().await;
    for member in [ANN, BEN, EVE, FAY, GUS] {
        run.messages(member, -900).await;
        capture(&run.live, member).await;
    }
    let stale = run.export().await;
    // Ann opts out and stays out, Ben comes back. Cat stays out, Dan comes back.
    opt_out(&run.live, GUILD, ANN).await;
    opt_out(&run.live, GUILD, BEN).await;
    erase(&run.live, EVE).await;
    erase(&run.live, FAY).await;
    remove(&run.live, GUS, Removal::OwnRequest).await;
    for member in [BEN, DAN] {
        opt_in(&run.live, member).await;
    }
    for member in [BEN, DAN, FAY, GUS] {
        // After the removal, so nothing but the file shows that the bot stored them there.
        run.messages(member, 0).await;
        capture(&run.live, member).await;
    }
    checkpoint(&run.live).await;
    let last = run.export().await;
    (run, stale, last)
}

/// An import of the first lines of a file, then of the whole one, for every number of
/// lines. If `stale_too`, the older file comes between the two. The end is always the
/// live database, and whoever is out there is not captured here.
async fn every_cut(turn_round: bool, stale_too: bool) -> Vec<String> {
    let (mut run, stale, last) = removed_and_back().await;
    let mut restored = run.target.copy().await.unwrap();
    let mut lines: Vec<&str> = last.lines().collect();
    if turn_round {
        lines.reverse();
    }
    let whole = parse_import(&last).unwrap();
    let tables: BTreeSet<String> = whole.iter().map(|row| row.table.clone()).collect();
    let live = rows_of(&run.live, &tables).await;
    let mut problems = Vec::new();
    for cut in 0..=lines.len() {
        let case = format!("{cut} of {} lines", lines.len());
        run.start_again(&mut restored).await;
        run.import(&lines[..cut].join("\n")).await;
        if stale_too {
            run.import(&stale).await;
        }
        for again in [false, true] {
            if let Err(error) = apply_import(run.target.pool(), &whole).await {
                problems.push(format!("{case}: {error}"));
                break;
            }
            for member in [ANN, CAT] {
                capture(&run.target, member).await;
            }
            let there = rows_of(&run.target, &tables).await;
            for (table, rows) in &live {
                if there[table] != *rows {
                    let (found, wanted) = (there[table].len(), rows.len());
                    problems.push(format!(
                        "{case}, again: {again}: {table} has {found} rows, not {wanted} or not the same"
                    ));
                }
            }
        }
    }
    restored.close().await.unwrap();
    run.close().await;
    problems
}

/// A file that was cut off brings some rows of a removal and not the others. The next
/// import must not take them for something that happened here.
#[tokio::test]
async fn a_file_cut_at_any_line_does_not_spoil_the_whole_one() {
    let problems = every_cut(false, false).await;
    assert!(problems.is_empty(), "{}: {problems:#?}", problems.len());
}

#[tokio::test]
async fn a_file_cut_at_any_line_does_not_spoil_it_with_an_older_one_between() {
    let problems = every_cut(false, true).await;
    assert!(problems.is_empty(), "{}: {problems:#?}", problems.len());
}

/// The order of the lines in a file means nothing.
#[tokio::test]
async fn the_last_lines_of_a_file_do_not_spoil_the_whole_one() {
    let problems = every_cut(true, false).await;
    assert!(problems.is_empty(), "{}: {problems:#?}", problems.len());
}

/// Ann opts out once more after `last`. A part of the newer file can end between her two
/// receipts. Any of them shows her last choice, and `last` must not undo that, whether it
/// comes after the part or came before it.
#[tokio::test]
async fn a_part_of_a_newer_file_is_newer_than_an_older_one() {
    let (mut run, _) = opted_out_during_the_backup(true).await;
    let mut restored = run.target.copy().await.unwrap();
    let last = run.export().await;
    opt_out(&run.live, GUILD, ANN).await;
    let newest = run.export().await;
    let lines: Vec<&str> = newest.lines().collect();
    let shows_it = |line: &&str| {
        let line: serde_json::Value = serde_json::from_str(line).unwrap();
        line["table"] == "privacy_opt_out_audit"
            && line["row"]["guild_id"] == GUILD
            && line["row"]["member_id"] == ANN
    };
    assert_eq!(
        lines.iter().copied().filter(|line| shows_it(line)).count(),
        2
    );
    let mut problems = Vec::new();
    for cut in 0..=lines.len() {
        let part = lines[..cut].join("\n");
        let shown = lines[..cut].iter().copied().any(|line| shows_it(&line));
        for files in [[&part, &last], [&last, &part]] {
            run.start_again(&mut restored).await;
            let target = CutoverDb::from_pool(run.target.pool().clone());
            for file in files {
                run.import(file).await;
            }
            let last_part = std::ptr::eq(files[1], &part);
            let case = format!("{cut} of {} lines, part after it: {last_part}", lines.len());
            if is_opted_out(&target, GUILD, ANN).await.unwrap() != shown {
                problems.push(format!("{case}: opted out is not {shown}"));
            }
            run.import(&newest).await;
            for (name, member) in EVERYBODY {
                let mut there = about(&run.target, member).await;
                let mut live = about(&run.live, member).await;
                // Whoever was out already keeps the time since when. That is no difference.
                let outs = [&mut there, &mut live].map(|rows| rows.remove("privacy_opt_outs"));
                let [here, on_live] = outs.map(|rows| rows.map_or(0, |rows| rows.len()));
                if here != on_live {
                    problems.push(format!("{case}, then the whole file: {name} out {here}"));
                }
                problems.extend(difference(&format!("{case}, then {name}"), &there, &live));
            }
        }
    }
    restored.close().await.unwrap();
    run.close().await;
    assert!(problems.is_empty(), "{problems:#?}");
}

/// Only the receipts came, so Ann is out here as on the live database. If she opts in
/// here, that is the newest choice, and no part of the file ends it. A file of an older
/// version does not say whether she is still out, so she stays out and is named.
#[tokio::test]
async fn a_receipt_alone_keeps_the_member_out() {
    for older_version in [false, true] {
        let (run, _, last) = removed_and_back().await;
        let last = if older_version {
            let lines = last.lines().map(|line| {
                let mut line: serde_json::Value = serde_json::from_str(line).unwrap();
                let row = line["row"].as_object_mut().unwrap();
                row.retain(|key, _| !key.contains("opted_out_since") && key != "still_opted_out");
                format!("{line}\n")
            });
            lines.collect()
        } else {
            last
        };
        let cut = last
            .lines()
            .take_while(|line| !line.contains("\"privacy_opt_outs\""));
        let cut = cut.collect::<Vec<_>>().join("\n");
        assert!(cut.contains("\"privacy_opt_out_audit\""));
        let target = CutoverDb::from_pool(run.target.pool().clone());
        for file in [&cut, &last] {
            let program = run.program_import(file).await;
            let said = String::from_utf8(program.stderr).unwrap();
            assert!(is_opted_out(&target, GUILD, ANN).await.unwrap(), "{said}");
            capture(&run.target, ANN).await;
            let ann = about(&run.target, ANN).await;
            assert!(!ann.contains_key("event_store"), "{:?}", counts(&ann));
            // Ben is back on the live database, and an older file does not say so.
            let ben = is_opted_out(&target, GUILD, BEN).await.unwrap();
            assert_eq!(ben, older_version, "{said}");
            let named = |member| said.contains(&format!("member_id={member}"));
            assert_eq!(named(BEN), older_version, "{said}");
            assert_eq!(named(ANN), file == &cut, "{said}");
        }
        opt_in(&run.target, ANN).await;
        for file in [&cut, &last] {
            run.import(file).await;
            assert!(!is_opted_out(&target, GUILD, ANN).await.unwrap());
        }
        run.close().await;
    }
}

/// Members with rows, erased members and opted-out members, this many of each.
const MANY: i64 = 200;

/// Count the hashes of every program that runs on this database from now on. This
/// `sha256` has the cost of the built-in one, so the plans are the same.
async fn count_hashes(db: &TestDatabase) {
    sqlx::raw_sql(
        "CREATE FUNCTION public.sha256(bytea) RETURNS bytea
             LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE COST 1
             AS 'BEGIN RETURN pg_catalog.sha256($1); END';
         DO $$ BEGIN
             EXECUTE format('ALTER DATABASE %I SET search_path = public, pg_catalog', current_database());
             EXECUTE format('ALTER DATABASE %I SET track_functions = pl', current_database());
         END $$",
    )
    .execute(db.pool())
    .await
    .unwrap();
}

/// The hashes so far. A program that has ended can still have a session, and that
/// reports its calls before it goes away.
async fn hashes(db: &TestDatabase) -> i64 {
    for _ in 0..500 {
        let programs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND backend_type = 'client backend'
                 AND application_name <> current_database()",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        if programs == 0 {
            return sqlx::query_scalar(
                "SELECT COALESCE(sum(calls), 0)::bigint FROM pg_stat_user_functions
                 WHERE schemaname = 'public' AND funcname = 'sha256'",
            )
            .fetch_one(db.pool())
            .await
            .unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("a program still has a session");
}

/// To find out whom a removal is about, the program compares hashes of members it knows.
/// If it hashed each of them for each removal, a busy machine would hit the statement
/// timeout, and the rollback would stop. Counting does not depend on the machine.
#[tokio::test]
async fn many_removals_do_not_hash_every_member_again() {
    let mut run = Rollback::new().await;
    let joined =
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, idempotency_key)
         SELECT $3, (300000000000000000 + n)::text, $1, clock_timestamp(), 'test', $3 || n
         FROM generate_series(1, $2::bigint) AS n";
    let fill = |sql: &'static str| sqlx::query(sql).bind(GUILD).bind(MANY);
    let live = run.live.pool().clone();
    fill(joined)
        .bind("member_join")
        .execute(&live)
        .await
        .unwrap();
    run.back_up().await;
    fill(joined)
        .bind("member_leave")
        .execute(&live)
        .await
        .unwrap();
    // The first one of the members is erased, and the next one opts out. The others
    // who did that have no rows, and an erased one has only the hash.
    for removals in [
        "INSERT INTO steam_member_erasure_fences (guild_id, member_key, erased_at)
         SELECT $1, sha256(convert_to($1 || ':' || 400000000000000000 + n, 'UTF8')), clock_timestamp()
         FROM generate_series(1, $2::bigint) AS n",
        "INSERT INTO member_erasure_audit (actor)
         SELECT 'test' FROM generate_series(1, $2::bigint) WHERE $1 <> ''",
        "INSERT INTO privacy_opt_out_audit (guild_id, member_id, actor)
         SELECT $1, (500000000000000000 + n)::text, 'test' FROM generate_series(1, $2::bigint) AS n",
        "INSERT INTO privacy_opt_outs
         SELECT guild_id, member_id, opted_out_at FROM privacy_opt_out_audit
         WHERE guild_id = $1 AND $2 > 0",
    ] {
        fill(removals).execute(&live).await.unwrap();
    }
    let [erased, out, stays] = [1, 2, 3].map(|n| (300_000_000_000_000_000_i64 + n).to_string());
    erase(&run.live, &erased).await;
    opt_out(&run.live, GUILD, &out).await;

    count_hashes(&run.live).await;
    count_hashes(&run.target).await;
    let file = run.export().await;
    let mut counted = vec![("export", hashes(&run.live).await)];
    // The second time, the target has the removals too, and looks for them in the file.
    for import in ["first import", "second import"] {
        let before = hashes(&run.target).await;
        let output = run.program_import(&file).await;
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{import}: {said}");
        counted.push((import, hashes(&run.target).await - before));
        for member in [&erased, &out, &stays] {
            let there = about(&run.target, member).await;
            assert_eq!(there, about(&run.live, member).await, "{import}: {member}");
        }
    }
    run.close().await;
    // There are two kinds of removals. Hashing everybody again for each one is `MANY`
    // times `MANY` for a kind, and a few times for everybody is far below that.
    for (step, hashes) in &counted {
        assert!(*hashes >= MANY, "nothing was counted: {step} {counted:?}");
        assert!(*hashes < MANY * MANY / 2, "too many: {step} {counted:?}");
    }
}

/// A global list of 6,000 candidates crossed with 2,000 servers made the first
/// import spill 950 MB and hit the 15 s statement timeout. Only two IDs match.
#[tokio::test]
async fn removals_on_many_servers_hash_only_local_candidates() {
    let mut run = Rollback::new().await;
    let live = run.live.pool().clone();
    sqlx::query(
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, idempotency_key)
         SELECT 'member_join', (300000000000000000 + n)::text,
                ($1::text::bigint + CASE WHEN n <= 2 THEN 0 ELSE n % 2000 END)::text,
                clock_timestamp(), 'test', 'm' || n
         FROM generate_series(1, 6000) AS n",
    )
    .bind(GUILD)
    .execute(&live)
    .await
    .unwrap();
    run.back_up().await;
    erase(&run.live, "300000000000000001").await;
    opt_out(&run.live, GUILD, "300000000000000002").await;
    for sql in [
        "WITH fences AS (
             INSERT INTO steam_member_erasure_fences (guild_id, member_key, erased_at)
             SELECT guild, sha256(convert_to(guild || ':' || 400000000000000000 + n, 'UTF8')),
                    clock_timestamp() + n * interval '1 second'
             FROM (SELECT n, ($1::text::bigint + n)::text AS guild
                   FROM generate_series(1, 1999) AS n) AS spread RETURNING erased_at)
         INSERT INTO member_erasure_audit (actor, erased_at)
         SELECT 'test', erased_at + interval '1 ms' FROM fences",
        "WITH receipts AS (
             INSERT INTO privacy_opt_out_audit (guild_id, member_id, actor)
             SELECT ($1::text::bigint + n)::text, (500000000000000000 + n)::text, 'test'
             FROM generate_series(1, 1999) AS n RETURNING *)
         INSERT INTO privacy_opt_outs SELECT guild_id, member_id, opted_out_at FROM receipts",
    ] {
        sqlx::query(sql).bind(GUILD).execute(&live).await.unwrap();
    }

    count_hashes(&run.live).await;
    count_hashes(&run.target).await;
    let file = run.export().await;
    let exported = hashes(&run.live).await;
    assert!((6000..100_000).contains(&exported), "export: {exported}");
    for expected in ["applied 8001 of 8001 rows", "applied 0 of 8001 rows"] {
        let before = hashes(&run.target).await;
        let output = run.program_import(&file).await;
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && said.contains(expected), "{said}");
        let calls = hashes(&run.target).await - before;
        assert!((6000..100_000).contains(&calls), "{expected}: {calls}");
        let counts: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM events), (SELECT count(*) FROM member_erasure_audit),
                    (SELECT count(*) FROM privacy_opt_outs),
                    (SELECT count(*) FROM events WHERE member_id IN ('300000000000000001', '300000000000000002'))",
        )
        .fetch_one(run.target.pool())
        .await
        .unwrap();
        assert_eq!(counts, (5998, 2000, 2000, 0));
    }
    run.close().await;
}
