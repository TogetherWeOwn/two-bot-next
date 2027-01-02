//! Rules the bot depends on in code that talks to PostgreSQL. Each test states one and tries every
//! case in its bound with the real store functions.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::future::Future;

use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use tokio::runtime::Runtime;
use two_bot_core::funnel::format_iso_millis as iso;
use two_bot_cutover::staging_migrate::MIGRATOR;
use two_bot_testsupport::exhaustive::{ensure, every_sequence};
use two_bot_testsupport::TestDatabase;

/// 2026-01-15T12:00:00Z
const NOON: i64 = 1_768_478_400;

fn at(seconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(NOON + seconds).expect("a time")
}

/// One disposable database per test, with every migration applied.
struct Db {
    runtime: Runtime,
    database: TestDatabase,
    guilds: Cell<u64>,
}

impl Db {
    fn open() -> Option<Self> {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert_ne!(
                std::env::var("GITHUB_ACTIONS").as_deref(),
                Ok("true"),
                "CI must configure the invariant database suite"
            );
            eprintln!("SKIP invariants: TWO_TEST_DATABASE_URL not set");
            return None;
        };
        let runtime = Runtime::new().expect("a runtime");
        let database = runtime
            .block_on(TestDatabase::create(&url, &MIGRATOR))
            .expect("a migrated test database");
        Some(Self {
            runtime,
            database,
            guilds: Cell::new(100_000_000_000_000_000),
        })
    }

    fn pool(&self) -> &PgPool {
        self.database.pool()
    }

    /// A server id no earlier case used, so cases cannot affect each other. `table` is emptied now
    /// and then, because some lookups read all of it.
    fn new_guild(&self, table: &str) -> String {
        if self.guilds.get().is_multiple_of(1_000) {
            let empty = sqlx::AssertSqlSafe(format!("TRUNCATE {table} CASCADE"));
            self.run(sqlx::query(empty).execute(self.pool()))
                .expect("an empty table");
        }
        self.guilds.set(self.guilds.get() + 1);
        self.guilds.get().to_string()
    }

    fn run<T>(&self, work: impl Future<Output = T>) -> T {
        self.runtime.block_on(work)
    }
}

/// Runs `count` copies of one action at the same time.
fn race<T, F>(db: &Db, count: u64, action: impl Fn(PgPool, u64) -> F) -> Vec<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    db.run(async {
        let started: Vec<_> = (0..count)
            .map(|racer| tokio::spawn(action(db.pool().clone(), racer)))
            .collect();
        let mut results = Vec::new();
        for racer in started {
            results.push(racer.await.expect("a racer panicked"));
        }
        results
    })
}

mod giveaways {
    use super::*;
    use two_bot_core::giveaway::{draw_seed, eligible_hash, mint_draw_nonce, MemberStanding};
    use two_bot_core::giveaway_store::*;

    fn giveaway(guild: &str, places: i32) -> NewGiveaway {
        NewGiveaway {
            guild_id: guild.into(),
            id: "gift".into(),
            prize: "Game key".into(),
            channel_id: "200000000000000001".into(),
            message_id: "200000000000000002".into(),
            created_by: "300000000000000001".into(),
            winners_count: 1,
            ends_at: at(100),
            requirements_json: serde_json::json!({"roles": [], "min_account_age_days": 0}),
            max_entries: places,
            draw_nonce: mint_draw_nonce(),
            created_at: at(0),
        }
    }

    fn member() -> MemberStanding {
        MemberStanding {
            role_ids: Vec::new(),
            account_age_days: 999,
            guild_age_days: 999,
        }
    }

    /// Draws the first round and says whether it was drawn. The table refuses a second first round.
    async fn draw(pool: &PgPool, guild: &str, now: OffsetDateTime) -> Result<bool, sqlx::Error> {
        let draw = NewDraw {
            guild_id: guild.into(),
            giveaway_id: "gift".into(),
            draw_no: 0,
            drawn_at: now,
            eligible_count: 0,
            eligible_hash: eligible_hash(&[]),
            seed: draw_seed(&mint_draw_nonce(), 0).expect("a seed"),
            winner_ids: serde_json::json!([]),
            reroll_kind: None,
        };
        match complete_draw(pool, &draw, "mine", now).await {
            Err(sqlx::Error::Database(error))
                if error.constraint() == Some("giveaway_draws_pkey") =>
            {
                Ok(false)
            }
            drawn => drawn.map(|row| row.is_some()),
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Enter,
        Wait,
        Pause,
        Resume,
        Claim,
        Draw,
        Cancel,
    }

    struct Case<'a> {
        db: &'a Db,
        guild: String,
        now: i64,
        entered: i64,
        /// Time left when the pause began.
        paused_with: Option<Duration>,
    }

