//! Two processes that share one database record a member's first, second and
//! third message, whichever process handles which message, and in whichever
//! order the messages are stored (#3507).
//!
//! Each process has its own pool, session and in-memory milestones, as two
//! containers do while a deploy replaces one with the other. Message N is sent
//! in second N, in channel N.
//!
//! Discord may refuse to resume the session of the old bot. Then both have one, and some
//! messages reach only one of them. Both save those. If the new bot resumes the session,
//! only the bot that saved last can save again (#3486). In the tests that are not about
//! that, each save takes the checkpoint as it finds it, so what a process remembers can
//! be older than what is stored.

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use two_bot_core::backup::dump::end_stay_proofs;
use two_bot_core::gateway_funnel::{FunnelBatch, GatewayFunnelBuffer};
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::{ChannelClass, EventType, FunnelEvent, FunnelHandlers, MessageInput};
use two_bot_cutover::db::CutoverDb;
use two_bot_cutover::gateway_session::{FunnelDispatch, GatewayJob, GatewaySessionStore};
use two_bot_cutover::member_erasure::{erase_member, ErasureMode};
use two_bot_cutover::{record_earliest, FunnelWrite, STATEMENT_TIMEOUT_MS};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1_545_644_954_272_137_297;
const BOT_MEMBER: u64 = 123_456_789_012_345_679;
const RUNGS: [&str; 3] = ["first_message", "second_message", "third_message"];

/// Both ways the gateway commits a message: alone, and with other writes.
#[derive(Clone, Copy, Debug)]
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
        let store = GatewaySessionStore::new(pool.clone(), GUILD.to_string(), 0);
        let buffer = GatewayFunnelBuffer::from_milestones(store.milestones().await.unwrap());
        Self {
            handlers: FunnelHandlers::new(buffer, None, None),
            store,
            session,
            sequence: 0,
        }
    }

    /// Everything up to the commit: the process picks a milestone from memory.
    fn receive(&mut self, member: u64, message: u32) -> FunnelDispatch {
        self.handlers.on_message(MessageInput {
            guild_id: GUILD,
            member_id: member,
            is_bot: false,
            message_id: None,
            webhook_id: None,
            is_staff_automation: false,
            channel_id: u64::from(message),
            channel_class: ChannelClass::Human,
            capture_only: false,
            occurred_at: Some(format!("2026-10-13T00:00:{message:02}.000Z")),
            content_length: None,
            has_embed_or_attachment: false,
        });
        self.sequence += 1;
        FunnelDispatch {
            session: GatewaySession {
                session_id: self.session.into(),
                sequence: self.sequence,
                resume_url: "wss://gateway-us-east1-b.discord.gg".into(),
                updated_at_ms: 1_760_000_000_000,
            },
            batch: self.handlers.store().take_batch(),
        }
    }

    async fn commit(&self, write: FunnelDispatch, path: Path) {
        save(&self.any_checkpoint(), write, path)
            .await
            .expect("gateway commit");
    }

    /// A store that takes the checkpoint as it finds it.
    fn any_checkpoint(&self) -> GatewaySessionStore {
        GatewaySessionStore::new(self.store.pool().clone(), GUILD.to_string(), 0)
    }

    /// The process ends, and another one starts as the bot does: first it reads the
    /// checkpoint, then the milestones. It knows nothing that was not saved. Discord
    /// goes on with the numbers of the session.
    async fn start_again(&mut self) {
        let store = self.any_checkpoint();
        store.load_for_boot().await.unwrap();
        *self = Self {
            store,
            sequence: self.sequence,
            ..Self::start(self.store.pool(), self.session).await
        };
    }

    async fn message(&mut self, member: u64, message: u32, path: Path) {
        let write = self.receive(member, message);
        self.commit(write, path).await;
    }
}

async fn save(
    store: &GatewaySessionStore,
    mut write: FunnelDispatch,
    path: Path,
) -> Result<(), sqlx::Error> {
    if let Path::Full = path {
        write.batch.bots.push((GUILD, BOT_MEMBER));
    }
    store.commit_dispatch(&write.session, write.batch).await?;
    Ok(())
}

async fn database() -> Option<(TestDatabase, PgPool)> {
    let Ok(base_url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the shared milestones database"
        );
        eprintln!("SKIP shared milestones: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let db = TestDatabase::create(&base_url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated database");
    // Production runs both migration chains; the rollback journal is in this one.
    two_bot_store::migrate(db.pool())
        .await
        .expect("store migrations");
    let second = db.independent_pool().await.expect("second process pool");
    Some((db, second))
}

async fn close(db: TestDatabase, second: PgPool) {
    second.close().await;
    db.close().await.expect("drop only the owned test database");
}

