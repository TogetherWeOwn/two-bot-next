//! A member can opt out or be erased, and a bot can save its position, while a rollback
//! import runs. None of them may fail, and nothing that a removal covers may be left.

use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

use sqlx::PgPool;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::db::CutoverDb;
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::privacy::opt_out_member;
use two_bot_cutover::rollback_import::{apply_import, ImportRow};
use two_bot_testsupport::TestDatabase;

const GUILD: &str = "1545644954272137297";
/// The file has one row of the member in each of these.
const ACTIVITY: [&str; 3] = ["community_facts", "events", "xp_awards"];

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

/// Rows that an export can have of the member. The database does not keep them.
async fn activity(pool: &PgPool, member: &str) -> Vec<ImportRow> {
    let mut tx = pool.begin().await.unwrap();
    let mut rows = Vec::new();
    for (table, values) in ACTIVITY.into_iter().zip([
        "(guild_id, actor_id, idempotency_key, event_type, source_event_id, occurred_at, source,
          classifier_version, classification, matched_rule)
         VALUES ($1, $2, $2, 'member_joined', '1', '2026-10-01T00:00:00Z', 'test', '1', 'eligible_human', '1')",
        "(guild_id, member_id, idempotency_key, event_type, occurred_at, source)
         VALUES ($1, $2, $2, 'member_join', '2026-10-01', 'test')",
        "(guild_id, member_id, source, xp, occurred_at) VALUES ($1, $2, 'message', 5, '2026-10-01')",
    ]) {
        let insert = format!("INSERT INTO {table} {values} RETURNING to_jsonb({table}.*)");
        let row = sqlx::query_scalar(sqlx::AssertSqlSafe(insert))
            .bind(GUILD)
            .bind(member)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let table = table.to_owned();
        rows.push(ImportRow { table, row });
    }
    tx.rollback().await.unwrap();
    rows
}

/// The receipt of an opt-out that this database does not know, although it has a row of
/// the member. So the import repeats the opt-out.
async fn unknown_opt_out(pool: &PgPool, member: &str) -> ImportRow {
    sqlx::query("INSERT INTO members (guild_id, member_id) VALUES ($1, $2)")
        .bind(GUILD)
        .bind(member)
        .execute(pool)
        .await
        .unwrap();
    let row = serde_json::json!({"id": member.parse::<i64>().unwrap(), "guild_id": GUILD,
        "member_id": member, "actor": "test", "opted_out_at": "2099-01-01T00:00:00Z"});
    let table = "privacy_opt_out_audit".to_owned();
    ImportRow { table, row }
}

async fn rows_about(pool: &PgPool, table: &str, member: &str) -> i64 {
    let sql = format!("SELECT count(*) FROM {table} AS t WHERE strpos(to_jsonb(t)::text, $1) > 0");
    let rows = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(member);
    rows.fetch_one(pool).await.unwrap()
}

/// Wait until this many transactions wait for a table, or until `ended` says that the last
/// one did not need to.
async fn stopped(pool: &PgPool, expected: i64, ended: impl Fn() -> bool) {
    for _ in 0..1000 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT pid) FROM pg_locks WHERE locktype = 'relation' AND NOT granted
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting >= expected || ended() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    panic!("nothing waits for the tables");
}

/// Start one and then the other while the table `gate` is taken, so that each gets as far
/// as it can. Then free the table.
async fn in_order<A: Send + 'static, B: Send + 'static>(
    pool: &PgPool,
    gate: &str,
    one: impl Future<Output = A> + Send + 'static,
    other: impl Future<Output = B> + Send + 'static,
) -> (A, B) {
    let mut taken = pool.begin().await.unwrap();
    let lock = format!("LOCK TABLE {gate} IN SHARE ROW EXCLUSIVE MODE");
    sqlx::query(sqlx::AssertSqlSafe(lock))
        .execute(&mut *taken)
        .await
        .unwrap();
    let one = tokio::spawn(one);
    stopped(pool, 1, || one.is_finished()).await;
    let waiting = i64::from(!one.is_finished());
    let other = tokio::spawn(other);
    stopped(pool, waiting + 1, || other.is_finished()).await;
    taken.commit().await.unwrap();
    (one.await.unwrap(), other.await.unwrap())
}