    /// The rules a member sees, checked after every step of every short lifecycle.
    #[test]
    fn giveaway_draws_once_and_a_pause_costs_no_time() {
        use Op::*;
        let Some(db) = Db::open() else { return };
        let start = || {
            let guild = db.new_guild("giveaways");
            db.run(create_giveaway(db.pool(), &giveaway(&guild, 500)))
                .expect("a giveaway");
            Case {
                db: &db,
                guild,
                now: 0,
                entered: 0,
                paused_with: None,
            }
        };
        let ops = [Enter, Wait, Pause, Resume, Claim, Draw, Cancel];
        every_sequence(3, &ops, start, |case, op| {
            let (pool, guild, now) = (case.db.pool(), case.guild.as_str(), at(case.now));
            let read = || {
                case.db
                    .run(get_giveaway(pool, guild, "gift"))
                    .expect("a read")
                    .expect("a row")
            };
            let before = read();
            let closed = before.status == "drawn" || before.status == "cancelled";
            let taking =
                before.status == "open" && before.ends_at > now && before.claim_token.is_none();
            let changed = case.db.run(async {
                match op {
                    Wait => {
                        case.now += 100;
                        Ok(false)
                    }
                    Enter => {
                        case.entered += 1;
                        let user = (400_000_000_000_000_000 + case.entered).to_string();
                        admit_entry(pool, guild, "gift", &user, &member(), now)
                            .await
                            .map(|admission| admission == EntryAdmission::Entered)
                    }
                    Pause => pause_giveaway(pool, guild, "gift", now).await,
                    Resume => resume_giveaway(pool, guild, "gift", now)
                        .await
                        .map(|end| end.is_some()),
                    Claim => {
                        claim_due_giveaway(pool, guild, now, now - Duration::minutes(10), "mine")
                            .await
                            .map(|row| row.is_some())
                    }
                    Draw => draw(pool, guild, now).await,
                    Cancel => cancel_audited(pool, guild, "gift", "300000000000000001")
                        .await
                        .map(|row| row.is_some()),
                }
            });
            let changed = changed.map_err(|error| error.to_string())?;
            let after = read();
            let draws = case
                .db
                .run(get_draws(pool, guild, "gift"))
                .map_err(|error| error.to_string())?;
            ensure(!(closed && changed), || {
                format!("{op:?} changed a {} giveaway", before.status)
            })?;
            ensure(!closed || after.status == before.status, || {
                "a closed giveaway reopened".into()
            })?;
            ensure(draws.len() == usize::from(after.status == "drawn"), || {
                format!("{} draws", draws.len())
            })?;
            match op {
                Enter => ensure(changed == taking, || {
                    format!("entered {changed}, open {taking}")
                })?,
                Claim if changed => {
                    ensure(before.status == "open" && before.ends_at <= now, || {
                        "drawn early".into()
                    })?;
                }
                Draw if changed => {
                    ensure(before.claim_token.as_deref() == Some("mine"), || {
                        "drawn unclaimed".into()
                    })?;
                }
                Pause if changed => {
                    ensure(before.claim_token.is_none(), || {
                        "paused during a draw".into()
                    })?;
                    case.paused_with = Some(before.ends_at - now);
                }
                Resume if changed => {
                    let left = after.ends_at - now;
                    ensure(case.paused_with == Some(left), || {
                        format!("{:?} became {left:?}", case.paused_with)
                    })?;
                }
                _ => {}
            }
            Ok(())
        });
    }

