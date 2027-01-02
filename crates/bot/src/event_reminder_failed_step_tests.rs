//! The stored events are not always the newest thing the bot knows: Discord can have answered
//! since, and saving that answer can have failed. So a reminder must not go out just because a
//! step before it failed, or because the answer came during the run. These tests break every
//! database step of a run once, one at a time, and let Discord answer the poll before each step.
//! Nobody is reminded of an event that Discord no longer lists, and an event that it still
//! lists gets its reminder a run later at most.

use std::{io, sync::atomic::AtomicUsize};

use sqlx::postgres::{PgPoolOptions, PgSslMode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use two_bot_core::{send_admission::ClaimFuture, EventStatus, JobGate, ScheduledEvent};

use super::*;

const NO_ANSWER: u16 = 403;

/// One step of a run, counted from the next one. With 0, there is none.
#[derive(Debug, Clone, Default)]
struct ChosenStep(Arc<AtomicUsize>);

impl ChosenStep {
    fn choose(&self, step: usize) {
        self.0.store(step, Ordering::SeqCst);
    }

    fn is_next(&self) -> bool {
        self.0.load(Ordering::SeqCst) > 0 && self.0.fetch_sub(1, Ordering::SeqCst) == 1
    }

    /// Whether the run got to the chosen step. No step is chosen after this.
    fn was_reached(&self) -> bool {
        self.0.swap(0, Ordering::SeqCst) == 0
    }
}

/// A step at which a run or the poll stops until it may go on.
#[derive(Debug, Clone, Default)]
struct Stop {
    step: ChosenStep,
    stopped: Arc<Notify>,
    go: Arc<Notify>,
}

impl Stop {
    async fn here(&self) {
        if self.step.is_next() {
            let go = self.go.notified();
            self.stopped.notify_one();
            go.await;
        }
    }

    /// Only who is stopped now goes on. A later stop needs its own call.
    fn go_on(&self) {
        self.go.notify_waiters();
    }
}

/// The scheduler's database. Its connection breaks, or stops, when it sends a chosen statement.
struct BreakingDatabase {
    pool: PgPool,
    breaks: ChosenStep,
    stops: Stop,
}

impl BreakingDatabase {
    async fn between(server: &mut Server) -> Self {
        let direct = server.db.pool().connect_options();
        let address = (direct.get_host().to_owned(), direct.get_port());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("relay");
        let port = listener.local_addr().expect("relay address").port();
        let (breaks, stops) = (ChosenStep::default(), Stop::default());
        let chosen = (breaks.clone(), stops.clone());
        tokio::spawn(async move {
            while let Ok((bot, _)) = listener.accept().await {
                let database = TcpStream::connect(&address).await.expect("PostgreSQL");
                tokio::spawn(relay(bot, database, chosen.clone()));
            }
        });
        let relayed = direct.as_ref().clone().host("127.0.0.1").port(port);
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(10))
            .connect_lazy_with(relayed.ssl_mode(PgSslMode::Disable));
        server.context = Context::for_tests(
            String::new(),
            pool.clone(),
            server.context.rest.clone(),
            server.guild.to_owned(),
        );
        Self {
            pool,
            breaks,
            stops,
        }
    }

    /// One run of the scheduler. False if it sent fewer statements than `step`.
    async fn run_breaks_at(&self, step: usize, server: &Server) -> bool {
        let requests = server.requests().len();
        self.breaks.choose(step);
        let result = run(&server.context, &server.shutdown.subscribe()).await;
        let broke = self.breaks.was_reached();
        if broke && server.requests().len() == requests {
            assert_eq!(
                result,
                Err(ErrorClass::Database),
                "step {step} hid its error"
            );
        }
        broke
    }
}

/// Pass on every message between the bot and PostgreSQL, up to the statement that breaks.
async fn relay(
    bot: TcpStream,
    database: TcpStream,
    (breaks, stops): (ChosenStep, Stop),
) -> io::Result<()> {
    bot.set_nodelay(true)?;
    database.set_nodelay(true)?;
    let (mut from_bot, mut to_bot) = bot.into_split();
    let (mut from_database, mut to_database) = database.into_split();
    let statements = async {
        let mut message = Vec::new(); // The first message starts with its length, not a kind.
        loop {
            let length = from_bot.read_u32().await?;
            // "Bind" comes before each prepared statement, and "Query" is any other one.
            if matches!(message[..], [b'B' | b'Q']) {
                if breaks.is_next() {
                    return Ok::<(), io::Error>(());
                }
                stops.here().await;
            }
            message.extend(length.to_be_bytes());
            let body = message.len();
            message.resize(body + length as usize - 4, 0);
            from_bot.read_exact(&mut message[body..]).await?;
            to_database.write_all(&message).await?;
            message = vec![from_bot.read_u8().await?];
        }
    };
    tokio::select! {
        ended = statements => ended,
        ended = tokio::io::copy(&mut from_database, &mut to_bot) => ended.map(|_| ()),
    }
}