/// The member's milestones, each with its message's second and channel.
async fn milestones(pool: &PgPool, member: u64) -> Vec<(String, i32, String)> {
    sqlx::query_as(
        "SELECT event_type, extract(second FROM occurred_at)::int, source FROM events
         WHERE guild_id = $1 AND member_id = $2 AND event_type LIKE '%_message'
         ORDER BY array_position($3, event_type)",
    )
    .bind(GUILD.to_string())
    .bind(member.to_string())
    .bind(RUNGS.map(str::to_owned).to_vec())
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Milestones that hold these messages, first to third.
fn ladder(messages: &[i32]) -> Vec<(String, i32, String)> {
    RUNGS
        .iter()
        .zip(messages)
        .map(|(rung, message)| ((*rung).to_owned(), *message, format!("channel:{message}")))
        .collect()
}

/// The member row: first and third message, and last activity.
async fn projection(pool: &PgPool, member: u64) -> (Option<i32>, Option<i32>, Option<i32>) {
    sqlx::query_as(
        "SELECT extract(second FROM first_message_at)::int, extract(second FROM third_message_at)::int,
                extract(second FROM last_active_at)::int
         FROM members WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(GUILD.to_string())
    .bind(member.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// All 24 orders of four messages.
fn orders() -> Vec<[u32; 4]> {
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

#[tokio::test]
async fn any_split_and_any_order_keep_the_first_three_messages() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut old = Process::start(db.pool(), "old").await;
    let mut new = Process::start(&second, "new").await;
    let mut member = 1_000;
    for path in PATHS {
        for order in orders() {
            for split in 0..16_u32 {
                member += 1;
                for message in order {
                    let process = if split >> (message - 1) & 1 == 0 {
                        &mut old
                    } else {
                        &mut new
                    };
                    process.message(member, message, path).await;
                }
                let case = format!("{path:?}, order {order:?}, split {split:04b}");
                assert_eq!(
                    milestones(db.pool(), member).await,
                    ladder(&[1, 2, 3]),
                    "{case}"
                );
                assert_eq!(
                    projection(db.pool(), member).await,
                    (Some(1), Some(3), Some(4)),
                    "{case}"
                );
            }
        }
    }
    close(db, second).await;
}

#[tokio::test]
async fn commits_in_the_wrong_order_keep_the_order_of_the_messages() {
    let Some((db, second)) = database().await else {
        return;
    };
    for path in PATHS {
        let member = 2_000 + path as u64;
        let mut old = Process::start(db.pool(), "old").await;
        let mut new = Process::start(&second, "new").await;
        // Both have read their message before either commits.
        let first = old.receive(member, 1);
        let later = new.receive(member, 2);
        new.commit(later, path).await;
        assert_eq!(milestones(db.pool(), member).await, ladder(&[2]));
        old.commit(first, path).await;
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2]));
        assert_eq!(
            projection(db.pool(), member).await,
            (Some(1), None, Some(2))
        );
    }
    close(db, second).await;
}

#[tokio::test]
async fn a_third_message_after_the_fourth_takes_its_place() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut member = 3_000;
    for path in PATHS {
        // The late message reaches the process that handled the first two, the
        // one that handled the fourth, or one that started after all three.
        for receiver in 0..3 {
            member += 1;
            let mut old = Process::start(db.pool(), "old").await;
            let mut new = Process::start(&second, "new").await;
            old.message(member, 1, path).await;
            old.message(member, 2, path).await;
            new.message(member, 4, path).await;
            assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2, 4]));
            let mut restarted = Process::start(&second, "restarted").await;
            let mut processes = [old, new, restarted];
            processes[receiver].message(member, 3, path).await;
            let case = format!("{path:?}, receiver {receiver}");
            for repeat in 0..5 {
                assert_eq!(
                    milestones(db.pool(), member).await,
                    ladder(&[1, 2, 3]),
                    "{case}, repeat {repeat}"
                );
                assert_eq!(
                    projection(db.pool(), member).await,
                    (Some(1), Some(3), Some(4)),
                    "{case}, repeat {repeat}"
                );
                // Every message again, newest first, to every process.
                if let 1..=4 = repeat {
                    for process in &mut processes {
                        process.message(member, 5 - repeat, path).await;
                    }
                }
            }
            restarted = Process::start(db.pool(), "restarted again").await;
            restarted.message(member, 5, path).await;
            assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2, 3]));
        }
    }
    // One journal entry for each insert, and one for each move, not for repeats.
    let journaled: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT events.event_type, journal.op, count(*) FROM events
         JOIN rollback_journal AS journal
           ON journal.table_name = 'events' AND journal.row_identity = events.id::text
         GROUP BY 1, 2 ORDER BY 1, 2",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let entry = |rung: &str, op: &str| (rung.to_owned(), op.to_owned(), 6);
    assert_eq!(
        journaled,
        [
            entry("first_message", "insert"),
            entry("second_message", "insert"),
            entry("third_message", "insert"),
            entry("third_message", "update"),
        ]
    );
    close(db, second).await;
}

#[tokio::test]
async fn a_message_both_processes_handle_counts_once() {
    let Some((db, second)) = database().await else {
        return;
    };
    for path in PATHS {
        let member = 4_000 + path as u64;
        let mut old = Process::start(db.pool(), "old").await;
        let mut new = Process::start(&second, "new").await;
        for message in [1, 2] {
            old.message(member, message, path).await;
            new.message(member, message, path).await;
        }
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2]));

        // A process that never saw the first two gets them again, newest first.
        let mut blank = Process::start(&second, "blank").await;
        blank.handlers = FunnelHandlers::new(GatewayFunnelBuffer::default(), None, None);
        blank.message(member, 2, path).await;
        blank.message(member, 1, path).await;
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2]));
    }
    close(db, second).await;
}

#[tokio::test]
async fn commits_at_the_same_moment_keep_the_first_three_messages() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut old = Process::start(db.pool(), "old").await;
    let mut new = Process::start(&second, "new").await;
    for round in 0..40_u64 {
        let (left, right) = match round % 4 {
            0 => (Path::Funnel, Path::Funnel),
            1 => (Path::Funnel, Path::Full),
            2 => (Path::Full, Path::Funnel),
            _ => (Path::Full, Path::Full),
        };
        let member = 5_000 + round;
        for (to_old, to_new) in [(1, 2), (3, 4)] {
            let (one, other) = (old.receive(member, to_old), new.receive(member, to_new));
            tokio::join!(old.commit(one, left), new.commit(other, right));
        }
        assert_eq!(
            milestones(db.pool(), member).await,
            ladder(&[1, 2, 3]),
            "round {round}"
        );
    }
    close(db, second).await;
}

/// Both processes run, and each has read the checkpoint. The new one resumes the session
/// of the old one, so Discord counts on in it.
async fn one_session(old: &PgPool, new: &PgPool) -> [Process; 2] {
    let mut before = Process::start(old, "session").await;
    before.message(1, 1, Path::Funnel).await;
    let mut bots = [
        Process::start(old, "session").await,
        Process::start(new, "session").await,
    ];
    for bot in &mut bots {
        bot.start_again().await;
    }
    bots
}

/// All that a save can change.
async fn stored(pool: &PgPool) -> String {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(to_jsonb(row) ORDER BY id) FROM events AS row),
            (SELECT jsonb_agg(to_jsonb(row) ORDER BY member_id) FROM members AS row),
            (SELECT jsonb_agg(to_jsonb(row) ORDER BY id) FROM rollback_journal AS row),
            (SELECT jsonb_agg(to_jsonb(row) ORDER BY family) FROM backfill_cursors AS row),
            (SELECT jsonb_agg(to_jsonb(row)) FROM gateway_sessions AS row))::text",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn assert_refused(result: Result<(), sqlx::Error>, case: &str) {
    let error = result.expect_err(case).to_string();
    assert!(error.contains("checkpoint unchanged"), "{case}: {error}");
}

/// Once the other process has saved in the session, this one is refused and saves
/// nothing. It ends, resumes the session and gets its message again.
#[tokio::test]
async fn a_refused_process_loses_no_message_once_it_starts_again() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut bots = one_session(db.pool(), &second).await;
    let (mut last, mut member, mut number) = (None, 1_000, 1);
    for path in PATHS {
        for order in orders() {
            member += 1;
            // Every split of the four messages comes up in some order.
            let split = member % 16;
            let case = format!("{path:?}, order {order:?}, split {split:04b}");
            for message in order {
                let bot = (split >> (message - 1) & 1) as usize;
                bots[bot].sequence = number;
                number += 1;
                let write = bots[bot].receive(member, message);
                if last.is_none_or(|last| last == bot) {
                    save(&bots[bot].store, write, path).await.unwrap();
                } else {
                    let before = stored(db.pool()).await;
                    assert_refused(save(&bots[bot].store, write, path).await, &case);
                    assert_eq!(stored(db.pool()).await, before, "{case}");
                    bots[bot].start_again().await;
                    bots[bot].sequence = number - 1;
                    let again = bots[bot].receive(member, message);
                    save(&bots[bot].store, again, path).await.unwrap();
                }
                last = Some(bot);
            }
            assert_eq!(
                milestones(db.pool(), member).await,
                ladder(&[1, 2, 3]),
                "{case}"
            );
            assert_eq!(
                projection(db.pool(), member).await,
                (Some(1), Some(3), Some(4)),
                "{case}"
            );
        }
    }
    close(db, second).await;
}