    /// `/giveaway extend` answers "Giveaway extended." with the new end time.
    #[test]
    fn extended_giveaway_is_not_drawn_before_its_new_end() {
        #[derive(Clone, Copy, Debug)]
        enum Op {
            ClaimForDraw,
            Extend,
            Draw,
        }
        let Some(db) = Db::open() else { return };
        let now = at(100);
        let start = || {
            let guild = db.new_guild("giveaways");
            db.run(create_giveaway(db.pool(), &giveaway(&guild, 500)))
                .expect("a giveaway");
            (guild, None::<OffsetDateTime>)
        };
        let ops = [Op::ClaimForDraw, Op::Extend, Op::Draw];
        every_sequence(3, &ops, start, |(guild, promised), op| {
            match op {
                Op::ClaimForDraw => {
                    let stale = now - Duration::minutes(10);
                    db.run(claim_due_giveaway(db.pool(), guild, now, stale, "mine"))
                        .map_err(|error| error.to_string())?;
                }
                Op::Extend => {
                    let end = db
                        .run(extend_giveaway(db.pool(), guild, "gift", 3_600, now))
                        .map_err(|error| error.to_string())?;
                    *promised = end.or(*promised);
                }
                Op::Draw => {
                    let drawn = db
                        .run(draw(db.pool(), guild, now))
                        .map_err(|error| error.to_string())?;
                    ensure(!drawn || promised.is_none_or(|end| end <= now), || {
                        format!("drawn at {now}, promised to stay open until {promised:?}")
                    })?;
                }
            }
            Ok(())
        });
    }

    /// PostgreSQL picks the order, so this samples orders. It is not a proof over all of them.
    #[test]
    fn giveaway_never_takes_more_entries_than_places() {
        let Some(db) = Db::open() else { return };
        for _ in 0..15 {
            let guild = db.new_guild("giveaways");
            db.run(create_giveaway(db.pool(), &giveaway(&guild, 5)))
                .expect("a giveaway");
            let entered = race(&db, 12, |pool, racer| {
                let guild = guild.clone();
                async move {
                    let user = (400_000_000_000_000_000 + racer / 2).to_string();
                    admit_entry(&pool, &guild, "gift", &user, &member(), at(1))
                        .await
                        .expect("an answer")
                }
            });
            let won = entered
                .iter()
                .filter(|admission| **admission == EntryAdmission::Entered)
                .count();
            let stored = db
                .run(list_entries(db.pool(), &guild, "gift"))
                .expect("entries");
            assert_eq!((won, stored.len()), (5, 5));
        }
    }
}

mod groups {
    use super::*;
    use two_bot_core::lfg::*;
    use two_bot_core::lfg_store::*;

    fn open(db: &Db, slots: u8) -> (String, String) {
        let guild = db.new_guild("lfg_posts");
        let post = LfgPost {
            id: format!("post-{guild}"),
            guild_id: guild.clone(),
            channel_id: "200000000000000001".into(),
            message_id: None,
            title: "Raid".into(),
            starts_at: "2027-01-15T18:30:00.000Z".into(),
            status: LfgStatus::Open,
            created_by: "300000000000000001".into(),
            created_at: "2026-01-01T00:00:00.000Z".into(),
            closed_at: None,
        };
        let roles: Vec<LfgRole> = ["tank", "healer"]
            .iter()
            .enumerate()
            .map(|(position, key)| LfgRole {
                lfg_id: post.id.clone(),
                role_key: (*key).into(),
                label: (*key).into(),
                slots,
                position,
            })
            .collect();
        db.run(put_lfg(db.pool(), &post, &roles, true))
            .expect("a group post");
        (guild, post.id)
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Join(u64, &'static str),
        Leave(u64),
        Close,
    }

    /// Two people, two roles with one seat each.
    #[test]
    fn group_member_holds_one_seat_and_a_failed_move_keeps_it() {
        use Op::*;
        let Some(db) = Db::open() else { return };
        let ops = [
            Join(1, "tank"),
            Join(1, "healer"),
            Join(2, "healer"),
            Leave(1),
            Close,
        ];
        let start = || (open(&db, 1), BTreeMap::<u64, &str>::new(), false);
        every_sequence(3, &ops, start, |((guild, id), seats, closed), op| {
            let user = |who: u64| (400_000_000_000_000_000 + who).to_string();
            let when = "2026-01-02T00:00:00.000Z";
            match op {
                Join(who, role) => {
                    let taken = seats
                        .iter()
                        .any(|(other, held)| *other != who && *held == role);
                    let expected = match (*closed, seats.get(&who)) {
                        (true, _) => SignupOutcome::Closed,
                        (_, Some(held)) if *held == role => SignupOutcome::Joined,
                        _ if taken => SignupOutcome::Full,
                        (_, Some(_)) => SignupOutcome::Moved,
                        (_, None) => SignupOutcome::Joined,
                    };
                    if !*closed && !taken {
                        seats.insert(who, role);
                    }
                    let outcome = db
                        .run(signup_lfg(db.pool(), guild, id, role, &user(who), when))
                        .map_err(|error| error.to_string())?;
                    ensure(outcome == expected, || {
                        format!("told {outcome:?}, not {expected:?}")
                    })?;
                }
                Leave(who) => {
                    let left = db
                        .run(leave_lfg(db.pool(), id, &user(who)))
                        .map_err(|error| error.to_string())?;
                    ensure(left == seats.remove(&who).is_some(), || {
                        format!("left {left}")
                    })?;
                }
                Close => {
                    let done = db
                        .run(close_lfg(db.pool(), guild, id, when))
                        .map_err(|error| error.to_string())?;
                    ensure(done != std::mem::replace(closed, true), || {
                        "closed twice".into()
                    })?;
                }
            }
            let stored: BTreeMap<String, String> = db
                .run(list_lfg_signups(db.pool(), id))
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|signup| (signup.user_id, signup.role_key))
                .collect();
            let expected = seats
                .iter()
                .map(|(who, role)| (user(*who), (*role).to_owned()))
                .collect();
            ensure(stored == expected, || {
                format!("stored {stored:?}, not {expected:?}")
            })
        });
    }