impl Server {
    /// The event is due, Discord lists it and nobody was reminded of it.
    async fn starts_over(&self) {
        sqlx::query("DELETE FROM automation_audit_log")
            .execute(self.db.pool())
            .await
            .expect("forget the reminder");
        self.has_events(&[(EVENT, 10 * MINUTE)]).await;
    }

    async fn can_save_events(&self, can: bool) {
        let rename = if can {
            "ALTER TABLE unavailable_claim RENAME TO scheduled_events_claim"
        } else {
            "ALTER TABLE scheduled_events_claim RENAME TO unavailable_claim"
        };
        sqlx::query(rename)
            .execute(self.db.pool())
            .await
            .expect("change what can be saved");
    }

    /// Discord stops listing the event, and the scheduler can't save that.
    async fn event_is_gone_but_still_stored(&self) {
        self.discord_now_lists(json!([]));
        self.can_save_events(false).await;
        self.scheduler_runs().await;
        self.can_save_events(true).await;
    }
}

#[tokio::test]
async fn no_failed_step_brings_back_an_event_that_discord_no_longer_lists() {
    let Some(mut server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let database = BreakingDatabase::between(&mut server).await;
    for answer in [
        ScriptedResponse::status(NO_ANSWER),
        ScriptedResponse::json(200, json!([])),
    ] {
        let mut reminded = Vec::new();
        for step in 1.. {
            server.starts_over().await;
            server.event_is_gone_but_still_stored().await;
            let before = server.reminders();
            server.discord_now_answers(answer.clone());
            let broke = database.run_breaks_at(step, &server).await;
            server.discord_now_answers(ScriptedResponse::status(NO_ANSWER));
            server.scheduler_runs().await;
            if server.reminders() > before {
                reminded.push(step);
            }
            if !broke {
                eprintln!("{} steps", step - 1);
                break;
            }
        }
        assert_eq!(reminded, [0; 0], "reminded after these steps failed");
    }
    database.pool.close().await;
    server.close().await;
}

#[tokio::test]
async fn a_failed_step_only_delays_the_reminder_of_an_event_that_discord_lists() {
    let Some(mut server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let database = BreakingDatabase::between(&mut server).await;
    for discord_answers in [true, false] {
        let mut reminders = Vec::new();
        for step in 1.. {
            server.starts_over().await;
            let before = server.reminders();
            if !discord_answers {
                server.discord_now_answers(ScriptedResponse::status(NO_ANSWER));
            }
            let broke = database.run_breaks_at(step, &server).await;
            server.scheduler_runs().await;
            reminders.push(server.reminders() - before);
            if !broke {
                eprintln!("{} steps", step - 1);
                break;
            }
        }
        assert_eq!(reminders, vec![1; reminders.len()]);
    }
    database.pool.close().await;
    server.close().await;
}

/// No step has to fail for the stored event to be the older one. The poll can be the one that
/// got the answer, and the event can stop being due for a run because its only attendee
/// changed their mind. The answer counts until a newer one has the event again.
#[tokio::test]
async fn an_answer_that_was_not_saved_counts_until_there_is_a_newer_one() {
    for poll_got_the_answer in [true, false] {
        let Some(server) = Server::with_due_event(GUILD).await else {
            return;
        };
        let listed = server.has_events(&[(EVENT, 10 * MINUTE)]).await;
        if poll_got_the_answer {
            server.discord_now_lists(json!([]));
            server.can_save_events(false).await;
            assert_eq!(server.poll().await, Err(ErrorClass::Database));
            server.can_save_events(true).await;
        } else {
            server.event_is_gone_but_still_stored().await;
            sqlx::query("DELETE FROM event_rsvps")
                .execute(server.db.pool())
                .await
                .expect("nobody goes");
            server.scheduler_runs().await;
            server.member_goes_to(EVENT).await;
        }
        server.discord_now_answers(ScriptedResponse::status(NO_ANSWER));
        server.scheduler_runs().await;
        server.scheduler_runs().await;
        assert_eq!(server.reminders(), 0);

        // The host moves the event back to its old time, and the next poll stores that.
        server.discord_now_lists(listed);
        server.poll_runs().await;
        server.discord_now_answers(ScriptedResponse::status(NO_ANSWER));
        server.scheduler_runs().await;
        assert_eq!(server.reminders(), 1);
        server.close().await;
    }
}

/// The send lane. It stops before it is taken, or after it was given back, for the chosen time.
#[derive(Debug, Clone)]
struct StoppingLane {
    lane: PgSendAdmission,
    before: Stop,
    after: Stop,
}

struct StoppingPermit(AdmissionPermit, Stop);

impl StoppingLane {
    fn of(server: &Server) -> (Self, ActionExecutor) {
        let lane = Self {
            lane: server.lane.clone(),
            before: Stop::default(),
            after: Stop::default(),
        };
        let client = ActionExecutor::with_admission(
            FIXTURE_BOT.to_owned(),
            Some(server.discord.origin()),
            Arc::new(lane.clone()),
        );
        (lane, client.expect("governed executor"))
    }

    fn stopping<'a>(&'a self, claim: ClaimFuture<'a>) -> ClaimFuture<'a> {
        Box::pin(async move {
            self.before.here().await;
            let permit = StoppingPermit(claim.await?, self.after.clone());
            Ok(AdmissionPermit::new(Box::new(permit)))
        })
    }
}

impl SendAdmission for StoppingLane {
    fn token_key(&self) -> &TokenKey {
        self.lane.token_key()
    }

    fn admit(&self) -> ClaimFuture<'_> {
        self.stopping(self.lane.admit())
    }

    fn admit_until(&self, at: tokio::time::Instant) -> ClaimFuture<'_> {
        self.stopping(self.lane.admit_until(at))
    }
}

