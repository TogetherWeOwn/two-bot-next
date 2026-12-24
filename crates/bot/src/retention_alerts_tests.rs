//! The sender against a receiver that keeps the contract (#3310). All synthetic.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Mutex,
};

use hmac::{Hmac, KeyInit, Mac};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use two_bot_core::{internal_actions::body_hash, Secret};
use two_bot_cutover::retention::{
    handle_guild_delete, run_retention_with_cutover, RetentionMode, V12Cutover,
};
use two_bot_testsupport::TestDatabase;

use super::*;

const SERVER: &str = "555555555555555555";
const HOURS: u64 = 3600;

fn key() -> String {
    "synthetic-key-".repeat(3)
}

const ACCEPTED: &str = r#"{"accepted":true}"#;

#[derive(Clone)]
enum Answer {
    /// Store the alert, then confirm it.
    Confirm,
    /// Store the alert, then drop the connection.
    Vanish,
    /// Something else sends these bytes. The alert is not stored.
    Other(String),
    /// The same, but the last byte comes after the sender's time is over.
    Late(String),
}

fn reply(status: u16, body: &str) -> String {
    let length = body.len();
    format!("HTTP/1.1 {status} \r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}")
}

fn chunked(status: u16, body: &str) -> String {
    let length = body.len();
    format!(
        "HTTP/1.1 {status} \r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{length:x}\r\n{body}\r\n0\r\n\r\n"
    )
}

/// Stores each ID once and starts one review for it.
struct Receiver {
    pool: PgPool,
    url: String,
    answer: Mutex<Answer>,
    inbox: Mutex<BTreeMap<String, String>>,
    reviews: Mutex<Vec<String>>,
    requests: Mutex<Vec<String>>,
}

impl Receiver {
    async fn start(pool: &PgPool) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let receiver = Arc::new(Self {
            pool: pool.clone(),
            url: format!("http://{}/hook", listener.local_addr().unwrap()),
            answer: Mutex::new(Answer::Confirm),
            inbox: Mutex::default(),
            reviews: Mutex::default(),
            requests: Mutex::default(),
        });
        let served = Arc::clone(&receiver);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let (head, body) = loop {
                    assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
                    let text = String::from_utf8(request.clone()).unwrap();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = header(head, "content-length").parse::<usize>().unwrap();
                        if body.len() == length {
                            break (head.to_owned(), body.to_owned());
                        }
                    }
                };
                served.receive(&head, &body).await;
                let known = !served.store(&head, &body);
                let answer = served.answer.lock().unwrap().clone();
                match answer {
                    Answer::Vanish => {}
                    Answer::Confirm if known => send(&mut stream, &reply(200, ACCEPTED)).await,
                    Answer::Confirm => send(&mut stream, &chunked(202, ACCEPTED)).await,
                    Answer::Other(bytes) => send(&mut stream, &bytes).await,
                    Answer::Late(bytes) => {
                        let (first, last) = bytes.split_at(bytes.len() - 1);
                        send(&mut stream, first).await;
                        tokio::time::sleep(n8n_webhook::TIMEOUT + Duration::from_secs(1)).await;
                        send(&mut stream, last).await;
                    }
                }
            }
        });
        receiver
    }

    async fn receive(&self, head: &str, body: &str) {
        self.requests
            .lock()
            .unwrap()
            .push(format!("{head}\n{body}"));
        self.no_lock_is_held().await;
        let id = header(head, "idempotency-key");
        let at = header(head, "x-two-timestamp");
        let canonical = format!(
            "POST\n/retention-alert/v1\n{at}\n{id}\n{}",
            body_hash(body.as_bytes())
        );
        let tag = header(head, "x-two-signature")
            .strip_prefix("sha256=")
            .unwrap();
        Hmac::<sha2::Sha256>::new_from_slice(key().as_bytes())
            .unwrap()
            .chain_update(canonical)
            .verify_slice(&hex::decode(tag).unwrap())
            .unwrap();
        let age = OffsetDateTime::now_utc().unix_timestamp() - at.parse::<i64>().unwrap();
        assert!((0..300).contains(&age));
    }

    /// Whether the alert is stored now and was not before.
    fn store(&self, head: &str, body: &str) -> bool {
        if matches!(
            *self.answer.lock().unwrap(),
            Answer::Other(_) | Answer::Late(_)
        ) {
            return false;
        }
        let id = header(head, "idempotency-key").to_owned();
        let known = self.inbox.lock().unwrap().insert(id, body.into());
        match &known {
            None => self.reviews.lock().unwrap().push(body.into()),
            Some(known) => assert_eq!(known, body, "an ID never changes its body"),
        }
        known.is_none()
    }

    /// The sender waits for this answer now. Deletions must be able to go on.
    async fn no_lock_is_held(&self) {
        let mut tx = self.pool.begin().await.unwrap();
        // Autovacuum gives way after a second. The sender would hold its lock for longer.
        sqlx::raw_sql(
            "SET LOCAL lock_timeout = '3s';
             LOCK TABLE retention_alerts, retention_guild_purge_queue, members
             IN ACCESS EXCLUSIVE MODE",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    /// The delivery job of a bot process that has just started.
    fn sender(&self) -> Job {
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build(https);
        let mut target = Destination::parse("https://example.test/hook", key()).unwrap();
        target.url = Secret::new(self.url.parse().unwrap());
        delivery_job(self.pool.clone(), client, target)
    }
}

/// The sender may have hung up already.
async fn send(stream: &mut TcpStream, bytes: &str) {
    let _ = stream.write_all(bytes.as_bytes()).await;
}

fn header<'a>(head: &'a str, name: &str) -> &'a str {
    let mut fields = head.lines().filter_map(|line| line.split_once(": "));
    fields.find(|(field, _)| *field == name).unwrap().1
}