    /// Sampled, like every race here.
    #[test]
    fn group_seats_are_never_oversold_in_a_rush() {
        let Some(db) = Db::open() else { return };
        for _ in 0..15 {
            let (guild, id) = open(&db, 3);
            let outcomes = race(&db, 12, |pool, racer| {
                let (guild, id) = (guild.clone(), id.clone());
                async move {
                    let user = (400_000_000_000_000_000 + racer).to_string();
                    signup_lfg(
                        &pool,
                        &guild,
                        &id,
                        "tank",
                        &user,
                        "2026-01-02T00:00:00.000Z",
                    )
                    .await
                    .expect("an answer")
                }
            });
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|outcome| **outcome == SignupOutcome::Joined)
                    .count(),
                3
            );
            assert_eq!(
                db.run(list_lfg_signups(db.pool(), &id))
                    .expect("signups")
                    .len(),
                3
            );
        }
    }
}

mod levels {
    use super::*;
    use two_bot_core::leveling_store::*;

    const MEMBER: &str = "400000000000000001";
    const DAY: i64 = 86_400;

    /// One member's voice sessions, back to back or with a gap, across midnight too.
    #[test]
    fn voice_xp_is_five_a_minute_up_to_120_a_day() {
        let Some(db) = Db::open() else { return };
        let ops = [(59, 0), (60, 0), (1_439, 0), (1_500, 30), (DAY, 0)];
        let start = || {
            (
                db.new_guild("member_levels, xp_awards, xp_cooldowns"),
                NOON * 1_000,
                BTreeMap::<i64, i64>::new(),
            )
        };
        every_sequence(3, &ops, start, |(guild, clock, days), (length, gap)| {
            *clock += (length + gap) * 1_000;
            let day = days.entry(*clock / 1_000 / DAY).or_default();
            *day = (*day + length / 60 * 5).min(120);
            let expected: i64 = days.values().sum();
            db.run(award_voice(
                db.pool(),
                guild,
                MEMBER,
                length as u64,
                &iso(*clock),
                None,
            ))
            .map_err(|error| error.to_string())?;
            let profile = db
                .run(profile(db.pool(), guild, MEMBER))
                .map_err(|error| error.to_string())?;
            ensure(
                profile.voice_xp == expected as u64 && profile.xp == profile.voice_xp,
                || format!("{} XP, not {expected}", profile.voice_xp),
            )
        });
    }

