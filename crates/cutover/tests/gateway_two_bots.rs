//! Joins and leaves while two bots run next to each other (#3780).
//!
//! Discord refused to resume the session of the old bot, so the new one began its own.
//! Discord makes the list of the server for it at one moment. Only the old bot gets what
//! happens before, and both get what happens after. Each saves in its own order, but
//! nobody says who is faster. So these tests go through every order in which the two can
//! save.

use sqlx::PgPool;
use two_bot_core::funnel::format_iso_millis;
use two_bot_core::gateway_funnel::FunnelBatch;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_core::{EventType, FunnelEvent};
use two_bot_cutover::gateway_session::{GatewayJob, GatewaySessionStore};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 1_545_644_954_272_137_297;
const MEMBER: u64 = 200_000_000_000_000_007;
/// The first event happens then.
const T: i64 = 1_760_000_000_000;
/// The member joined then, before any of this.
const LONG_AGO: i64 = T - 86_400_000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Did {
    Join,
    Leave,
}
use Did::{Join, Leave};

/// How the two bots see what happens.
#[derive(Clone, Copy, Debug)]
struct Pace {
    /// Between two events.
    gap: i64,
    /// The new bot stamps an event so much later than the old one, or earlier.
    lag: i64,
    /// Whether a bot knows when a stay began whose join it did not get.
    knows_stay: bool,
}

const PACES: [Pace; 6] = [
    Pace {
        gap: 2_000,
        lag: 500,
        knows_stay: true,
    },
    Pace {
        gap: 2_000,
        lag: -400,
        knows_stay: true,
    },
    // The member is back before the slower bot hears that they left.
    Pace {
        gap: 700,
        lag: 900,
        knows_stay: true,
    },
    Pace {
        gap: 700,
        lag: -900,
        knows_stay: true,
    },
    Pace {
        gap: 2_000,
        lag: 500,
        knows_stay: false,
    },
    Pace {
        gap: 2_000,
        lag: -400,
        knows_stay: false,
    },
];

struct Bot {
    guild: u64,
    store: GatewaySessionStore,
    session: &'static str,
    sequence: u64,
}

impl Bot {
    fn new(pool: &PgPool, guild: u64, session: &'static str) -> Self {
        Self {
            guild,
            store: GatewaySessionStore::new(pool.clone(), guild.to_string(), 0),
            session,
            sequence: 0,
        }
    }

    async fn save(
        &mut self,
        received_ms: i64,
        batch: FunnelBatch,
        job: Option<String>,
    ) -> Result<bool, sqlx::Error> {
        self.sequence += 1;
        let session = GatewaySession {
            session_id: self.session.into(),
            sequence: self.sequence,
            resume_url: "wss://gateway-us-east1-b.discord.gg".into(),
            updated_at_ms: received_ms,
        };
        let job = job.map(|payload| GatewayJob {
            payload,
            occurred_at_ms: received_ms,
        });
        let (_, job) = self
            .store
            .commit_dispatch_with_job(&session, batch, job)
            .await?;
        Ok(job.is_some())
    }

    async fn nothing(&mut self, received_ms: i64) {
        self.save(received_ms, FunnelBatch::default(), None)
            .await
            .unwrap();
    }

    async fn list(&mut self, received_ms: i64) {
        let batch = FunnelBatch {
            is_server_list: true,
            ..Default::default()
        };
        self.save(received_ms, batch, None).await.unwrap();
    }

