//! The stored events are not always the newest thing the bot knows: Discord can have answered
//! since, and saving that answer can have failed. So a reminder must not go out just because a
//! step before it failed. These tests break every database step of a run once, one at a time.
//! Nobody is reminded of an event that Discord no longer lists, and an event that it still
//! lists gets its reminder a run later at most.

use std::{io, sync::atomic::AtomicUsize};

use sqlx::postgres::{PgPoolOptions, PgSslMode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use super::*;

const NO_ANSWER: u16 = 403;

/// The scheduler's database, with a connection that breaks when it sends one chosen statement.
struct BreakingDatabase {
    pool: PgPool,
    /// The statement that breaks, counted from the next one. With 0, none does.
    breaks_at: Arc<AtomicUsize>,
}

impl BreakingDatabase {
    async fn between(server: &mut Server) -> Self {
        let direct = server.db.pool().connect_options();
        let address = (direct.get_host().to_owned(), direct.get_port());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("relay");
        let port = listener.local_addr().expect("relay address").port();
        let breaks_at = Arc::new(AtomicUsize::new(0));
        let left = breaks_at.clone();
        tokio::spawn(async move {
            while let Ok((bot, _)) = listener.accept().await {
                let database = TcpStream::connect(&address).await.expect("PostgreSQL");
                tokio::spawn(relay(bot, database, left.clone()));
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
        Self { pool, breaks_at }
    }

    /// One run of the scheduler. False if it sent fewer statements than `step`.
    async fn run_breaks_at(&self, step: usize, server: &Server) -> bool {
        let requests = server.requests().len();
        self.breaks_at.store(step, Ordering::SeqCst);
        let result = run(&server.context, &server.shutdown.subscribe()).await;
        let broke = self.breaks_at.swap(0, Ordering::SeqCst) == 0;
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
async fn relay(bot: TcpStream, database: TcpStream, left: Arc<AtomicUsize>) -> io::Result<()> {
    bot.set_nodelay(true)?;
    database.set_nodelay(true)?;
    let (mut from_bot, mut to_bot) = bot.into_split();
    let (mut from_database, mut to_database) = database.into_split();
    let statements = async {
        let mut message = Vec::new(); // The first message starts with its length, not a kind.
        loop {
            let length = from_bot.read_u32().await?;
            // "Bind" comes before each prepared statement, and "Query" is any other one.
            let is_statement = matches!(message[..], [b'B' | b'Q']);
            if is_statement
                && left.load(Ordering::SeqCst) > 0
                && left.fetch_sub(1, Ordering::SeqCst) == 1
            {
                return Ok::<(), io::Error>(());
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