    #[test]
    fn level_total_is_the_sum_of_its_awards() {
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Message,
            ShortMessage,
            Voice,
            Wait(i64),
        }
        let Some(db) = Db::open() else { return };
        let ops = [
            Op::Message,
            Op::ShortMessage,
            Op::Voice,
            Op::Wait(60),
            Op::Wait(DAY),
        ];
        every_sequence(
            3,
            &ops,
            || (db.new_guild("member_levels, xp_awards, xp_cooldowns"), NOON),
            |(guild, clock), op| {
                let when = iso(*clock * 1_000);
                let channel = Some("200000000000000001");
                let awarded = db.run(async {
                    match op {
                        Op::Wait(seconds) => {
                            *clock += seconds;
                            return Ok(());
                        }
                        Op::Message => {
                            award_message(
                                db.pool(),
                                guild,
                                MEMBER,
                                &when,
                                channel,
                                Some(100),
                                false,
                            )
                            .await
                        }
                        Op::ShortMessage => {
                            award_message(db.pool(), guild, MEMBER, &when, channel, Some(1), false)
                                .await
                        }
                        Op::Voice => {
                            award_voice(db.pool(), guild, MEMBER, 1_200, &when, channel).await
                        }
                    }
                    .map(|_| ())
                });
                awarded.map_err(|error| error.to_string())?;
                let shown = db
                    .run(profile(db.pool(), guild, MEMBER))
                    .map_err(|error| error.to_string())?;
                let sum: i64 = db
                .run(
                    sqlx::query_scalar("SELECT COALESCE(SUM(xp), 0)::bigint FROM xp_awards WHERE guild_id = $1")
                        .bind(guild.as_str())
                        .fetch_one(db.pool()),
                )
                .map_err(|error| error.to_string())?;
                ensure(
                    shown.xp == sum as u64 && shown.xp == shown.message_xp + shown.voice_xp,
                    || format!("shows {}, awards add up to {sum}", shown.xp),
                )
            },
        );
    }
}

mod posts {
    use super::*;
    use two_bot_core::scheduled_store::*;
    use two_bot_core::sticky::store as sticky;
    use two_bot_core::sticky::PutSticky;
    use two_bot_discord::repost::{
        hold_scheduled, release_sticky_post, retry_scheduled, NotPosted,
    };
    use two_bot_discord::ActionExecutor;

    async fn executor() -> ActionExecutor {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let nowhere = Some("http://127.0.0.1:9".to_owned());
        ActionExecutor::with_proxy("synthetic".to_owned(), nowhere).expect("an executor")
    }

    /// Only the bot can make this proof. It refuses this channel id before it sends anything.
    async fn refused_post(executor: &ActionExecutor, claim_token: &str) -> NotPosted {
        let nonce = std::time::UNIX_EPOCH.elapsed().expect("clock").as_millis() as u64;
        let refused = executor
            .post_sticky("not-a-channel", "text", nonce, claim_token)
            .await;
        let failed = refused.expect_err("a refusal");
        failed.not_posted.expect("nothing was sent")
    }

    fn schedule(guild: &str, interval: Option<i64>) -> ScheduledWrite {
        ScheduledWrite {
            id: format!("post-{guild}"),
            guild_id: guild.into(),
            channel_id: "200000000000000001".into(),
            body: "Hello".into(),
            next_run_at: iso(NOON * 1_000),
            interval_seconds: interval,
            enabled: true,
            created_by: "300000000000000001".into(),
            created_at: iso(NOON * 1_000),
            updated_by: "300000000000000001".into(),
            updated_at: iso(NOON * 1_000),
        }
    }