    /// Returns whether a welcome or goodbye is queued.
    async fn member(
        &mut self,
        did: Did,
        happened_ms: i64,
        received_ms: i64,
        stay_ms: Option<i64>,
    ) -> Result<bool, sqlx::Error> {
        let (event_type, at_ms, kind) = match did {
            Join => (EventType::MemberJoin, happened_ms, "Welcome"),
            Leave => (EventType::MemberLeave, received_ms, "Goodbye"),
        };
        let event = FunnelEvent {
            guild_id: self.guild,
            member_id: Some(MEMBER),
            event_type,
            occurred_at: format_iso_millis(at_ms),
            source: "gateway".into(),
            metadata: None,
            dedupe_token: None,
        };
        let batch = FunnelBatch {
            discord_join: (did == Join).then(|| (MEMBER, event.occurred_at.clone())),
            left_stay_ms: stay_ms.filter(|_| did == Leave),
            events: vec![event],
            ..Default::default()
        };
        let guild = self.guild;
        let job = format!(r#"{{"{kind}":{{"guild_id":{guild},"member_id":{MEMBER}}}}}"#);
        self.save(received_ms, batch, Some(job)).await
    }
}

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(
            std::env::var("GITHUB_ACTIONS").as_deref(),
            Ok("true"),
            "CI must configure the database of these tests"
        );
        eprintln!("SKIP two bots: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let db = TestDatabase::create(&url, &sqlx::migrate!("./migrations"))
        .await
        .expect("disposable migrated database");
    two_bot_store::migrate(db.pool())
        .await
        .expect("store migrations");
    Some(db)
}

/// Discord refused the RESUME of the new bot, and it has saved READY.
async fn two_bots(pool: &PgPool, guild: u64) -> [Bot; 2] {
    let mut old = Bot::new(pool, guild, "old");
    old.nothing(T - 2_000).await;
    let mut new = Bot::new(pool, guild, "new");
    assert!(new.store.load_for_boot().await.unwrap().0.is_some());
    new.store.session_ended().await.unwrap();
    new.nothing(T - 1_000).await;
    [old, new]
}

/// Joins, leaves, queued jobs, and when the member joined, if they are here.
async fn stored(pool: &PgPool, guild: u64) -> (i64, i64, i64, Option<i64>) {
    sqlx::query_as(
        "SELECT count(*) FILTER (WHERE event_type = 'member_join'),
                count(*) FILTER (WHERE event_type = 'member_leave'),
                (SELECT count(*) FROM gateway_onboarding_jobs WHERE guild_id = $1),
                (SELECT (extract(epoch FROM joined_at) * 1000)::bigint FROM members
                 WHERE guild_id = $1 AND left_at IS NULL AND joined_at IS NOT NULL)
         FROM events WHERE guild_id = $1",
    )
    .bind(guild.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Every order of `old` saves of the old bot and `new` saves of the new one. True is the
/// old bot.
fn orders(old: usize, new: usize) -> Vec<Vec<bool>> {
    (0_u32..1 << (old + new))
        .filter(|order| order.count_ones() as usize == old)
        .map(|order| (0..old + new).map(|at| order >> at & 1 == 1).collect())
        .collect()
}

/// The member does all this. Whenever the list is made, and in whatever order the bots
/// save, each join and each leave is stored once, with one job.
async fn each_counts_once(
    pool: &PgPool,
    cases: &mut u64,
    history: &[Did],
    wrong: &mut Vec<String>,
) {
    for pace in PACES {
        if !pace.knows_stay && history.first() == Some(&Join) {
            continue;
        }
        let happened = |event: usize| T + event as i64 * pace.gap;
        let old_gets = |event| happened(event) + 50 + (-pace.lag).max(0);
        let new_gets = |event| happened(event) + 50 + pace.lag.max(0);
        let stay = |event: usize| {
            let began = (0..event).rev().find(|before| history[*before] == Join);
            began.map(happened).or(pace.knows_stay.then_some(LONG_AGO))
        };
        let count = |what| history.iter().filter(|did| **did == what).count() as i64;
        let here = (history.last() == Some(&Join)).then(|| happened(history.len() - 1));
        let right = (count(Join), count(Leave), history.len() as i64, here);
        for before_list in 0..=history.len() {
            for order in orders(history.len(), history.len() - before_list + 1) {
                // Each case has a server of its own.
                *cases += 1;
                let guild = GUILD + *cases;
                let [mut old, mut new] = two_bots(pool, guild).await;
                let (mut next_old, mut next_new) = (0, None);
                for is_old in &order {
                    let (bot, event, received) = if *is_old {
                        next_old += 1;
                        let event = next_old - 1;
                        (&mut old, event, old_gets(event))
                    } else if let Some(event) = next_new {
                        next_new = Some(event + 1);
                        (&mut new, event, new_gets(event))
                    } else {
                        next_new = Some(before_list);
                        new.list(new_gets(before_list) - 150).await;
                        continue;
                    };
                    bot.member(history[event], happened(event), received, stay(event))
                        .await
                        .unwrap();
                }
                let found = stored(pool, guild).await;
                if found != right {
                    wrong.push(format!(
                        "{history:?}, {pace:?}, list before event {before_list}, old bot {order:?}: {found:?} (expected {right:?})"
                    ));
                }
            }
        }
    }
}

#[tokio::test]
async fn each_join_and_leave_counts_once() {
    let Some(db) = database().await else { return };
    let mut cases = 0;
    let mut wrong = Vec::new();
    for history in [
        &[Leave][..],
        &[Join],
        &[Leave, Join],
        &[Join, Leave],
        &[Leave, Join, Leave],
        &[Join, Leave, Join],
    ] {
        each_counts_once(db.pool(), &mut cases, history, &mut wrong).await;
    }
    db.close().await.expect("drop only the owned test database");
    assert!(
        wrong.is_empty(),
        "Wrong are {} of {cases}: {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(20)],
    );
}

/// Once the new bot has its list, the old one saves only what it got by then or shortly
/// after. A list of the next session of the new bot begins that again.
#[tokio::test]
async fn the_old_bot_stops_saving_joins_and_leaves_after_the_list() {
    let Some(db) = database().await else { return };
    let [mut old, mut new] = two_bots(db.pool(), GUILD).await;
    let minute = 60_000;
    // However long the list takes.
    assert!(old.member(Leave, 0, T + minute, None).await.unwrap());
    new.list(T + 2 * minute).await;
    assert!(!old
        .member(Leave, 0, T + 2 * minute + 5_001, None)
        .await
        .unwrap());
    // Discord sends the list again after an outage of the server.
    new.list(T + 3 * minute).await;
    assert!(!old.member(Leave, 0, T + 3 * minute, None).await.unwrap());

    new.store.session_ended().await.unwrap();
    new.session = "new again";
    new.nothing(T + 4 * minute).await;
    assert!(old.member(Leave, 0, T + 4 * minute, None).await.unwrap());
    db.close().await.expect("drop only the owned test database");
}

/// Without another bot, the handoff does not consume any jobs. The history
/// still counts a repeated delivery once and a departure after a return again.
async fn single_writer_leaves(bot: &mut Bot, pool: &PgPool) {
    for received in [T + 1_000, T + 2_000] {
        assert!(bot.member(Leave, 0, received, None).await.unwrap());
    }
    assert_eq!(stored(pool, bot.guild).await, (0, 1, 2, None));
    assert!(bot.member(Join, T + 3_000, T + 3_010, None).await.unwrap());
    assert!(bot.member(Leave, 0, T + 4_000, None).await.unwrap());
    assert_eq!(stored(pool, bot.guild).await, (1, 2, 4, None));
}

#[tokio::test]
async fn one_bot_after_its_list_keeps_jobs_and_counts_each_stay_once() {
    let Some(db) = database().await else { return };
    let mut bot = Bot::new(db.pool(), GUILD, "only");
    bot.nothing(T).await;
    bot.list(T + 1).await;
    single_writer_leaves(&mut bot, db.pool()).await;
    let notes: i64 = sqlx::query_scalar("SELECT count(*) FROM backfill_cursors")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(notes, 0, "nobody has to know about the list");
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn delayed_membership_saves_preserve_the_current_stay() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let [mut old, mut new] = two_bots(pool, GUILD).await;
    new.list(T - 100).await;
    assert!(new.member(Join, T, T + 10, None).await.unwrap());
    assert!(!old.member(Join, T + 400, T + 410, None).await.unwrap());
    assert!(new.member(Leave, 0, T + 500, Some(T)).await.unwrap());
    assert!(new.member(Join, T + 700, T + 710, None).await.unwrap());
    assert!(new.member(Leave, 0, T + 800, Some(T + 700)).await.unwrap());
    assert_eq!(stored(pool, GUILD).await, (2, 2, 4, None));

    // Only the old bot saw the first stay. Its leave arrived after the rejoin.
    let guild = GUILD + 1;
    let [mut old, mut new] = two_bots(pool, guild).await;
    new.list(T + 500).await;
    new.member(Join, T + 700, T + 710, None).await.unwrap();
    old.member(Leave, 0, T + 900, Some(T)).await.unwrap();
    assert_eq!(stored(pool, guild).await, (1, 1, 2, Some(T + 700)));

    let guild = GUILD + 2;
    let [mut old, mut new] = two_bots(pool, guild).await;
    new.list(T + 1_500).await;
    new.member(Join, T + 2_000, T + 2_010, None).await.unwrap();
    sqlx::query("UPDATE members SET inactive_flagged_at = now() WHERE guild_id = $1")
        .bind(guild.to_string())
        .execute(pool)
        .await
        .unwrap();
    old.member(Join, T, T + 10, None).await.unwrap();
    let flagged: bool = sqlx::query_scalar(
        "SELECT inactive_flagged_at IS NOT NULL FROM members WHERE guild_id = $1 AND member_id = $2",
    ).bind(guild.to_string()).bind(MEMBER.to_string()).fetch_one(pool).await.unwrap();
    assert!(flagged);
    assert_eq!(stored(pool, guild).await.3, Some(T + 2_000));

    let guild = GUILD + 3;
    let [old, mut new] = two_bots(pool, guild).await;
    old.store.clear().await.unwrap();
    new.list(T).await;
    single_writer_leaves(&mut new, pool).await;

    // The leave reached storage before the join from the same stay.
    let guild = GUILD + 4;
    let [mut old, mut new] = two_bots(pool, guild).await;
    new.list(T + 100).await;
    new.member(Leave, 0, T + 200, Some(T)).await.unwrap();
    old.member(Join, T, T + 10, None).await.unwrap();
    assert_eq!(stored(pool, guild).await, (1, 1, 2, None));
    let proof: Option<bool> = sqlx::query_scalar(
        "SELECT stay_proven FROM members WHERE guild_id = $1 AND member_id = $2",
    )
    .bind(guild.to_string())
    .bind(MEMBER.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(proof, None);
    db.close().await.expect("drop only the owned test database");
}

#[tokio::test]
async fn different_stay_starts_distinguish_leaves_even_before_the_return_is_saved() {
    let Some(db) = database().await else { return };
    let [_old, mut new] = two_bots(db.pool(), GUILD).await;
    new.member(Join, T, T + 10, None).await.unwrap();
    for start in [T, T + 10_000] {
        assert!(new
            .member(Leave, 0, start + 100, Some(start))
            .await
            .unwrap());
        assert!(!new
            .member(Leave, 0, start + 200, Some(start))
            .await
            .unwrap());
    }
    assert_eq!(stored(db.pool(), GUILD).await, (1, 2, 3, None));
    db.close().await.unwrap();
}

#[tokio::test]
async fn delayed_leave_does_not_hide_a_return_or_its_leave() {
    let Some(db) = database().await else { return };
    let [_old, mut new] = two_bots(db.pool(), GUILD).await;
    new.list(T - 100).await;
    new.member(Join, T, T + 10, None).await.unwrap();
    new.member(Leave, 0, T + 950, Some(T)).await.unwrap();
    new.member(Join, T + 900, T + 960, None).await.unwrap();
    let back = stored(db.pool(), GUILD).await;
    new.member(Leave, 0, T + 980, Some(T + 900)).await.unwrap();
    let gone = stored(db.pool(), GUILD).await;
    db.close().await.unwrap();
    assert_eq!((back, gone), ((2, 1, 3, Some(T + 900)), (2, 2, 4, None)));
}

#[tokio::test]
async fn resumed_bot_recognizes_an_unknown_stay_leave_saved_during_restart() {
    let Some(db) = database().await else { return };
    for (guild, start) in [(GUILD, None), (GUILD + 1, Some(LONG_AGO))] {
        let [mut old, new] = two_bots(db.pool(), guild).await;
        drop(new);
        assert!(old.member(Leave, 0, T, start).await.unwrap());
        let mut resumed = Bot::new(db.pool(), guild, "new");
        let checkpoint = resumed.store.load_for_boot().await.unwrap().0.unwrap();
        assert_eq!(checkpoint.session_id, resumed.session);
        resumed.sequence = checkpoint.sequence;
        resumed.member(Leave, 0, T + 6_200, None).await.unwrap();
        let found = stored(db.pool(), guild).await;
        // A recorded return makes another unknown-stay leave distinct.
        resumed
            .member(Join, T + 6_300, T + 6_310, None)
            .await
            .unwrap();
        assert!(resumed.member(Leave, 0, T + 6_400, None).await.unwrap());
        assert_eq!(found, (0, 1, 1, None));
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn a_second_bot_can_receive_the_whole_stay_late() {
    let Some(db) = database().await else { return };
    for (guild, older_first) in [(GUILD, true), (GUILD + 1, false)] {
        let [mut old, mut new] = two_bots(db.pool(), guild).await;
        new.list(T - 100).await;
        let bots = if older_first {
            [&mut old, &mut new]
        } else {
            [&mut new, &mut old]
        };
        for (bot, offset) in bots.into_iter().zip([0, 600]) {
            let start = T + offset;
            bot.member(Join, start, T + 10 + 3 * offset, None)
                .await
                .unwrap();
            bot.member(Leave, 0, T + 1200 + 3 * offset, Some(start))
                .await
                .unwrap();
        }
        assert_eq!(stored(db.pool(), guild).await, (1, 1, 2, None));
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn each_bot_can_recognize_a_return_after_a_shared_leave() {
    let Some(db) = database().await else { return };
    for (guild, older_first) in [(GUILD, true), (GUILD + 1, false)] {
        let [mut old, mut new] = two_bots(db.pool(), guild).await;
        new.list(T - 100).await;
        let (first, second) = if older_first {
            (&mut old, &mut new)
        } else {
            (&mut new, &mut old)
        };
        for (bot, delay) in [(first, 0), (&mut *second, 1_500)] {
            let queued = delay == 0;
            assert_eq!(bot.member(Join, T, T + delay, None).await.unwrap(), queued);
            assert_eq!(
                bot.member(Leave, 0, T + delay + 1_200, Some(T))
                    .await
                    .unwrap(),
                queued
            );
        }
        assert_eq!(stored(db.pool(), guild).await, (1, 1, 2, None));
        let back = T + 750;
        assert!(second.member(Join, back, T + 2_800, None).await.unwrap());
        assert_eq!(stored(db.pool(), guild).await, (2, 1, 3, Some(back)));
        assert!(second
            .member(Leave, 0, T + 3_000, Some(back))
            .await
            .unwrap());
        assert_eq!(stored(db.pool(), guild).await, (2, 2, 4, None));
    }
    db.close().await.unwrap();
}

/// The join writer, leave writer and bot hearing the return are independent.
/// The second copy of the leave must keep the join writer's version of the start.
#[tokio::test]
async fn a_return_survives_different_writers_and_stay_times() {
    let Some(db) = database().await else { return };
    for case in 0..24_u64 {
        let guild = GUILD + case;
        let mut bots = two_bots(db.pool(), guild).await;
        bots[1].list(T - 50).await;
        let starts = [T, T + [0, -250, 250][case as usize / 8]];
        let writer = |bit: u32| ((case >> bit) & 1) as usize;
        for (bit, event, receipt) in [(0, Join, T + 300), (1, Leave, T + 1_500)] {
            let first = writer(bit);
            for index in [first, 1 - first] {
                let start = starts[index];
                let queued = bots[index]
                    .member(event, start, receipt, Some(start))
                    .await
                    .unwrap();
                assert_eq!(queued, index == first, "case {case}, {event:?}");
            }
        }
        let back = T + 650;
        let bot = &mut bots[writer(2)];
        bot.member(Join, back, T + 1_600, None).await.unwrap();
        assert_eq!(
            stored(db.pool(), guild).await,
            (2, 1, 3, Some(back)),
            "case {case}"
        );
        bot.member(Leave, 0, T + 1_700, Some(back)).await.unwrap();
        assert_eq!(
            stored(db.pool(), guild).await,
            (2, 2, 4, None),
            "case {case}"
        );
    }
    db.close().await.unwrap();
}

/// Only one bot hears a second stay. Its first leave can be the only
/// evidence of a return at the time it commits the second join.
#[tokio::test]
async fn a_return_need_not_wait_for_both_copies_of_the_leave() {
    let Some(db) = database().await else { return };
    let mut guild = GUILD;
    for returning in [0, 1] {
        for first in [T - 300, T + 300] {
            for order in orders(4, 2) {
                guild += 1;
                let mut bots = two_bots(db.pool(), guild).await;
                bots[1].list(T - 100).await;
                let back = T + 800;
                let mut next = [0, 0];
                for hears_return in &order {
                    let i = if *hears_return {
                        returning
                    } else {
                        1 - returning
                    };
                    let start = if *hears_return { first } else { T };
                    let (event, at, received) = match next[i] {
                        0 => (Join, start, T + 350),
                        1 => (Leave, start, T + 1_200),
                        2 => (Join, back, T + 1_300),
                        _ => (Leave, back, T + 1_500),
                    };
                    bots[i]
                        .member(event, at, received + i as i64, Some(at))
                        .await
                        .unwrap();
                    if next[i] == 2 {
                        assert_eq!(
                            stored(db.pool(), guild).await,
                            (2, 1, 3, Some(back)),
                            "{order:?}"
                        );
                    }
                    next[i] += 1;
                }
                assert_eq!(stored(db.pool(), guild).await, (2, 2, 4, None), "{order:?}");
            }
        }
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn replaying_the_second_join_time_does_not_reopen_the_stay() {
    let Some(db) = database().await else { return };
    let [mut old, mut new] = two_bots(db.pool(), GUILD).await;
    new.list(T - 50).await;
    old.member(Join, T, T + 10, None).await.unwrap();
    let alternate = T + 350;
    new.member(Join, alternate, T + 500, None).await.unwrap();
    new.member(Leave, 0, T + 700, Some(alternate))
        .await
        .unwrap();
    new.member(Join, alternate, T + 800, None).await.unwrap();
    let found = stored(db.pool(), GUILD).await;
    db.close().await.unwrap();
    assert_eq!(found, (1, 1, 2, None));
}

/// The two observations of a return can straddle the receipt of the first
/// leave. Vary both stay starts independently and let either bot save first.
#[tokio::test]
async fn skew_on_both_stays_does_not_split_a_return() {
    let Some(db) = database().await else { return };
    let mut guild = GUILD;
    let mut wrong = Vec::new();
    for gap in [900, 2_500] {
        for initial in [-300, 0, 300] {
            for skew in [-350, 350] {
                for length in [3, 4] {
                    for order in orders(length, length) {
                        guild += 1;
                        let mut bots = two_bots(db.pool(), guild).await;
                        bots[1].list(T - 100).await;
                        let mut next = [0, 0];
                        let mut back = None;
                        for &old in &order {
                            let i = usize::from(!old);
                            let first = [T, T + initial][i];
                            let second = T + gap + [0, skew][i] - skew / 2;
                            let (did, start, receipt) = match next[i] {
                                0 => (Join, first, T + 500),
                                1 => (Leave, first, T + gap),
                                2 => {
                                    back.get_or_insert(second);
                                    (Join, second, T + 3_000)
                                }
                                _ => (Leave, second, T + 4_000),
                            };
                            bots[i]
                                .member(did, start, receipt + i as i64 * 20, Some(start))
                                .await
                                .unwrap();
                            next[i] += 1;
                        }
                        let got = stored(db.pool(), guild).await;
                        let expected = if length == 3 {
                            (2, 1, 3, back)
                        } else {
                            (2, 2, 4, None)
                        };
                        if got != expected {
                            wrong.push(format!("{gap} {initial} {skew} {order:?} {got:?}"));
                        }
                    }
                }
            }
        }
    }
    db.close().await.unwrap();
    assert!(
        wrong.is_empty(),
        "{} failures: {:?}",
        wrong.len(),
        &wrong[..wrong.len().min(5)]
    );
}