/// Both save at the same moment. One of them is refused, whichever comes first.
#[tokio::test]
async fn only_one_of_two_saves_at_the_same_moment_is_kept() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut bots = one_session(db.pool(), &second).await;
    let mut number = 1;
    for round in 0..40_u64 {
        let member = 5_000 + round;
        let path = PATHS[(round % 2) as usize];
        for pair in [[1, 2], [4, 3]] {
            let case = format!("round {round}, {pair:?}");
            // Neither has seen a save of the other one since it started.
            for bot in &mut bots {
                bot.start_again().await;
            }
            let [one, other] = [0, 1].map(|bot| {
                bots[bot].sequence = number;
                bots[bot].receive(member, pair[bot])
            });
            number += 1;
            let (one, other) = tokio::join!(
                save(&bots[0].store, one, path),
                save(&bots[1].store, other, path)
            );
            let (refused, result) = match one {
                Ok(()) => (1, other),
                Err(_) => (0, other.and(one)),
            };
            assert_refused(result, &case);
            let kept = pair[1 - refused];
            let messages: Vec<i32> = milestones(db.pool(), member)
                .await
                .into_iter()
                .map(|(_, second, _)| second)
                .collect();
            assert!(messages.contains(&(kept as i32)), "{case}: {messages:?}");
            assert!(
                !messages.contains(&(pair[refused] as i32)),
                "{case}: {messages:?}"
            );
            bots[refused].start_again().await;
            bots[refused].sequence = number;
            number += 1;
            let again = bots[refused].receive(member, pair[refused]);
            save(&bots[refused].store, again, path).await.unwrap();
        }
        assert_eq!(
            milestones(db.pool(), member).await,
            ladder(&[1, 2, 3]),
            "round {round}"
        );
    }
    close(db, second).await;
}

#[tokio::test]
async fn one_group_carries_several_messages_of_one_member() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut old = Process::start(db.pool(), "old").await;
    let mut new = Process::start(&second, "new").await;
    for (member, stored, group) in [
        (6_000, 1, [2, 3, 4, 5]),
        (6_001, 1, [5, 4, 3, 2]),
        (6_002, 4, [5, 3, 1, 2]),
        (6_003, 3, [4, 2, 5, 1]),
    ] {
        old.message(member, stored, Path::Funnel).await;
        let group = group
            .map(|message| new.receive(member, message))
            .into_iter()
            .collect();
        let store = new.any_checkpoint();
        store.commit_funnel_group(group).await.unwrap();
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2, 3]));
        assert_eq!(
            projection(db.pool(), member).await,
            (Some(1), Some(3), Some(5))
        );
    }
    close(db, second).await;
}

/// Somebody holds a lock that every journal entry needs. The commit stays within
/// its five seconds, and the late messages wait.
#[tokio::test]
async fn a_stuck_journal_does_not_hold_up_late_messages() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut old = Process::start(db.pool(), "old").await;
    let members = [9_000, 9_001, 9_002, 9_003];
    for member in members {
        for message in [1, 2, 4] {
            old.message(member, message, Path::Funnel).await;
        }
    }
    let mut stuck = second.begin().await.unwrap();
    let held =
        sqlx::query("SELECT FROM rollback_watermarks WHERE table_name = 'events' FOR UPDATE")
            .execute(&mut *stuck)
            .await
            .unwrap();
    assert_eq!(held.rows_affected(), 1);
    let group = members.map(|member| old.receive(member, 3));
    let deadline = std::time::Duration::from_secs(5);
    tokio::time::timeout(deadline, old.store.commit_funnel_group(group.into()))
        .await
        .expect("the bot stops after five seconds")
        .unwrap();
    assert_eq!(old.store.settle_late_messages().await.unwrap(), 4);
    for member in members {
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2, 4]));
    }
    stuck.rollback().await.unwrap();
    assert_eq!(old.store.settle_late_messages().await.unwrap(), 0);
    for member in members {
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2, 3]));
    }
    close(db, second).await;
}

/// The message moves the second milestone, and the third is new. Somebody holds the member's
/// row, which only the third needs. Every save of the bot waits for this, so it gives up.
#[tokio::test]
async fn a_held_member_does_not_hold_up_the_bot_after_a_move() {
    let Some((db, second)) = database().await else {
        return;
    };
    let member = 9_100;
    let mut bot = Process::start(db.pool(), "bot").await;
    for message in [1, 3] {
        bot.message(member, message, Path::Funnel).await;
    }
    let mut stuck = second.begin().await.unwrap();
    sqlx::query("SELECT FROM rollback_watermarks WHERE table_name = 'events' FOR UPDATE")
        .execute(&mut *stuck)
        .await
        .unwrap();
    let short = std::time::Duration::from_secs(5);
    tokio::time::timeout(short, bot.message(member, 2, Path::Funnel))
        .await
        .expect("a save does not wait for the journal");
    stuck.rollback().await.unwrap();
    assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 3]));

    let mut stuck = second.begin().await.unwrap();
    let held = sqlx::query("SELECT FROM members WHERE member_id = $1 FOR UPDATE")
        .bind(member.to_string())
        .execute(&mut *stuck)
        .await
        .unwrap();
    assert_eq!(held.rows_affected(), 1);
    let short = std::time::Duration::from_secs(3);
    tokio::time::timeout(short, bot.store.settle_late_messages())
        .await
        .expect("a save would wait just as long")
        .expect_err("the member is held");
    stuck.rollback().await.unwrap();
    assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 3]));
    assert_eq!(bot.store.settle_late_messages().await.unwrap(), 0);
    assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2, 3]));
    close(db, second).await;
}