    /// `Hold` keeps the doubt about the last send. `Retry` proves that it did not go out.
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Claim(&'static str),
        Send(&'static str),
        Done(&'static str),
        Hold(&'static str),
        Retry(&'static str),
        Wait,
    }

    #[test]
    fn scheduled_post_is_sent_once_per_occurrence() {
        use Op::*;
        let Some(db) = Db::open() else { return };
        let executor = db.run(executor());
        let ops = [
            Claim("a"),
            Send("a"),
            Done("a"),
            Hold("a"),
            Retry("a"),
            Wait,
        ];
        let start = || {
            let guild = db.new_guild("scheduled_messages");
            db.run(put_scheduled(db.pool(), &schedule(&guild, Some(3_600))))
                .expect("a schedule");
            (guild, NOON, 0)
        };
        every_sequence(3, &ops, start, |(guild, clock, unsettled), op| {
            let (id, now) = (format!("post-{guild}"), iso(*clock * 1_000));
            let settled = db.run(async {
                Ok::<_, String>(match op {
                    Wait => {
                        *clock += 7_200;
                        false
                    }
                    Claim(who) => {
                        let lease = iso((*clock + 300) * 1_000);
                        claim_due(
                            db.pool(),
                            guild,
                            &now,
                            who,
                            &lease,
                            &format!("{who}{clock}"),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                        false
                    }
                    Send(who) => {
                        let send = begin_scheduled_delivery(db.pool(), guild, &id, who)
                            .await
                            .map_err(|error| error.to_string())?;
                        *unsettled += i32::from(send);
                        false
                    }
                    Done(who) => complete_run(db.pool(), guild, &id, &now, Some("1"), who)
                        .await
                        .map_err(|error| error.to_string())?
                        .is_some(),
                    Hold(who) => {
                        hold_scheduled(db.pool(), guild, &id, who, &now)
                            .await
                            .map_err(|error| error.to_string())?;
                        false
                    }
                    Retry(who) => {
                        let proof = refused_post(&executor, who).await;
                        retry_scheduled(db.pool(), guild, &id, &now, proof)
                            .await
                            .map_err(|error| error.to_string())?
                    }
                })
            })?;
            if settled {
                *unsettled = 0;
            }
            ensure(*unsettled <= 1, || "one occurrence was sent twice".into())
        });
    }

    #[test]
    fn sticky_is_reposted_by_one_worker_at_a_time() {
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Claim(&'static str),
            Start(&'static str),
            Record(&'static str),
            Release(&'static str),
            Wait,
        }
        let Some(db) = Db::open() else { return };
        let executor = db.run(executor());
        let ops = [
            Op::Claim("a"),
            Op::Claim("b"),
            Op::Start("a"),
            Op::Record("a"),
            Op::Release("a"),
            Op::Wait,
        ];
        let start = || {
            let guild = db.new_guild("sticky_messages");
            db.run(put(&db, &guild));
            (guild, NOON * 1_000, None::<(&str, bool, i64)>, None::<i64>)
        };
        every_sequence(3, &ops, start, |(guild, clock, sending, posted), op| {
            let pool = db.pool();
            match op {
                Op::Wait => *clock += 600_000,
                Op::Claim(who) => {
                    let won = db
                        .run(sticky::claim_sticky_post(
                            pool,
                            guild,
                            "200000000000000001",
                            who,
                            *clock,
                        ))
                        .map_err(|error| error.to_string())?
                        .is_some();
                    let expired = sending.is_some_and(|(_, started, claimed_at)| {
                        !started
                            && *clock - claimed_at
                                >= (two_bot_core::sticky::WAITING_CLAIM_EXPIRY_SECONDS * 1000)
                                    as i64
                    });
                    let due = posted.is_none_or(|last| *clock - last >= 60_000);
                    ensure(won == ((sending.is_none() || expired) && due), || {
                        format!("won {won}, {sending:?} is sending")
                    })?;
                    if won {
                        *sending = Some((who, false, *clock));
                    }
                }
                Op::Start(who) => {
                    let started = db
                        .run(sticky::start_sticky_post(
                            pool,
                            guild,
                            "200000000000000001",
                            who,
                            "invariants-db-sticky-lock",
                        ))
                        .map_err(|error| error.to_string())?;
                    let expected = matches!(*sending, Some((owner, false, _)) if owner == who);
                    ensure(started == expected, || {
                        format!("started {started}, {sending:?} is sending")
                    })?;
                    if started {
                        *sending = Some((who, true, 0));
                    }
                }
                Op::Record(who) => {
                    let done = db
                        .run(sticky::record_sticky_post(
                            pool,
                            guild,
                            "200000000000000001",
                            "1",
                            *clock,
                            who,
                        ))
                        .map_err(|error| error.to_string())?;
                    let expected = matches!(*sending, Some((owner, _, _)) if owner == who);
                    ensure(done == expected, || format!("recorded {done}, {sending:?}"))?;
                    if done {
                        (*sending, *posted) = (None, Some(*clock));
                    }
                }
                Op::Release(who) => {
                    let proof = db.run(refused_post(&executor, who));
                    db.run(release_sticky_post(
                        pool,
                        guild,
                        "200000000000000001",
                        proof,
                    ))
                    .map_err(|error| error.to_string())?;
                    if matches!(*sending, Some((owner, _, _)) if owner == who) {
                        *sending = None;
                    }
                }
            }
            Ok(())
        });

        for _ in 0..15 {
            let guild = db.new_guild("sticky_messages");
            db.run(put(&db, &guild));
            let wins = race(&db, 8, |pool, racer| {
                let guild = guild.clone();
                async move {
                    let token = format!("r{racer}");
                    sticky::claim_sticky_post(
                        &pool,
                        &guild,
                        "200000000000000001",
                        &token,
                        NOON * 1_000,
                    )
                    .await
                    .expect("an answer")
                    .is_some()
                }
            });
            assert_eq!(wins.iter().filter(|won| **won).count(), 1);
        }
    }

    async fn put(db: &Db, guild: &str) {
        let sticky = PutSticky {
            guild_id: guild,
            channel_id: "200000000000000001",
            body: "Read the rules",
            debounce_seconds: 60,
            enabled: true,
            actor_id: "300000000000000001",
            now_ms: NOON * 1_000,
        };
        sticky::put_sticky(db.pool(), &sticky)
            .await
            .expect("a sticky");
    }
}

mod streams {
    use super::*;
    use two_bot_core::stream_live_store::*;

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Claim(usize),
        TakeOver(usize),
        Start(usize),
        Delivered(usize),
        NotSent(usize),
    }

    /// Two workers get the same go-live notice. `NotSent` means Discord surely refused the post.
    #[test]
    fn stream_is_announced_by_one_worker() {
        use Op::*;
        let Some(db) = Db::open() else { return };
        let ops = [
            Claim(0),
            Claim(1),
            TakeOver(1),
            Start(0),
            Delivered(0),
            NotSent(0),
        ];
        let start = || {
            let guild = db.new_guild("stream_live_claims");
            let claim = LiveClaim {
                dedup_key: format!("{:0>64}", guild),
                broadcaster_id: "1".into(),
                started_at: iso(NOON * 1_000),
                channel_id: "200000000000000001".into(),
                content: "Live now".into(),
            };
            (claim, [String::new(), String::new()], Vec::<usize>::new())
        };
        every_sequence(3, &ops, start, |(claim, tokens, sending), op| {
            let (pool, key) = (db.pool(), claim.dedup_key.as_str());
            let error = |error: sqlx::Error| error.to_string();
            match op {
                Claim(who) | TakeOver(who) => {
                    let outcome = match op {
                        Claim(_) => db.run(claim_live(pool, claim)),
                        _ => db.run(reclaim_stale_live(pool, claim, 0)),
                    };
                    if let ClaimOutcome::Claimed(token) = outcome.map_err(error)? {
                        ensure(sending.is_empty(), || {
                            "claimed while a post may be out".into()
                        })?;
                        tokens[who] = token.expose().clone();
                    }
                }
                Start(who) => {
                    if db
                        .run(mark_live_send_started(pool, key, &tokens[who]))
                        .map_err(error)?
                    {
                        sending.push(who);
                    }
                }
                Delivered(who) => {
                    let done = db
                        .run(mark_live_delivered(
                            pool,
                            key,
                            &tokens[who],
                            "600000000000000001",
                        ))
                        .map_err(error)?;
                    ensure(!done || !sending.contains(&(1 - who)), || {
                        "stamped another worker's post".into()
                    })?;
                }
                NotSent(who) => {
                    if db
                        .run(release_started_live(pool, key, &tokens[who]))
                        .map_err(error)?
                    {
                        sending.retain(|sender| *sender != who);
                    }
                }
            }
            ensure(sending.len() <= 1, || format!("{sending:?} all posted"))
        });
    }
}

mod feeds {
    use super::*;
    use two_bot_core::feeds::{DeliveryClaim, FeedKind, FeedPost, FeedRelay};
    use two_bot_core::feeds_store::*;

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Claim(usize),
        Recover(usize),
        Delivered(usize),
        NotSent(usize),
        Wait,
    }

    /// A fresh claim is followed by a post, a recovered one only by a look at the channel. Only the
    /// first can end in `release_unposted`.
    #[test]
    fn feed_item_is_posted_once() {
        use Op::*;
        let Some(db) = Db::open() else { return };
        let ops = [
            Claim(0),
            Recover(0),
            Recover(1),
            Delivered(0),
            NotSent(0),
            Wait,
        ];
        struct Case {
            guild: String,
            post: FeedPost,
            now: i64,
            tokens: [String; 2],
            fresh: [bool; 2],
            may_have_posted: Vec<usize>,
            delivered: bool,
        }
        let start = || {
            let guild = db.new_guild("feed_relays");
            let feed = FeedRelay {
                id: format!("feed-{guild}"),
                guild_id: guild.clone(),
                channel_id: "200000000000000001".into(),
                kind: FeedKind::Rss,
                source: "https://example.com/feed".into(),
                enabled: true,
                last_checked_at: None,
                created_by: "300000000000000001".into(),
                created_at: 0,
                updated_at: 0,
            };
            db.run(add_feed(db.pool(), &feed)).expect("a feed");
            Case {
                guild,
                post: FeedPost {
                    feed_id: feed.id,
                    channel_id: feed.channel_id,
                    item_key: "item".into(),
                    nonce: "nonce".into(),
                    content: "New feed item".into(),
                    suppress_mentions: true,
                    enforce_nonce: true,
                },
                now: NOON * 1_000,
                tokens: ["none-0".into(), "none-1".into()],
                fresh: [false; 2],
                may_have_posted: Vec::new(),
                delivered: false,
            }
        };
        every_sequence(3, &ops, start, |case, op| {
            case.now += 1;
            let (pool, guild, post, now) = (db.pool(), &case.guild, &case.post, case.now);
            let error = |error: FeedStoreError| error.to_string();
            match op {
                Wait => case.now += 60_000,
                Claim(who) | Recover(who) => {
                    let token = format!("{now}-{who}");
                    let claim = match op {
                        Claim(_) => db.run(claim_fresh_delivery(pool, guild, post, &token, now)),
                        _ => db.run(claim_delivery(pool, guild, post, &token, now)),
                    };
                    if let Some(claim) = claim.map_err(error)? {
                        ensure(!case.delivered, || "claimed a delivered item".into())?;
                        case.tokens[who] = token;
                        case.fresh[who] = claim == DeliveryClaim::Fresh;
                        if case.fresh[who] {
                            case.may_have_posted.push(who);
                        }
                    }
                }
                Delivered(who) => {
                    let token = &case.tokens[who];
                    case.delivered |= db
                        .run(mark_delivered(
                            pool,
                            guild,
                            post,
                            token,
                            "600000000000000001",
                            now,
                        ))
                        .map_err(error)?;
                }
                NotSent(who) if !case.fresh[who] => {}
                NotSent(who) => {
                    let released = db
                        .run(release_unposted(pool, guild, post, &case.tokens[who]))
                        .map_err(error)?;
                    if released {
                        case.may_have_posted.retain(|sender| *sender != who);
                    }
                }
            }
            ensure(case.may_have_posted.len() <= 1, || {
                format!("{:?} all posted", case.may_have_posted)
            })
        });
    }
}

mod answers {
    use super::*;
    use two_bot_core::rsvp::{partition_rsvps, RsvpRecord, RsvpStatus};
    use two_bot_core::rsvp_store::*;

    #[test]
    fn event_answer_is_the_last_one_each_member_gave() {
        let Some(db) = Db::open() else { return };
        let statuses = [
            RsvpStatus::Going,
            RsvpStatus::Interested,
            RsvpStatus::Declined,
        ];
        let ops: Vec<(usize, RsvpStatus)> = (0..2)
            .flat_map(|member| statuses.map(|status| (member, status)))
            .collect();
        let start = || (db.new_guild("event_rsvps"), 0, BTreeMap::new());
        every_sequence(2, &ops, start, |(guild, clock, answers), (who, status)| {
            *clock += 1;
            let user_id = format!("30000000000000000{who}");
            let record = |event: &str| RsvpRecord {
                guild_id: guild.clone(),
                event_id: event.into(),
                user_id: user_id.clone(),
                status,
                responded_at: iso(NOON * 1_000 + *clock),
            };
            let error = |error: RsvpStoreError| error.to_string();
            let (event, other) = ("400000000000000001", "400000000000000002");
            let saved = record(event);
            let change = db.run(put_rsvp(db.pool(), &saved)).map_err(error)?;
            db.run(put_rsvp(db.pool(), &record(other))).map_err(error)?;
            let before: Option<RsvpRecord> = answers.insert(who, saved);
            ensure(
                change.previous == before.map(|answer| answer.status),
                || format!("said the answer was {:?}", change.previous),
            )?;
            let shown = db.run(list_rsvps(db.pool(), guild, event)).map_err(error)?;
            let mut expected: Vec<RsvpRecord> = answers.values().cloned().collect();
            expected.sort_by(|a, b| a.responded_at.cmp(&b.responded_at));
            ensure(shown == expected, || format!("shows {shown:?}"))?;
            ensure(partition_rsvps(&shown).total() == answers.len(), || {
                "the totals miss a member".into()
            })
        });
    }
}