impl SendCompletion for StoppingPermit {
    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        Box::pin(async move {
            let Self(permit, after) = *self;
            let given_back = permit
                .finish(two_bot_core::send_admission::LaneOutcome::Refused(cooldown))
                .await
                .map(drop);
            after.here().await;
            given_back
        })
    }
}

/// How the poll gets its answer during a run.
#[derive(Debug, Clone, Copy, Default)]
struct Answer {
    event_is_gone: bool,
    /// Otherwise only the bot's memory has it.
    can_be_saved: bool,
    /// The poll waited for the lane since before the run. Otherwise it starts during the run.
    poll_waited: bool,
    /// The poll gave the lane back and does nothing more until the run is over.
    poll_is_slow: bool,
    /// The reply to a member takes the lane from the poll. Discord has the poll's request then,
    /// but the bot gets the answer a moment later.
    poll_lost_the_lane: bool,
}

/// What the poll uses. A client takes long to build, so a series of runs shares one.
struct Poll {
    lane: StoppingLane,
    rest: ActionExecutor,
    pool: PgPool,
}

impl Poll {
    async fn of(server: &Server, answer: Answer) -> Self {
        let (lane, rest) = StoppingLane::of(server);
        // The run can hold the lock on the events while it is stopped.
        let direct = server.db.pool().connect_options().as_ref().clone();
        let pool = PgPoolOptions::new().connect_lazy_with(direct.options([("lock_timeout", "50")]));
        if !answer.can_be_saved {
            pool.close().await;
        }
        Self { lane, rest, pool }
    }
}

impl Server {
    /// Wait until Discord has the poll's request, and answer a member then.
    async fn a_reply_takes_the_lane(&self, poll: &ResponseGate) {
        poll.wait_for_request().await;
        let reply = self.lane.admit_reply().await.expect("take the lane");
        reply
            .finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .expect("give the lane back");
    }

    /// Let a run go on without the poll's answer for a while. Discord gives the answer then.
    async fn runs_until_answered(run: impl Future<Output = ()>, poll: &ResponseGate) {
        let mut run = std::pin::pin!(run);
        let done = tokio::time::timeout(Duration::from_millis(100), run.as_mut()).await;
        poll.release();
        if done.is_err() {
            run.await;
        }
    }