/// Somebody else holds one of the member's milestones for a long time. The bot saves the
/// rest within its five seconds, and only this member's message waits.
#[tokio::test]
async fn a_held_milestone_does_not_hold_up_the_bot() {
    let Some((db, second)) = database().await else {
        return;
    };
    let short = std::time::Duration::from_secs(5);
    for path in PATHS {
        let [member, other] = [9_200, 9_300].map(|member| member + path as u64);
        let mut bot = Process::start(db.pool(), "bot").await;
        for message in [1, 3] {
            bot.message(member, message, path).await;
        }
        let mut stuck = second.begin().await.unwrap();
        let held = sqlx::query(
            "SELECT FROM events WHERE member_id = $1 AND event_type = 'second_message' FOR UPDATE",
        )
        .bind(member.to_string())
        .execute(&mut *stuck)
        .await
        .unwrap();
        assert_eq!(held.rows_affected(), 1);
        for (member, message) in [(member, 4), (other, 5)] {
            let write = bot.receive(member, message);
            tokio::time::timeout(short, bot.commit(write, path))
                .await
                .unwrap_or_else(|_| panic!("{path:?}: the bot stops after five seconds"));
        }
        let store = bot.any_checkpoint();
        let saved = store.load().await.unwrap().unwrap();
        assert_eq!(saved.sequence, bot.sequence, "{path:?}");
        assert_eq!(milestones(db.pool(), other).await, ladder(&[5]), "{path:?}");
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 3]));
        let left = tokio::time::timeout(short, store.settle_late_messages()).await;
        assert_eq!(left.expect("a save waits as long").unwrap(), 1, "{path:?}");

        stuck.rollback().await.unwrap();
        assert_eq!(store.settle_late_messages().await.unwrap(), 0, "{path:?}");
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 3, 4]));
        sqlx::query("DELETE FROM gateway_sessions")
            .execute(db.pool())
            .await
            .unwrap();
    }
    close(db, second).await;
}

/// The backfill found the member's first message, and its journal entry waits. Meanwhile it
/// holds that milestone and the member. It gives way before the bot's five seconds are over.
#[tokio::test]
async fn a_backfill_that_waits_does_not_hold_up_the_bot() {
    let Some((db, second)) = database().await else {
        return;
    };
    // The backfill has more time for a statement than the bot.
    let limit = format!("{STATEMENT_TIMEOUT_MS}ms");
    let options = PgConnectOptions::clone(&second.connect_options());
    let patient = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.options([("statement_timeout", limit)]))
        .await
        .unwrap();
    let short = std::time::Duration::from_secs(5);
    for path in PATHS {
        let member = 9_400 + path as u64;
        let mut bot = Process::start(db.pool(), "bot").await;
        for message in [2, 3] {
            bot.message(member, message, path).await;
        }
        let mut stuck = second.begin().await.unwrap();
        sqlx::query("SELECT FROM rollback_watermarks WHERE table_name = 'events' FOR UPDATE")
            .execute(&mut *stuck)
            .await
            .unwrap();
        let backfill = CutoverDb::from_pool(patient.clone());
        let found = FunnelWrite {
            member_id: Some(member.to_string()),
            guild_id: GUILD.to_string(),
            event_type: "first_message".into(),
            occurred_at: "2026-10-13T00:00:01.000Z".into(),
            source: "channel:1".into(),
            metadata: None,
        };
        let waits = tokio::spawn({
            let (backfill, found) = (backfill.clone(), found.clone());
            async move { record_earliest(&backfill, &found).await }
        });
        waiting(db.pool(), 1).await;
        let write = bot.receive(member, 4);
        tokio::time::timeout(short, bot.commit(write, path))
            .await
            .unwrap_or_else(|_| panic!("{path:?}: the bot stops after five seconds"));
        let store = bot.any_checkpoint();
        let saved = store.load().await.unwrap().unwrap();
        assert_eq!(saved.sequence, bot.sequence, "{path:?}");

        waits.await.unwrap().expect_err("it gave way");
        stuck.rollback().await.unwrap();
        // An operator starts it again.
        record_earliest(&backfill, &found).await.unwrap();
        assert_eq!(store.settle_late_messages().await.unwrap(), 0, "{path:?}");
        assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 3, 4]));
        sqlx::query("DELETE FROM gateway_sessions")
            .execute(db.pool())
            .await
            .unwrap();
    }
    patient.close().await;
    close(db, second).await;
}

/// Both bots get a member's message, and one has stored it. The backfill now gives that
/// milestone to an earlier message, and has not committed when the other bot saves.
#[tokio::test]
async fn a_message_that_comes_again_outlasts_a_backfill() {
    let Some((db, second)) = database().await else {
        return;
    };
    for path in PATHS {
        for backfilled in [true, false] {
            let case = format!("{path:?}, the backfill commits: {backfilled}");
            let member = 9_500 + 10 * path as u64 + u64::from(backfilled);
            let mut old = Process::start(db.pool(), "bot").await;
            let mut new = Process::start(&second, "bot").await;
            old.message(member, 2, path).await;
            let mut backfill = second.begin().await.unwrap();
            let moved = sqlx::query(
                "UPDATE events SET occurred_at = '2026-10-13T00:00:01Z', source = 'channel:1'
                 WHERE member_id = $1 AND event_type = 'first_message'",
            )
            .bind(member.to_string())
            .execute(&mut *backfill)
            .await
            .unwrap();
            assert_eq!(moved.rows_affected(), 1);
            new.sequence = old.sequence;
            let write = new.receive(member, 2);
            let short = std::time::Duration::from_secs(5);
            tokio::time::timeout(short, new.commit(write, path))
                .await
                .unwrap_or_else(|_| panic!("{case}: the bot stops after five seconds"));
            let store = new.any_checkpoint();
            assert_eq!(store.settle_late_messages().await.unwrap(), 1, "{case}");
            let wanted: &[i32] = if backfilled {
                backfill.commit().await.unwrap();
                &[1, 2]
            } else {
                backfill.rollback().await.unwrap();
                &[2]
            };
            assert_eq!(store.settle_late_messages().await.unwrap(), 0, "{case}");
            assert_eq!(
                milestones(db.pool(), member).await,
                ladder(wanted),
                "{case}"
            );
            sqlx::query("DELETE FROM gateway_sessions")
                .execute(db.pool())
                .await
                .unwrap();
        }
    }
    close(db, second).await;
}