#[tokio::test]
async fn a_removal_during_an_import_succeeds_and_leaves_nothing() {
    let db = database().await;
    let pool = db.pool();
    let mut problems = Vec::new();
    let mut winners = BTreeSet::new();
    let mut member = 200_000_000_000_000_000_i64;
    for gate in [
        "community_facts",
        "event_store",
        "events",
        "members",
        "privacy_opt_out_audit",
        "privacy_opt_outs",
        "xp_awards",
    ] {
        for (opt_out, first, repeats) in [true, false].into_iter().flat_map(|opt_out| {
            [(true, false), (false, false), (true, true), (false, true)]
                .map(|(first, repeats)| (opt_out, first, repeats))
        }) {
            let case = format!(
                "{} {} an import{}, {gate} taken",
                if opt_out { "opt-out" } else { "erasure" },
                if first { "before" } else { "after" },
                if repeats { " that repeats one" } else { "" },
            );
            member += 2;
            let (id, other) = (member.to_string(), (member + 1).to_string());
            let mut rows = activity(pool, &id).await;
            if repeats {
                rows.push(unknown_opt_out(pool, &other).await);
            }
            let import = {
                let pool = pool.clone();
                async move { apply_import(&pool, &rows).await }
            };
            let removal = {
                let (pool, id) = (pool.clone(), id.clone());
                async move {
                    if opt_out {
                        let db = CutoverDb::from_pool(pool);
                        opt_out_member(&db, GUILD, &id, "test").await
                    } else {
                        let mode = ErasureMode::Execute { actor: "test" };
                        erase_member(&pool, GUILD, &id, mode).await
                    }
                }
            };
            let (removal, import) = if first {
                in_order(pool, gate, removal, import).await
            } else {
                let (import, removal) = in_order(pool, gate, import, removal).await;
                (removal, import)
            };
            let deleted = match &removal {
                Err(error) => {
                    problems.push(format!("{case}: the removal failed: {error:?}"));
                    continue;
                }
                Ok(counts) => counts
                    .iter()
                    .filter(|count| ACTIVITY.contains(&&*count.table))
                    .map(|count| count.rows as u64)
                    .sum::<u64>(),
            };
            match &import {
                Err(error) => problems.push(format!("{case}: the import failed: {error:?}")),
                Ok(outcome) => {
                    let of_member = outcome
                        .per_table
                        .iter()
                        .filter(|entry| ACTIVITY.contains(&&*entry.table));
                    let found = of_member.fold((0, 0, 0), |(inserted, left_out, other), entry| {
                        (
                            inserted + entry.inserted,
                            left_out + entry.left_out,
                            other + entry.skipped + entry.divergent,
                        )
                    });
                    // Whichever got the tables first. The other one saw all that it did.
                    if ![(0, (0, 3, 0)), (3, (3, 0, 0))].contains(&(deleted, found)) {
                        problems.push(format!(
                            "{case}: {deleted} rows deleted; inserted, left out and other rows are {found:?}"
                        ));
                    }
                    winners.insert(deleted);
                }
            }
            let mut left = Vec::new();
            for table in ACTIVITY {
                if rows_about(pool, table, &id).await > 0 {
                    left.push(table);
                }
            }
            if !left.is_empty() {
                problems.push(format!("{case}: rows left in {left:?}"));
            }
        }
    }
    db.close().await.unwrap();
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
    assert_eq!(winners.len(), 2, "always the same one was first");
}

/// Not on the way of a rollback, but nothing stops the bot from being there.
#[tokio::test]
async fn a_bot_that_saves_during_an_import_does_not_fail() {
    let db = database().await;
    let pool = db.pool();
    let mut problems = Vec::new();
    let mut n = 0;
    for gate in ["event_store", "events", "members", "gateway_sessions"] {
        for first in [true, false] {
            n += 1;
            let member = (200_000_000_000_000_000_i64 + n * 2).to_string();
            let mut rows = activity(pool, &member).await;
            let other = (200_000_000_000_000_001_i64 + n * 2).to_string();
            rows.push(unknown_opt_out(pool, &other).await);
            let import = {
                let pool = pool.clone();
                async move { apply_import(&pool, &rows).await.map(|_| ()) }
            };
            let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
            let session = GatewaySession {
                session_id: "session".into(),
                sequence: n as u64,
                resume_url: "wss://gateway.discord.gg".into(),
                updated_at_ms: 1_790_000_000_000,
            };
            let save = async move { store.commit_activity(&session, Vec::new()).await };
            let (save, import) = if first {
                in_order(pool, gate, save, import).await
            } else {
                let (import, save) = in_order(pool, gate, import, save).await;
                (save, import)
            };
            let case = format!(
                "save {} an import, {gate} taken",
                if first { "before" } else { "after" }
            );
            if let Err(error) = save {
                problems.push(format!("{case}: the save failed: {error:?}"));
            }
            if let Err(error) = import {
                problems.push(format!("{case}: the import failed: {error:?}"));
            }
        }
    }
    db.close().await.unwrap();
    assert!(
        problems.is_empty(),
        "{} problems:\n{}",
        problems.len(),
        problems.join("\n")
    );
}