    /// One run of the scheduler, with the poll's answer at `step`, and one after it. Gives back
    /// how many reminders went out before the answer and after it, or `None` if the run has
    /// fewer steps. The poll can't be used again after that.
    async fn runs_with_an_answer(
        &self,
        Poll { lane, rest, pool }: &Poll,
        stop: &Stop,
        step: usize,
        answer: Answer,
    ) -> Option<[usize; 2]> {
        let shutdown = self.shutdown.subscribe();
        let (observation, gate) = (&self.context.observation, JobGate::default());
        let mut poll = std::pin::pin!(Kind::run_events_tick(
            pool,
            rest,
            self.guild,
            observation,
            &shutdown,
            &gate
        ));
        if answer.poll_waited {
            lane.before.step.choose(1);
            tokio::select! {
                _ = &mut poll => panic!("the poll did not wait"),
                () = lane.before.stopped.notified() => {}
            }
        }

        let before = self.reminders();
        stop.step.choose(step);
        let mut run = std::pin::pin!(self.scheduler_runs());
        let stopped = tokio::select! {
            () = &mut run => false,
            () = stop.stopped.notified() => true,
        };
        stop.step.choose(0);
        if !stopped {
            return None;
        }
        if answer.event_is_gone {
            self.discord_now_lists(json!([]));
        }
        lane.after.step.choose(usize::from(answer.poll_is_slow));
        lane.before.go_on();
        let mut polled = None;
        let lost = answer.poll_lost_the_lane;
        let held = lost.then(|| self.discord_holds_its_next_answer());
        if let Some(held) = &held {
            tokio::select! {
                result = &mut poll => panic!("the poll did not wait for its answer: {result:?}"),
                () = self.a_reply_takes_the_lane(held) => {}
            }
        } else {
            tokio::select! {
                result = &mut poll => polled = Some(result),
                () = lane.after.stopped.notified() => {}
            }
        }
        self.lane_is_free_again().await;
        // The bot learns nothing from any later read.
        self.discord_now_answers(ScriptedResponse::status(NO_ANSWER));
        let answered = self.reminders();
        stop.go_on();
        match held {
            Some(held) => Self::runs_until_answered(run, &held).await,
            None => run.await,
        }
        self.scheduler_runs().await;
        let after = self.reminders() - answered;
        if polled.is_none() {
            lane.after.go_on();
            polled = Some(poll.await);
        }
        // A read has six seconds. A slow poll can have used them up here, after its answer.
        assert!(
            answer.can_be_saved || answer.poll_is_slow || polled == Some(Err(ErrorClass::Database)),
            "{polled:?}"
        );
        Some([answered - before, after])
    }
}

/// Let Discord answer the poll before each step of a run, one at a time. Gives back the steps
/// that came out wrong.
async fn answer_before_every_step(answer: Answer) -> Vec<String> {
    let mut wrong = Vec::new();
    let Some(mut server) = Server::with_due_event(GUILD).await else {
        return wrong;
    };
    let database = BreakingDatabase::between(&mut server).await;
    let (lane, rest) = StoppingLane::of(&server);
    server.context.rest = rest;
    for (steps, stop) in [("statement", &database.stops), ("lane", &lane.before)] {
        let poll = Poll::of(&server, answer).await;
        let mut used_up = 0;
        for step in 1.. {
            server.starts_over().await;
            let sent = server.runs_with_an_answer(&poll, stop, step, answer).await;
            let Some([before, after]) = sent else {
                eprintln!("{} steps: {steps}, {answer:?}", step - 1);
                break;
            };
            if before + after == 0 && !server.attempts().await.is_empty() {
                used_up += 1;
            }
            let right = if answer.event_is_gone {
                after == 0 && used_up <= 1
            } else {
                before + after == 1
            };
            if !right {
                wrong.push(format!(
                    "{steps} {step}: {before} before, {after} after, {used_up} used up, {answer:?}"
                ));
            }
        }
        poll.pool.close().await;
    }
    database.pool.close().await;
    server.close().await;
    wrong
}