async fn database() -> Option<TestDatabase> {
    let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
        assert_ne!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        eprintln!("SKIP retention alert delivery: TWO_TEST_DATABASE_URL not set");
        return None;
    };
    let migrator = sqlx::migrate!("../cutover/migrations");
    Some(TestDatabase::create(&url, &migrator).await.unwrap())
}

/// Queue the purge of [`SERVER`], removed `hours` ago, and run retention once.
async fn retention(pool: &PgPool, hours: i32, bot_is_out: bool) {
    handle_guild_delete(pool, SERVER, None).await.unwrap();
    sqlx::query(
        "UPDATE retention_guild_purge_queue SET enqueued_at = now() - make_interval(hours => $1)",
    )
    .bind(hours)
    .execute(pool)
    .await
    .unwrap();
    let out = |guilds: &[String]| -> HashSet<String> {
        guilds.iter().filter(|_| bot_is_out).cloned().collect()
    };
    run_retention_with_cutover(pool, RetentionMode::Execute, V12Cutover::default(), out)
        .await
        .unwrap();
}

/// The next pass of the job is due.
async fn a_minute_passes(pool: &PgPool) {
    sqlx::query(
        "UPDATE retention_alerts SET next_attempt_at = next_attempt_at - interval '1 minute'",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn undelivered(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM retention_alerts")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn body(unconfirmed: u64, overdue: u64) -> String {
    format!(r#"{{"guild_purges_unconfirmed":{unconfirmed},"guild_purges_overdue":{overdue}}}"#)
}

#[test]
fn delivery_is_off_without_both_settings() {
    let settings = |url: Option<&str>, secret: Option<String>| {
        destination(|name| match name {
            "TWO_RETENTION_ALERT_WEBHOOK_URL" => url.map(str::to_owned),
            "TWO_RETENTION_ALERT_WEBHOOK_SECRET" => secret.clone(),
            _ => None,
        })
    };
    let url = Some("https://example.test/hook");
    assert!(settings(None, None).is_none());
    assert!(settings(url, None).is_none());
    assert!(settings(None, Some(key())).is_none());
    assert!(settings(Some("http://example.test/hook"), Some(key())).is_none());
    assert!(settings(url, Some(key())).is_some());
}

#[tokio::test]
async fn the_first_pass_after_a_run_delivers_its_alert() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let receiver = Receiver::start(pool).await;
    let sender = receiver.sender();

    retention(pool, 1, true).await;
    assert_eq!((sender.action)().await, Ok(()));
    assert!(receiver.requests.lock().unwrap().is_empty(), "no news");

    for (hours, bot_is_out) in [(1, false), (73, true), (73, false)] {
        retention(pool, hours, bot_is_out).await;
        assert_eq!((sender.action)().await, Ok(()));
        assert_eq!(undelivered(pool).await, 0);
        sqlx::query("DELETE FROM retention_guild_purge_queue")
            .execute(pool)
            .await
            .unwrap();
    }
    assert_eq!((sender.action)().await, Ok(()));
    let reviews = receiver.reviews.lock().unwrap().clone();
    assert_eq!(reviews, [body(1, 0), body(0, 1), body(1, 1)]);

    let requests = receiver.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for request in requests {
        assert!(!request.contains(SERVER) && !request.contains(&key()));
        let (head, body) = request.rsplit_once('\n').unwrap();
        let mut names: Vec<_> = head
            .lines()
            .skip(1)
            .map(|line| line.split(": ").next())
            .collect();
        names.sort_unstable();
        let expected = [
            "content-length",
            "content-type",
            "host",
            "idempotency-key",
            "x-two-signature",
            "x-two-timestamp",
        ];
        assert_eq!(names, expected.map(Some));
        let fields: BTreeMap<String, u64> = serde_json::from_str(body).unwrap();
        assert!(fields
            .keys()
            .eq(["guild_purges_overdue", "guild_purges_unconfirmed"]));
        let id = header(head, "idempotency-key").as_bytes();
        assert!(id.len() == 36 && id[14] == b'4' && b"89ab".contains(&id[19]));
        assert!(!id.iter().any(u8::is_ascii_uppercase));
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn an_alert_survives_failures_and_restarts_and_is_reviewed_once() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let receiver = Receiver::start(pool).await;
    retention(pool, 73, false).await;
    for (answer, result) in [
        (Answer::Other(reply(503, "")), Err(ErrorClass::Rest)),
        (Answer::Vanish, Err(ErrorClass::Rest)),
        (Answer::Confirm, Ok(())),
    ] {
        receiver.answer(answer);
        assert_eq!((receiver.sender().action)().await, result);
        assert_eq!(undelivered(pool).await, i64::from(result.is_err()));
        a_minute_passes(pool).await;
    }
    assert_eq!((receiver.sender().action)().await, Ok(()));
    assert_eq!(receiver.requests.lock().unwrap().len(), 3);
    assert_eq!(*receiver.reviews.lock().unwrap(), [body(1, 1)]);
    db.close().await.unwrap();
}

/// Anything in front of the receiver can answer with success. Only the receiver's own
/// words, whole and in time, mean that it stored the alert.
#[tokio::test]
async fn an_alert_stays_until_the_receiver_says_that_it_accepted_it() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let receiver = Receiver::start(pool).await;
    retention(pool, 73, false).await;
    let one_byte_short = reply(202, ACCEPTED).replace("content-length: 17", "content-length: 18");
    let mut answers = vec![
        ("no body", reply(204, "")),
        ("no body", reply(202, "")),
        ("a web page", reply(200, "<!doctype html><title>OK</title>")),
        ("not accepted", reply(202, r#"{"accepted":false}"#)),
        ("nothing about it", reply(202, "{}")),
        ("not a boolean", reply(202, r#"{"accepted":"true"}"#)),
        ("not an object", reply(202, "[true]")),
        ("twice", reply(202, r#"{"accepted":false,"accepted":true}"#)),
        (
            "more than that",
            reply(202, r#"{"accepted":true,"error":"full"}"#),
        ),
        ("two answers", reply(202, &ACCEPTED.repeat(2))),
        (
            "too long",
            reply(202, &format!("{ACCEPTED}{}", " ".repeat(9_000))),
        ),
        ("cut off", one_byte_short),
        ("cut off", chunked(202, ACCEPTED).replace("0\r\n\r\n", "")),
        ("another status", reply(201, ACCEPTED)),
        ("another status", reply(503, ACCEPTED)),
    ]
    .into_iter()
    .map(|(what, bytes)| (what, Answer::Other(bytes)))
    .collect::<Vec<_>>();
    answers.push(("late", Answer::Late(reply(202, ACCEPTED))));

    for (what, answer) in answers {
        receiver.answer(answer);
        let result = (receiver.sender().action)().await;
        assert_eq!(result, Err(ErrorClass::Rest), "{what}");
        assert_eq!(undelivered(pool).await, 1, "{what}");
        a_minute_passes(pool).await;
    }
    assert!(receiver.reviews.lock().unwrap().is_empty());
    receiver.answer(Answer::Confirm);
    assert_eq!((receiver.sender().action)().await, Ok(()));
    assert_eq!(undelivered(pool).await, 0);
    assert_eq!(*receiver.reviews.lock().unwrap(), [body(1, 1)]);

    let requests = receiver.requests.lock().unwrap().clone();
    let sent = requests.iter().map(|request| {
        let (head, body) = request.rsplit_once('\n').unwrap();
        (header(head, "idempotency-key"), body)
    });
    assert_eq!(sent.collect::<HashSet<_>>().len(), 1, "same ID and bytes");
    db.close().await.unwrap();
}

/// One alert for each of `counts`, a quarter of an hour apart, the oldest first. An outage
/// has left them with the oldest at the end of the line, unless they are new.
async fn waiting(pool: &PgPool, counts: std::ops::RangeInclusive<i64>, tried: bool) {
    sqlx::query(
        "INSERT INTO retention_alerts
             (guild_purges_unconfirmed, guild_purges_overdue, created_at, next_attempt_at)
         SELECT n, 0, at, CASE WHEN $3 THEN now() - n * interval '1 second' ELSE at END
         FROM (SELECT n, now() - ($2 + 1 - n) * interval '15 minutes' AS at
               FROM generate_series($1, $2) AS n) AS alert",
    )
    .bind(counts.start())
    .bind(counts.end())
    .bind(tried)
    .execute(pool)
    .await
    .unwrap();
}

fn count(body: &str) -> i64 {
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    body["guild_purges_unconfirmed"].as_i64().unwrap()
}

/// 48 hours without a receiver, and every run had news.
#[tokio::test]
async fn a_backlog_goes_out_as_soon_as_the_receiver_is_back() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let receiver = Receiver::start(pool).await;
    waiting(pool, 1..=193, true).await;
    receiver.answer(Answer::Other(reply(503, "")));
    let down = (receiver.sender().action)().await;
    assert_eq!(down, Err(ErrorClass::Rest));
    receiver.requests.lock().unwrap().clear();
    a_minute_passes(pool).await;

    receiver.answer(Answer::Confirm);
    assert_eq!((receiver.sender().action)().await, Ok(()));
    let sent = receiver.reviews.lock().unwrap().clone();
    assert_eq!(count(&sent[0]), 1, "the oldest goes first");
    assert_eq!(
        undelivered(pool).await,
        0,
        "and the others in the same pass"
    );
    assert_eq!(sent.len(), 193);
    assert_eq!(receiver.requests.lock().unwrap().len(), 193);
    db.close().await.unwrap();
}

/// Every answer takes five seconds and most alerts never get a good one. A pass has time
/// for seven. The others still go out, the oldest of them soon and a new one at once.
#[tokio::test]
async fn blocked_alerts_do_not_hold_up_the_others() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    waiting(pool, 1..=20, true).await;
    waiting(pool, 21..=21, false).await;
    let good = [15, 21];
    let clock = Mutex::new(OffsetDateTime::now_utc());
    let tried = Mutex::new(Vec::new());
    let send = |_, body: String, _| {
        *clock.lock().unwrap() += n8n_webhook::TIMEOUT;
        let count = count(&body);
        tried.lock().unwrap().push(count);
        std::future::ready(good.contains(&count))
    };
    let now = || *clock.lock().unwrap();
    let mut passes = Vec::new();
    for _ in 0..6 {
        assert_eq!(drain(pool, None, now, send).await, Err(ErrorClass::Rest));
        passes.push(std::mem::take(&mut *tried.lock().unwrap()));
        a_minute_passes(pool).await;
    }
    assert!(passes.iter().all(|pass| pass.len() == 7), "{passes:?}");
    assert!(passes.iter().all(|pass| pass[0] == 1), "{passes:?}");
    assert!(passes[0].contains(&21), "a new one: {passes:?}");
    let all = passes.concat().into_iter().collect::<HashSet<_>>();
    assert_eq!(all.len(), 21, "each had its turn: {passes:?}");
    assert_eq!(undelivered(pool).await, 19);
    db.close().await.unwrap();
}

/// The ten oldest alerts never get an answer, and the last try was a minute ago. The first
/// of them costs its five seconds, and then all the others go out at once.
#[tokio::test]
async fn the_others_go_on_while_the_oldest_is_blocked() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    waiting(pool, 1..=193, true).await;
    let clock = Mutex::new(OffsetDateTime::now_utc());
    let sent = Mutex::new(Vec::new());
    let send = |_, body: String, _| {
        let count = count(&body);
        let blocked = count <= 10;
        *clock.lock().unwrap() += match blocked {
            true => n8n_webhook::TIMEOUT,
            false => Duration::from_millis(50),
        };
        if !blocked {
            sent.lock().unwrap().push(count);
        }
        std::future::ready(!blocked)
    };
    let now = || *clock.lock().unwrap();
    assert_eq!(drain(pool, None, now, send).await, Err(ErrorClass::Rest));
    assert_eq!(sent.lock().unwrap().len(), 183);
    assert_eq!(undelivered(pool).await, 10);
    db.close().await.unwrap();
}

/// The database does not let go of an alert that the receiver has. The others still go.
#[tokio::test]
async fn an_alert_that_cannot_be_deleted_does_not_hold_up_the_others() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    let receiver = Receiver::start(pool).await;
    waiting(pool, 1..=6, false).await;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN RAISE EXCEPTION ''refused''; END';
         CREATE TRIGGER refuse BEFORE DELETE ON retention_alerts
         FOR EACH ROW WHEN (OLD.guild_purges_unconfirmed = 1) EXECUTE FUNCTION refuse()",
    )
    .execute(pool)
    .await
    .unwrap();
    for _ in 0..2 {
        let result = (receiver.sender().action)().await;
        assert_eq!(result, Err(ErrorClass::Database));
        assert_eq!(undelivered(pool).await, 1);
        a_minute_passes(pool).await;
    }
    assert_eq!(receiver.requests.lock().unwrap().len(), 7);
    assert_eq!(receiver.reviews.lock().unwrap().len(), 6, "one review each");
    db.close().await.unwrap();
}

/// No limit is in use. This shows what one would do.
#[tokio::test]
async fn past_a_limit_an_alert_waits_for_a_person() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    retention(pool, 73, false).await;
    let state = "SELECT concat_ws(' ', id, created_at, enqueued_at)
                 FROM retention_alerts, retention_guild_purge_queue";
    let before: String = sqlx::query_scalar(state).fetch_one(pool).await.unwrap();
    let created: OffsetDateTime = sqlx::query_scalar("SELECT created_at FROM retention_alerts")
        .fetch_one(pool)
        .await
        .unwrap();
    let limit = Duration::from_secs(24 * HOURS);
    let sent = Mutex::new(Vec::new());
    let send = |_, _, at| {
        sent.lock().unwrap().push(at);
        std::future::ready(false)
    };
    let first = created - Duration::from_secs(300);
    let last = created + limit - Duration::from_micros(1);
    for (now, result) in [
        (
            first - Duration::from_micros(1),
            ErrorClass::RecoveryRequired,
        ),
        (first, ErrorClass::Rest),
        (last, ErrorClass::Rest),
        (created + limit, ErrorClass::RecoveryRequired),
        (created + limit * 100, ErrorClass::RecoveryRequired),
    ] {
        assert_eq!(drain(pool, Some(limit), || now, send).await, Err(result));
        a_minute_passes(pool).await;
    }
    let clock = Mutex::new(vec![created + limit, last]);
    let now = || clock.lock().unwrap().pop().unwrap_or(created + limit);
    assert_eq!(
        drain(pool, Some(limit), now, send).await,
        Err(ErrorClass::RecoveryRequired),
        "the limit passed between the claim and the send"
    );
    a_minute_passes(pool).await;
    assert_eq!(*sent.lock().unwrap(), [first, last]);
    let after: String = sqlx::query_scalar(state).fetch_one(pool).await.unwrap();
    assert_eq!(after, before);

    assert_eq!(
        drain(pool, None, || created + limit * 100, send).await,
        Err(ErrorClass::Rest)
    );
    assert_eq!(sent.lock().unwrap().len(), 3, "no limit, no end");
    db.close().await.unwrap();
}

/// Alerts past a limit, or from the future, stay where a person finds them and never use
/// up a pass.
#[tokio::test]
async fn alerts_past_a_limit_do_not_hold_up_a_new_one() {
    let Some(db) = database().await else { return };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO retention_alerts
             (guild_purges_unconfirmed, guild_purges_overdue, created_at, next_attempt_at)
         SELECT 1, 0, now() - age * interval '1 day', now() - interval '1 day'
         FROM unnest(ARRAY[2, 2, 2, 2, 2, -1]) AS age",
    )
    .execute(pool)
    .await
    .unwrap();
    let old = "SELECT string_agg(alert::text, ' ' ORDER BY id) FROM retention_alerts AS alert";
    let before: String = sqlx::query_scalar(old).fetch_one(pool).await.unwrap();
    retention(pool, 73, true).await;
    let sent = Mutex::new(Vec::new());
    let send = |_, body, _| {
        sent.lock().unwrap().push(body);
        std::future::ready(true)
    };
    let day = Some(Duration::from_secs(24 * HOURS));
    assert_eq!(
        drain(pool, day, OffsetDateTime::now_utc, send).await,
        Err(ErrorClass::RecoveryRequired)
    );
    assert_eq!(*sent.lock().unwrap(), [body(0, 1)]);
    let after: String = sqlx::query_scalar(old).fetch_one(pool).await.unwrap();
    assert_eq!(after, before);
    db.close().await.unwrap();
}