#[tokio::test]
async fn a_late_message_respects_an_opt_out_and_a_disabled_guild() {
    let Some((db, second)) = database().await else {
        return;
    };
    let run = |sql: &'static str| sqlx::query(sql).execute(db.pool());
    for path in PATHS {
        let member = 7_000 + path as u64;
        let mut old = Process::start(db.pool(), "old").await;
        let mut new = Process::start(&second, "new").await;
        for message in [2, 3, 4] {
            old.message(member, message, path).await;
        }

        run(
            "INSERT INTO guild_analytics_settings (guild_id, activity_enabled)
             VALUES ('1545644954272137297', FALSE)",
        )
        .await
        .unwrap();
        new.message(member, 1, path).await;
        assert_eq!(milestones(db.pool(), member).await, ladder(&[2, 3, 4]));
        assert_eq!(
            projection(db.pool(), member).await,
            (Some(2), Some(4), Some(4))
        );
        // Nor does one that waits since before the guild turned activity off.
        run("INSERT INTO backfill_cursors (family, cursor)
             SELECT 'late-message:1545644954272137297:' || max(id) || ':1791849601000', 'channel:1' FROM events")
        .await
        .unwrap();
        assert_eq!(old.store.settle_late_messages().await.unwrap(), 0);
        assert_eq!(milestones(db.pool(), member).await, ladder(&[2, 3, 4]));
        run("DELETE FROM guild_analytics_settings").await.unwrap();

        // The rows are still there: the message must not change them.
        run("INSERT INTO privacy_opt_outs (guild_id, member_id)
             SELECT DISTINCT guild_id, member_id FROM events WHERE member_id LIKE '700_'")
        .await
        .unwrap();
        old.message(member, 1, path).await;
        assert_eq!(milestones(db.pool(), member).await, ladder(&[2, 3, 4]));

        // The rows are gone: the message must not bring any back.
        run("DELETE FROM events WHERE member_id LIKE '700_'")
            .await
            .unwrap();
        let mut restarted = Process::start(&second, "restarted").await;
        restarted.message(member, 1, path).await;
        assert_eq!(milestones(db.pool(), member).await, []);
        run("DELETE FROM privacy_opt_outs").await.unwrap();
    }
    close(db, second).await;
}

#[tokio::test]
async fn a_dispatch_that_was_applied_before_takes_no_milestone() {
    let Some((db, second)) = database().await else {
        return;
    };
    let run = |sql: &'static str| sqlx::query(sql).execute(db.pool());
    let member = 8_000;
    run("INSERT INTO privacy_opt_outs (guild_id, member_id)
         VALUES ('1545644954272137297', '8000')")
    .await
    .unwrap();
    let mut old = Process::start(db.pool(), "resumed").await;
    old.message(member, 1, Path::Funnel).await;
    run("DELETE FROM privacy_opt_outs").await.unwrap();

    // The next process resumes the session and gets the last dispatch again.
    let mut new = Process::start(&second, "resumed").await;
    let group = [1, 2, 3].map(|message| new.receive(member, message));
    new.store.commit_funnel_group(group.into()).await.unwrap();
    assert_eq!(milestones(db.pool(), member).await, ladder(&[2, 3]));
    close(db, second).await;
}

/// The old bot runs and saves. The new one starts, and Discord refuses to resume the
/// session. It has no session of its own yet.
async fn refused(old: &PgPool, new: &PgPool) -> [Process; 2] {
    let first = Process::start(old, "old").await;
    first.store.load_for_boot().await.unwrap();
    let mut bots = [first, Process::start(new, "new").await];
    let write = bots[0].receive(1, 1);
    save(&bots[0].store, write, Path::Funnel).await.unwrap();
    assert!(bots[1].store.load_for_boot().await.unwrap().0.is_some());
    bots[1].store.session_ended().await.unwrap();
    assert!(bots[1].store.load().await.unwrap().is_none());
    bots
}

/// The first thing that Discord sends in a new session. It is about no member.
async fn begin(bot: &mut Process) {
    let mut ready = bot.receive(1, 1);
    ready.batch = FunnelBatch::default();
    save(&bot.store, ready, Path::Full).await.unwrap();
}

/// Who got a message, and when.
#[derive(Clone, Copy, Debug, PartialEq)]
enum To {
    /// Only the old bot, while Discord has not given the new one a session yet.
    OldBefore,
    /// The old bot had it by then, and saved it after the new bot had a session.
    OldPending,
    /// Only the old bot, after the new one had a session.
    Old,
    New,
    Both,
}

/// The case of the issue and what two real bots showed. Whichever bot gets a message, and
/// whenever it saves it, the first three count.
#[tokio::test]
async fn both_bots_save_what_only_they_got_after_a_refused_resume() {
    const LATER: [To; 3] = [To::Old, To::New, To::Both];
    let mut cases = Vec::new();
    for first in [To::OldBefore, To::OldPending, To::Old, To::New, To::Both] {
        for second in [To::OldBefore, To::OldPending, To::Old, To::New, To::Both] {
            let earlier = |to| matches!(to, To::OldBefore | To::OldPending);
            if earlier(second) && !earlier(first) {
                continue;
            }
            cases.extend(LATER.map(|third| [first, second, third]));
            if earlier(second) {
                cases.push([first, second, second]);
            }
        }
    }
    for path in PATHS {
        let Some((db, second)) = database().await else {
            return;
        };
        let mut bots = refused(db.pool(), &second).await;
        let mut pending = Vec::new();
        for phase in [To::OldBefore, To::OldPending] {
            for (member, case) in (100..).zip(&cases) {
                for (message, _) in (1..).zip(case).filter(|(_, to)| **to == phase) {
                    let write = bots[0].receive(member, message);
                    if phase == To::OldBefore {
                        save(&bots[0].store, write, path)
                            .await
                            .unwrap_or_else(|error| panic!("{path:?}, {case:?}: {error}"));
                    } else {
                        pending.push(write);
                    }
                }
            }
        }
        begin(&mut bots[1]).await;
        for write in pending {
            save(&bots[0].store, write, path).await.unwrap();
        }
        for message in 1..=4 {
            for (member, case) in (100..).zip(&cases) {
                let to = case.get(message as usize - 1).copied().unwrap_or(To::Both);
                for (bot, gets) in [
                    (0, matches!(to, To::Old | To::Both)),
                    (1, matches!(to, To::New | To::Both)),
                ] {
                    if gets {
                        let write = bots[bot].receive(member, message);
                        save(&bots[bot].store, write, path).await.unwrap();
                    }
                }
            }
        }
        for (member, case) in (100..).zip(&cases) {
            let case = format!("{path:?}, {case:?}");
            assert_eq!(
                milestones(db.pool(), member).await,
                ladder(&[1, 2, 3]),
                "{case}"
            );
            assert_eq!(
                projection(db.pool(), member).await,
                (Some(1), Some(3), Some(4)),
                "{case}"
            );
        }
        close(db, second).await;
    }
}

/// In production one role owns everything. An erasure checks that nobody else does.
async fn with_erasures() -> Option<(TestDatabase, PgPool)> {
    let (db, second) = database().await?;
    sqlx::raw_sql("ALTER SCHEMA public OWNER TO CURRENT_USER")
        .execute(db.pool())
        .await
        .unwrap();
    Some((db, second))
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Erasure,
    Restore,
}

async fn change(pool: &PgPool, change: Change, member: u64) {
    match change {
        Change::Erasure => {
            let mode = ErasureMode::Execute { actor: "test" };
            let (guild, member) = (GUILD.to_string(), member.to_string());
            erase_member(pool, &guild, &member, mode).await.unwrap();
        }
        // What a restore and an import do to the checkpoint.
        Change::Restore => {
            let mut tx = pool.begin().await.unwrap();
            end_stay_proofs(&mut tx).await.unwrap();
            tx.commit().await.unwrap();
        }
    }
}

/// Both bots run when the record changes. Neither may save what it got before that, also
/// not after other bots have started.
#[tokio::test]
async fn neither_of_two_bots_saves_after_an_erasure_or_a_restore() {
    for what in [Change::Erasure, Change::Restore] {
        for path in PATHS {
            // How far the new bot is: no session yet, a session, and after the old bot
            // has saved next to it.
            for stage in 0..3 {
                let Some((db, second)) = with_erasures().await else {
                    return;
                };
                let case = format!("{what:?}, {path:?}, stage {stage}");
                let mut bots = refused(db.pool(), &second).await;
                let member = 200_000_000_000_000_007;
                let write = bots[0].receive(member, 1);
                save(&bots[0].store, write, path).await.unwrap();
                if stage > 0 {
                    begin(&mut bots[1]).await;
                }
                if stage > 1 {
                    let write = bots[0].receive(member, 2);
                    save(&bots[0].store, write, path).await.unwrap();
                }
                let late = [2, 3].map(|_| [0, 1].map(|bot| bots[bot].receive(member, 3)));
                change(db.pool(), what, member).await;
                let before = stored(db.pool()).await;
                let [first, again] = late;
                for (bot, write) in first.into_iter().enumerate() {
                    let case = format!("{case}, bot {bot}");
                    assert_refused(save(&bots[bot].store, write, path).await, &case);
                    assert_eq!(stored(db.pool()).await, before, "{case}");
                }
                // The next start, and the session after that.
                let mut next = Process::start(db.pool(), "next").await;
                next.store.load_for_boot().await.unwrap();
                next.store.session_ended().await.unwrap();
                begin(&mut next).await;
                // It keeps no position that it could not trust, only replaces it.
                let positions: i64 = sqlx::query_scalar("SELECT count(*) FROM gateway_sessions")
                    .fetch_one(db.pool())
                    .await
                    .unwrap();
                assert_eq!(positions, if stage > 0 { 2 } else { 1 }, "{case}");
                let before = stored(db.pool()).await;
                for (bot, write) in again.into_iter().enumerate() {
                    let case = format!("{case}, bot {bot} after the next start");
                    assert_refused(save(&bots[bot].store, write, path).await, &case);
                    assert_eq!(stored(db.pool()).await, before, "{case}");
                }
                close(db, second).await;
            }
        }
    }
}

/// Discord has ended the session of the only bot, or of the newer one of two. Until the
/// next session it saves nothing, but it still has to notice a change of the record. The
/// older bot has to go on.
#[tokio::test]
async fn a_bot_that_lost_its_session_neither_misses_a_change_nor_stops_the_other() {
    for what in [Change::Erasure, Change::Restore] {
        for path in PATHS {
            let Some((db, second)) = with_erasures().await else {
                return;
            };
            let case = format!("{what:?}, {path:?}");
            let member = 200_000_000_000_000_007;
            let [mut old, mut new] = refused(db.pool(), &second).await;
            begin(&mut new).await;
            new.store.session_ended().await.unwrap();
            for message in 1..=3 {
                let write = old.receive(member, message);
                save(&old.store, write, path).await.expect(&case);
            }
            assert_eq!(milestones(db.pool(), member).await, ladder(&[1, 2, 3]));
            new.session = "next";
            begin(&mut new).await;
            let write = old.receive(member, 4);
            save(&old.store, write, path).await.expect(&case);

            old.store.session_ended().await.unwrap();
            old.session = "old again";
            new.store.session_ended().await.unwrap();
            new.session = "after that";
            let late = [&mut old, &mut new].map(|bot| bot.receive(member, 5));
            change(db.pool(), what, member).await;
            let before = stored(db.pool()).await;
            for (bot, write) in [&old, &new].into_iter().zip(late) {
                let case = format!("{case}, {}", bot.session);
                assert_refused(save(&bot.store, write, path).await, &case);
                assert_eq!(stored(db.pool()).await, before, "{case}");
            }
            close(db, second).await;
        }
    }
}

/// A bot can be the older one of two, the middle one of three, or the newest one again
/// after Discord has given it another session. Each saves what only it got.
#[tokio::test]
async fn any_number_of_bots_save_what_only_they_got() {
    for path in PATHS {
        let Some((db, second)) = database().await else {
            return;
        };
        let [old, mut middle] = refused(db.pool(), &second).await;
        begin(&mut middle).await;
        let mut newest = Process::start(db.pool(), "newest").await;
        newest.store.load_for_boot().await.unwrap();
        newest.store.session_ended().await.unwrap();
        begin(&mut newest).await;
        let mut bots = [old, middle, newest];
        let positions = "SELECT shard_id FROM gateway_sessions ORDER BY shard_id";
        for round in 0..3u64 {
            for member in 0..6 {
                for message in 1..=3 {
                    let bot = &mut bots[(member as usize + message as usize) % 3];
                    let write = bot.receive(100 + 10 * round + member, message);
                    save(&bot.store, write, path).await.unwrap();
                }
            }
            for member in 0..6 {
                let member = 100 + 10 * round + member;
                let case = format!("{path:?}, round {round}, member {member}");
                assert_eq!(
                    milestones(db.pool(), member).await,
                    ladder(&[1, 2, 3]),
                    "{case}"
                );
            }
            let positions: Vec<i32> = sqlx::query_scalar(positions)
                .fetch_all(db.pool())
                .await
                .unwrap();
            assert_eq!((positions.len(), positions[0]), (3, 0), "{path:?}, {round}");
            // Discord ends the session of the oldest one, and it begins another.
            let oldest = &mut bots[round as usize];
            oldest.session = ["old again", "middle again", "newest again"][round as usize];
            oldest.store.session_ended().await.unwrap();
            begin(oldest).await;
        }
        close(db, second).await;
    }
}

/// Next to a newer bot with its list, the older one does not save joins and leaves. If the
/// newest one has ended, nobody would. So the older one has to stop too, and its next start takes over.
#[tokio::test]
async fn an_older_bot_stops_after_the_newest_one_has() {
    const MINUTE: i64 = 60_000;
    let Some((db, second)) = database().await else {
        return;
    };
    let mut bots = refused(db.pool(), &second).await;
    begin(&mut bots[1]).await;
    // The refusal was noted with the time of today, but these bots live in 2025.
    sqlx::query(
        "UPDATE gateway_sessions SET updated_at = (SELECT min(updated_at) FROM gateway_sessions)",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let mut sent = 0;
    let mut at = async |bots: &mut [Process; 2], minute: i64| {
        sent += 1;
        let mut write = bots[0].receive(100 + sent, 1);
        write.session.updated_at_ms += minute * MINUTE;
        save(&bots[0].store, write, Path::Funnel).await
    };
    at(&mut bots, 2).await.unwrap();
    // Both are quiet for a while, but they run.
    let begun = bots[1].receive(1, 1).session.updated_at_ms;
    for minute in [10, 20] {
        let now = begun + minute * MINUTE;
        bots[1].store.mind_older_bots(now).await.unwrap();
        at(&mut bots, minute + 2).await.unwrap();
    }
    assert_refused(at(&mut bots, 23).await, "nothing from the newest bot");

    // Discord cannot resume the older session any more, so its row goes.
    let rows = "SELECT count(*) FROM gateway_sessions";
    for (minute, left) in [(30, 2), (38, 1)] {
        let now = begun + minute * MINUTE;
        bots[1].store.mind_older_bots(now).await.unwrap();
        let rows: i64 = sqlx::query_scalar(rows).fetch_one(db.pool()).await.unwrap();
        assert_eq!(rows, left, "minute {minute}");
    }
    assert_refused(at(&mut bots, 38).await, "the row is gone");
    close(db, second).await;
}

/// An old bot ends before it has saved what it got, and starts again. Discord sends that
/// again, but only in the session of that bot. The start goes on with it while the newest
/// bot runs, and with the session of the newest one if that has ended too.
#[tokio::test]
async fn a_start_goes_on_with_the_session_that_nobody_else_finishes() {
    for (newest_runs, address) in [(true, true), (false, true), (true, false)] {
        let case = format!("newest runs {newest_runs}, address {address}");
        let Some((db, second)) = database().await else {
            return;
        };
        let mut bots = refused(db.pool(), &second).await;
        let unsaved = [1, 2, 3].map(|message| bots[0].receive(7, message));
        begin(&mut bots[1]).await;
        sqlx::query(
            "UPDATE gateway_sessions SET updated_at = now() - make_interval(secs => $1),
                 resume_url = CASE WHEN $2 OR shard_id = 0 THEN resume_url ELSE '' END",
        )
        .bind(if newest_runs { 0.0 } else { 13.0 })
        .bind(address)
        .execute(db.pool())
        .await
        .unwrap();
        let newest = bots[1].store.clone();
        let running = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                let now = two_bot_core::funnel::now_millis_for_test();
                newest.mind_older_bots(now).await.unwrap();
            }
        });
        if !newest_runs {
            running.abort();
        }
        let store = bots[0].any_checkpoint();
        let saved = store.load_for_boot().await.unwrap().0.unwrap();
        running.abort();
        let older = newest_runs && address;
        let expected = if older {
            bots[0].session
        } else {
            bots[1].session
        };
        assert_eq!(saved.session_id, expected, "{case}");
        // The runner reads it again, and compares what Discord sends with it.
        let again = store.load().await.unwrap().unwrap();
        assert_eq!(
            (again.session_id, again.sequence),
            (saved.session_id, saved.sequence),
            "{case}"
        );
        if older {
            for write in unsaved {
                save(&store, write, Path::Funnel).await.unwrap();
            }
            assert_eq!(milestones(db.pool(), 7).await, ladder(&[1, 2, 3]));
            let write = bots[1].receive(7, 4);
            save(&bots[1].store, write, Path::Funnel).await.unwrap();
            assert_eq!(
                projection(db.pool(), 7).await,
                (Some(1), Some(3), Some(4)),
                "the newest bot goes on"
            );
        }
        close(db, second).await;
    }
}

/// Until so many connections wait for a lock.
async fn waiting(pool: &PgPool, connections: i64) {
    for _ in 0..1_000 {
        let found: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if found == connections {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no {connections} connections wait for a lock");
}

/// The start can come while the newest bot saves for the first time and moves the row of
/// the older one. It sees both rows then.
#[tokio::test]
async fn a_start_waits_for_the_first_save_of_the_newest_bot() {
    let Some((db, second)) = database().await else {
        return;
    };
    let [old, mut newest] = refused(db.pool(), &second).await;
    let mut ready = newest.receive(1, 1);
    ready.batch = FunnelBatch::default();
    ready.session.updated_at_ms = two_bot_core::funnel::now_millis_for_test();
    let mut other = db.pool().begin().await.unwrap();
    sqlx::query("SELECT FROM gateway_sessions FOR UPDATE")
        .execute(&mut *other)
        .await
        .unwrap();
    let saving = tokio::spawn({
        let store = newest.store.clone();
        async move { save(&store, ready, Path::Full).await }
    });
    waiting(&second, 1).await;
    let starting = tokio::spawn({
        let store = old.any_checkpoint();
        async move { store.load_for_boot().await }
    });
    waiting(&second, 2).await;
    other.commit().await.unwrap();
    saving.await.unwrap().unwrap();
    while !starting.is_finished() {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let now = two_bot_core::funnel::now_millis_for_test();
        newest.store.mind_older_bots(now).await.unwrap();
    }
    let (saved, _) = starting.await.unwrap().unwrap();
    assert_eq!(saved.map(|saved| saved.session_id).as_deref(), Some("old"));
    close(db, second).await;
}

/// Some rows are written before the position is saved. An erasure waits for those that
/// are on their way, and none come after it.
#[tokio::test]
async fn an_erasure_waits_for_rows_that_are_on_their_way() {
    let Some((db, second)) = with_erasures().await else {
        return;
    };
    let mut bots = refused(db.pool(), &second).await;
    // Also while the new bot has no session.
    for bot in &bots {
        bot.store.hold_record().await.unwrap();
    }
    begin(&mut bots[1]).await;
    let member = 200_000_000_000_000_007;
    let mut held = bots[0].store.hold_record().await.unwrap();
    bots[1].store.hold_record().await.unwrap();
    let erasing = tokio::spawn({
        let pool = second.clone();
        async move { change(&pool, Change::Erasure, member).await }
    });
    while !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
    )
    .fetch_one(db.pool())
    .await
    .unwrap()
    {
        assert!(!erasing.is_finished(), "the erasure did not wait");
        tokio::task::yield_now().await;
    }
    sqlx::query("INSERT INTO xp_cooldowns VALUES ($1, $2, 'message', now())")
        .bind(GUILD.to_string())
        .bind(member.to_string())
        .execute(&mut *held)
        .await
        .unwrap();
    held.commit().await.unwrap();
    erasing.await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM xp_cooldowns")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);
    for bot in &bots {
        let held = bot.store.hold_record().await.map(|_| ());
        assert_refused(held, bot.session);
    }
    close(db, second).await;
}

/// `repeat-privacy` must not undo what members chose since a bot started here. A restore
/// takes away the mark that shows such a start. So each step that stores a position has to
/// leave it again, also next to another bot.
#[tokio::test]
async fn each_step_that_stores_a_position_leaves_the_mark_of_a_start() {
    let Some((db, second)) = database().await else {
        return;
    };
    let marked = async |step: &str| {
        let marks = sqlx::query("DELETE FROM gateway_starts")
            .execute(db.pool())
            .await
            .unwrap();
        assert_eq!(marks.rows_affected(), 1, "{step}");
    };
    let mut old = Process::start(db.pool(), "old").await;
    let mut new = Process::start(&second, "new").await;
    old.store.clear().await.unwrap();
    marked("no session to leave").await;
    old.store.load_for_boot().await.unwrap();
    marked("the first start").await;
    let mut message = 0;
    for bot in ["alone", "the older of two"] {
        for path in PATHS {
            message += 1;
            let write = old.receive(7, message);
            save(&old.store, write, path).await.unwrap();
            marked(&format!("{bot}: a milestone, {path:?}")).await;
            let mut write = old.receive(7, message);
            write.batch = FunnelBatch::default();
            save(&old.store, write, path).await.unwrap();
            marked(&format!("{bot}: no milestone, {path:?}")).await;
        }
        let position = old.receive(7, message).session;
        assert!(old.store.advance(&position).await.unwrap());
        marked(&format!("{bot}: only the position")).await;
        if bot == "alone" {
            old.store.unverify().await.unwrap();
            marked("a gap").await;
            new.store.load_for_boot().await.unwrap();
            marked("a start next to another bot").await;
            new.store.session_ended().await.unwrap();
            marked("a refused resume").await;
            begin(&mut new).await;
            marked("the first save next to another bot").await;
        }
    }
    new.store.clear().await.unwrap();
    marked("a session that is left").await;
    close(db, second).await;
}

/// Discord tells both bots that a member left. Once the newest one has its list, only that
/// one saves it, and queues the goodbye. The older one still answers who clicked in its session.
#[tokio::test]
async fn only_the_newest_bot_saves_what_is_not_a_message() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut bots = refused(db.pool(), &second).await;
    begin(&mut bots[1]).await;
    let mut list = bots[1].receive(1, 1);
    list.session.updated_at_ms -= 60_000;
    list.batch = FunnelBatch {
        is_server_list: true,
        ..Default::default()
    };
    save(&bots[1].store, list, Path::Funnel).await.unwrap();
    let member = 7;
    // Each bot notes when it heard of the leave.
    let leave = |bot: usize, minute: u32| FunnelEvent {
        guild_id: GUILD,
        member_id: Some(member),
        event_type: EventType::MemberLeave,
        occurred_at: format!("2026-10-13T00:0{minute}:0{bot}.000Z"),
        source: "gateway".into(),
        metadata: None,
        dedupe_token: None,
    };
    let mut jobs = Vec::new();
    for bot in [1, 0] {
        for (events, payload) in [
            (
                vec![leave(bot, 1)],
                format!(r#"{{"Goodbye":{{"guild_id":{GUILD},"member_id":{member}}}}}"#),
            ),
            (
                Vec::new(),
                format!(r#"{{"interrupted_interaction":"{bot}"}}"#),
            ),
        ] {
            let mut write = bots[bot].receive(member, 1);
            write.batch.events = events;
            let job = GatewayJob {
                payload,
                occurred_at_ms: 1_760_000_000_000,
            };
            let (_, id) = bots[bot]
                .store
                .commit_dispatch_with_job(&write.session, write.batch, Some(job))
                .await
                .unwrap();
            jobs.push(id.is_some());
        }
        // Without a job, the save goes another way.
        let mut write = bots[bot].receive(member, 1);
        write.batch.events = vec![leave(bot, 2)];
        save(&bots[bot].store, write, Path::Funnel).await.unwrap();
    }
    assert_eq!(jobs, [true, true, false, true]);
    let heard_by: Vec<i32> = sqlx::query_scalar(
        "SELECT extract(second FROM occurred_at)::int FROM events
         WHERE event_type = 'member_leave' ORDER BY occurred_at",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(heard_by, [1, 1]);
    for (bot, claims) in [
        (0, vec![r#"{"interrupted_interaction":"0"}"#]),
        (1, vec!["Goodbye", r#"{"interrupted_interaction":"1"}"#]),
    ] {
        for claim in claims {
            let job = bots[bot].store.claim_onboarding_job().await.unwrap();
            let payload = job.expect("a job of its own").payload;
            assert!(payload.contains(claim), "bot {bot}: {payload}");
        }
        let more = bots[bot].store.claim_onboarding_job().await.unwrap();
        assert!(more.is_none(), "bot {bot}");
    }
    close(db, second).await;
}

/// A new bot resumes the session before saving once, and Discord refuses the old bot
/// while the marker is still the old bot's own. That refusal clears `resume_url`, so
/// `advance` restores the live session's address; otherwise a restart before the next
/// full save cannot resume (#3980).
#[tokio::test]
async fn advance_restores_resume_url_cleared_by_refused_old_bot() {
    let Some((db, second)) = database().await else {
        return;
    };
    let mut old = Process::start(db.pool(), "shared").await;
    let first = old.receive(7, 1);
    let url = first.session.resume_url.clone();
    save(&old.store, first, Path::Full).await.unwrap();

    let new = Process::start(&second, "shared").await;
    let (loaded, _) = new.store.load_for_boot().await.unwrap();
    let loaded = loaded.expect("new bot loads the live session");
    assert_eq!(loaded.resume_url, url);

    // Discord refuses the old bot before the new bot has saved once.
    old.store.session_ended().await.unwrap();
    assert_eq!(
        new.store.load().await.unwrap().unwrap().resume_url,
        "",
        "refusal clears resume_url while the marker is still the old bot's own"
    );

    let advanced = GatewaySession {
        session_id: loaded.session_id.clone(),
        sequence: loaded.sequence + 1,
        resume_url: url.clone(),
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
    };
    assert!(new.store.advance(&advanced).await.unwrap());

    // Restarting after only `advance` loads the restored address and resumes.
    let restarted = Process::start(db.pool(), "restarted").await;
    let (saved, directive) = restarted.store.load_for_boot().await.unwrap();
    let decision = two_bot_core::gateway_session::boot_decision_with_policy(
        saved.as_ref(),
        directive,
        two_bot_core::funnel::now_millis_for_test(),
        restarted.store.resume_policy(),
    );
    assert_eq!(
        decision.action,
        two_bot_core::gateway_session::BootAction::Resume
    );
    let saved = saved.expect("restarted bot loads the advanced session");
    assert_eq!(saved.session_id, "shared");
    assert_eq!(saved.sequence, loaded.sequence + 1);
    assert_eq!(saved.resume_url, url);

    // An advance with a policy-rejected URL must not wipe the saved address.
    let empty_url = GatewaySession {
        session_id: saved.session_id,
        sequence: saved.sequence + 1,
        resume_url: String::new(),
        updated_at_ms: two_bot_core::funnel::now_millis_for_test(),
    };
    assert!(restarted.store.advance(&empty_url).await.unwrap());
    assert_eq!(
        restarted.store.load().await.unwrap().unwrap().resume_url,
        url
    );

    close(db, second).await;
}