async fn answers_before_every_step(event_is_gone: bool) {
    let answer = Answer {
        event_is_gone,
        ..Answer::default()
    };
    let mut cases = [answer; 6];
    cases[1].poll_waited = true;
    cases[2].can_be_saved = true;
    (cases[3].can_be_saved, cases[3].poll_waited) = (true, true);
    cases[4].poll_is_slow = true;
    cases[5].poll_lost_the_lane = true;
    let cases = cases.map(|answer| tokio::spawn(answer_before_every_step(answer)));
    let mut wrong = Vec::new();
    for case in cases {
        wrong.extend(case.await.expect("steps of a run"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The poll and the reminder share only the lane, so Discord can answer the poll before any
/// step of a run: while the reminder waits for the database or for the lane, and right before
/// the message goes out. If the poll lost the lane, the reminder has to wait for the answer. An
/// event that is gone can come back, so only an answer after the claim may use up its attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_reminder_goes_out_after_the_poll_learns_that_the_event_is_gone() {
    answers_before_every_step(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_reminder_goes_out_once_when_the_poll_still_lists_the_event() {
    answers_before_every_step(false).await;
}

/// A member presses a button while the poll waits for Discord. The reply takes the lane from the
/// poll and gives it back, so the lane is free before the answer is there. There is no later run
/// before this event starts, so the reminder waits for the answer.
#[tokio::test]
async fn the_last_run_waits_for_the_answer_to_a_poll_that_lost_the_lane() {
    for still_listed in [true, false] {
        let Some(server) = Server::with_due_event(GUILD).await else {
            return;
        };
        let mut list = server.has_events(&[(EVENT, 10_000)]).await;
        if !still_listed {
            list = json!([]);
        }
        server.discord_now_lists(list);
        let held = server.discord_holds_its_next_answer();
        tokio::join!(server.poll_runs(), async {
            server.a_reply_takes_the_lane(&held).await;
            Server::runs_until_answered(server.scheduler_runs(), &held).await;
        });
        assert_eq!(server.reminders(), usize::from(still_listed));
        server.close().await;
    }
}

/// The scheduler stops waiting for a slow answer, and a shutdown or a timeout can cancel a
/// read. The answer still comes, and it counts.
#[tokio::test]
async fn an_answer_that_nobody_waits_for_anymore_still_counts() {
    let Some(server) = Server::with_due_event(GUILD).await else {
        return;
    };
    server.discord_now_lists(json!([]));
    let held = server.discord_holds_its_next_answer();
    tokio::select! {
        result = server.poll() => panic!("the poll did not wait for its answer: {result:?}"),
        () = held.wait_for_request() => {}
    }
    assert_eq!(server.requests(), [LIST]);
    server.discord_now_answers(ScriptedResponse::status(NO_ANSWER));
    held.release();
    server.lane_is_free_again().await;
    server.scheduler_runs().await;
    server.scheduler_runs().await;
    assert_eq!(server.reminders(), 0);
    server.close().await;
}

/// The message gets the lane only after the event has started.
#[tokio::test]
async fn no_reminder_goes_out_after_the_start() {
    let Some(mut server) = Server::with_due_event(GUILD).await else {
        return;
    };
    let (lane, rest) = StoppingLane::of(&server);
    server.context.rest = rest;
    server.has_events(&[(EVENT, 3_000)]).await;
    lane.before.step.choose(2); // The first one checks whether the lane is free.
    tokio::join!(server.scheduler_runs(), async {
        tokio::time::timeout(Duration::from_secs(5), lane.before.stopped.notified())
            .await
            .expect("the message asks for the lane");
        assert_eq!(server.attempts().await.len(), 2, "the reminder is claimed");
        tokio::time::sleep(Duration::from_secs(3)).await;
        lane.before.go_on();
    });
    assert_eq!(server.reminders(), 0);
    server.close().await;
}

/// The system clock can be set back or forward between two reads. The list that was asked for
/// later is still the newer one. A list that was asked for earlier can't replace it, neither in
/// memory nor in the database.
#[test]
fn a_changed_clock_does_not_bring_back_an_older_list() {
    let listed = ScheduledEvent {
        id: EVENT.to_owned(),
        name: "Games night".to_owned(),
        starts_at: "2026-12-28T20:00:00.000Z".to_owned(),
        ends_at: None,
        channel_id: Some(CHANNEL.to_owned()),
        description: None,
        status: EventStatus::Scheduled,
    };
    let start = (listed.id.clone(), listed.starts_at.clone());
    let newest = NewestEvents::default();
    let sent_at = tokio::time::Instant::now();
    let list = std::slice::from_ref(&listed);
    let stored = newest.learn_at(sent_at, 1_798_480_000_000, list);
    let stored = stored.expect("the first list");
    assert!(newest.agrees_with(&start, &stored));

    let later = newest.learn_at(sent_at + Duration::from_secs(60), 1_798_476_460_000, &[]);
    let later = later.expect("a newer list");
    assert!(later > stored, "{later} is not after {stored}");
    assert!(!newest.agrees_with(&start, &stored));
    for read_at in [1_798_480_000_000, 1_798_500_000_000] {
        assert_eq!(newest.learn_at(sent_at, read_at, list), None, "to save");
        assert!(!newest.agrees_with(&start, &stored));
    }
}
