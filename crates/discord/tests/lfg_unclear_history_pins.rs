//! Builder-owned pins for the search for a lost LFG message when Discord's answer does
//! not say whether the message is there, when the bot's clock is wrong, and when the bot
//! stops before every sweep. An empty answer is also what a bot without Read Message
//! History gets.
//! Every sweep runs as after a restart. Only Discord is doubled.
#![cfg(feature = "db")]

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use time::{Duration, OffsetDateTime};
use two_bot_core::{
    lfg::{self, LfgPost, LfgStatus},
    lfg_store as store,
};
use two_bot_discord::{lfg_interactions::LfgInteractions, ActionExecutor};
use two_bot_testsupport::TestDatabase;

#[allow(dead_code)]
mod common;
use common::{MockRest, RestRequest, ScriptedResponse};

const GUILD: &str = "2222";
const CHANNEL: &str = "4444";
const BOT: u64 = 1111;
/// 2026-01-01T00:00:00Z on Discord's clock. All times below count from it.
const START: i64 = 1_767_225_600;
const MINUTE: i64 = 60;
const FAR: i64 = 1_000_000_000;
const DISCORD_EPOCH: i64 = 1_420_070_400;

fn at(second: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(START + second).unwrap()
}

/// The id that Discord gives at this time.
fn id_at(ms: i64) -> u64 {
    u64::try_from((START - DISCORD_EPOCH) * 1_000 + ms).unwrap() << 22
}

fn chat(ms: i64) -> Value {
    json!({"id": id_at(ms).to_string(), "channel_id": CHANNEL, "author": {"id": "3334"}})
}

fn unreadable(mut row: Value) -> Value {
    row.as_object_mut().unwrap().remove("author");
    row
}

/// The answers that do not say whether a message is there.
fn unclear_answers() -> [(&'static str, ScriptedResponse); 5] {
    let row = unreadable(chat(1_000));
    [
        ("403", ScriptedResponse::status(403)),
        ("404", ScriptedResponse::status(404)),
        ("empty", ScriptedResponse::json(200, json!([]))),
        ("no list", ScriptedResponse::json(200, json!({"id": "1"}))),
        ("unreadable row", ScriptedResponse::json(200, json!([row]))),
    ]
}

/// The page that Discord gives for this path, newest message first.
/// <https://docs.discord.com/developers/resources/message#get-channel-messages>
fn page_of(messages: &[Value], path: &str) -> Value {
    let bound = |name: &str| {
        let value = path
            .split(['?', '&'])
            .find_map(|part| part.strip_prefix(name))?;
        value.parse::<u64>().ok()
    };
    let id = |message: &Value| message["id"].as_str().unwrap().parse::<u64>().unwrap();
    let limit = usize::try_from(bound("limit=").unwrap()).unwrap();
    let after = bound("after=");
    let mut page: Vec<&Value> = messages
        .iter()
        .filter(|m| m["channel_id"] == path.split('/').nth(4).unwrap())
        .filter(|m| after.is_none_or(|after| id(m) > after))
        .filter(|m| bound("before=").is_none_or(|before| id(m) < before))
        .collect();
    page.sort_by_key(|m| id(m));
    if after.is_none() {
        page = page.split_off(page.len().saturating_sub(limit));
    }
    page.truncate(limit);
    page.reverse();
    json!(page)
}

/// A post whose message Discord accepted just before the bot stopped.
struct Lost {
    id: String,
    message: String,
}

#[derive(Clone, Default)]
struct Discord {
    messages: Arc<Mutex<Vec<Value>>>,
    /// The answer to the next history read only.
    next: Arc<Mutex<Option<ScriptedResponse>>>,
    /// The answer to every history read of a channel whose id starts with 9.
    closed: Arc<Mutex<Option<ScriptedResponse>>>,
    /// Optional override answer for non-GET edit requests.
    edit: Arc<Mutex<Option<ScriptedResponse>>>,
}

struct Fixture {
    db: TestDatabase,
    rest: MockRest,
    executor: ActionExecutor,
    discord: Discord,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("disposable test bootstrap required; no skip");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated disposable database");
        let discord = Discord::default();
        let answers = discord.clone();
        let rest = MockRest::with_responder(move |r| {
            if r.method != "GET" {
                return answers
                    .edit
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| ScriptedResponse::json(200, json!({"id": "1"})));
            }
            let closed = answers.closed.lock().unwrap().clone();
            let closed = closed.filter(|_| r.path.contains("/channels/9"));
            let page =
                || ScriptedResponse::json(200, page_of(&answers.messages.lock().unwrap(), &r.path));
            closed
                .or_else(|| answers.next.lock().unwrap().take())
                .unwrap_or_else(page)
        })
        .await;
        let executor = ActionExecutor::with_proxy("offline".into(), Some(rest.origin()))
            .expect("loopback executor");
        Self {
            db,
            rest,
            executor,
            discord,
        }
    }

    fn say(&self, messages: impl IntoIterator<Item = Value>) {
        self.discord.messages.lock().unwrap().extend(messages);
    }

    /// The command came at `ms`, and its message was sent after `delay`. The bot's clock is
    /// ahead by `ahead` seconds.
    async fn lose(&self, channel: &str, ms: i64, delay: i64, ahead: i64, starts: i64) -> Lost {
        let id = format!("lfg-{}", id_at(ms));
        let message = id_at(ms + delay).to_string();
        let row = LfgPost {
            id: id.clone(),
            guild_id: GUILD.into(),
            channel_id: channel.into(),
            message_id: None,
            title: "Offline raid".into(),
            starts_at: lfg::iso_millis_utc(at(starts)),
            status: LfgStatus::Open,
            created_by: "3333".into(),
            created_at: lfg::iso_millis_utc(at(ahead) + Duration::milliseconds(ms)),
            closed_at: None,
        };
        let roles = lfg::spec_roles(&id, &lfg::parse_role_spec("tank:Tank:2").expect("roles"));
        store::put_lfg(self.db.pool(), &row, &roles, true)
            .await
            .expect("seed post");
        let menu = json!({"type": 3, "custom_id": lfg::lfg_custom_id(&id)});
        self.say([json!({"id": message, "channel_id": channel,
            "author": {"id": BOT.to_string(), "bot": true}, "nonce": lfg::lfg_nonce(&id),
            "components": [{"type": 1, "components": [menu]}]})]);
        Lost { id, message }
    }

    async fn lose_at(&self, minute: i64) -> Lost {
        let ms = minute * MINUTE * 1_000;
        self.lose(CHANNEL, ms, 1_000, 0, FAR).await
    }

    /// The bot starts, sweeps once at this minute and stops again. The last sweep was long
    /// enough ago for another read.
    async fn sweep(&self, minute: i64) {
        sqlx::raw_sql(
            "UPDATE automation_audit_log SET created_at = created_at - interval '15 seconds'",
        )
        .execute(self.db.pool())
        .await
        .unwrap();
        let service = LfgInteractions::new(self.db.pool().clone());
        service
            .sweep_lifecycle(&self.executor, GUILD, BOT, at(minute * MINUTE), 20)
            .await
            .expect("sweep");
    }

    async fn saved(&self, post: &Lost) -> (LfgStatus, Option<String>) {
        let saved = store::get_lfg(self.db.pool(), GUILD, &post.id)
            .await
            .expect("read post")
            .expect("retained post");
        (saved.status, saved.message_id)
    }

    fn reads(&self, channel: &str) -> usize {
        let path = format!("/channels/{channel}/");
        let requests = self.rest.requests();
        let reads = requests.iter().filter(|r| r.method == "GET");
        reads.filter(|r| r.path.contains(&path)).count()
    }

    async fn finish(self) -> Vec<RestRequest> {
        let requests = self.rest.requests();
        self.rest.shutdown().await;
        drop(self.executor);
        self.db.close().await.expect("explicit fixture teardown");
        assert!(
            requests.iter().all(|r| r.method != "POST"),
            "never posted again"
        );
        requests
    }
}

fn open(post: &Lost) -> (LfgStatus, Option<String>) {
    (LfgStatus::Open, Some(post.message.clone()))
}

/// The first read says nothing about the messages. Both posts are still there after it,
/// and the next sweep finds both messages. If the posts are over by then, their menus are
/// turned off.
#[tokio::test]
async fn one_unclear_answer_ends_no_search() {
    let mut wrong = Vec::new();
    for (case, answer) in unclear_answers() {
        for (starts, status) in [(FAR, LfgStatus::Open), (0, LfgStatus::Closed)] {
            let f = Fixture::new().await;
            let mut posts = Vec::new();
            for minute in [0, 1] {
                let ms = minute * MINUTE * 1_000;
                posts.push(f.lose(CHANNEL, ms, 1_000, 0, starts).await);
            }
            *f.discord.next.lock().unwrap() = Some(answer.clone());
            f.sweep(30).await;
            f.sweep(31).await;
            for (nth, post) in posts.iter().enumerate() {
                let saved = f.saved(post).await;
                if saved != (status, Some(post.message.clone())) {
                    wrong.push(format!("{case}, {status:?}, post {nth}: {saved:?}"));
                }
            }
            let requests = f.finish().await;
            let off = requests.iter().filter(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                r.method == "PATCH" && body["components"] == json!([])
            });
            let (off, over) = (off.count(), status == LfgStatus::Closed);
            if off != if over { 2 } else { 0 } {
                wrong.push(format!("{case}, {status:?}: {off} menus turned off"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A full page has a row that cannot be read, and it stays that way. The message of one
/// post is on that page, that of the other one comes later.
#[tokio::test]
async fn an_unreadable_row_hides_no_other_message() {
    let f = Fixture::new().await;
    let early = f.lose_at(0).await;
    f.say((1..=120).map(|n| chat(2_000 + n * 1_000)));
    f.say([unreadable(chat(50_500))]);
    let late = f.lose_at(10).await;
    let mut saved = Vec::new();
    for minute in 20..23 {
        f.sweep(minute).await;
        saved.push((f.saved(&early).await, f.saved(&late).await));
    }
    let unknown = (LfgStatus::Open, None);
    assert_eq!(saved[0], (open(&early), unknown), "the first page");
    assert_eq!(saved[2], (open(&early), open(&late)));
    f.finish().await;
}

/// The row of the message itself cannot be read the first time. The page is full, so the
/// search must not go on behind it.
#[tokio::test]
async fn a_message_in_an_unreadable_row_is_looked_for_again() {
    let f = Fixture::new().await;
    let post = f.lose_at(0).await;
    f.say((1..=120).map(|n| chat(2_000 + n * 1_000)));
    let mut messages = f.discord.messages.lock().unwrap().clone();
    messages[0] = unreadable(messages[0].take());
    let page = page_of(
        &messages,
        &format!("/api/v10/channels/{CHANNEL}/messages?limit=100&after=1"),
    );
    *f.discord.next.lock().unwrap() = Some(ScriptedResponse::json(200, page));
    f.sweep(20).await;
    assert_eq!(f.saved(&post).await, (LfgStatus::Open, None));
    f.sweep(21).await;
    assert_eq!(f.saved(&post).await, open(&post));
    f.finish().await;
}

/// Discord shows what was written after the command, and the message is not there. The
/// next sweep does not look again.
#[tokio::test]
async fn a_readable_channel_proves_that_a_message_was_never_sent() {
    for later in [1, 150] {
        let f = Fixture::new().await;
        let post = f.lose_at(0).await;
        f.discord.messages.lock().unwrap().clear();
        f.say((1..=later).map(|n| chat(n * 10_000)));
        f.sweep(30).await;
        assert_eq!(f.saved(&post).await, (LfgStatus::Closed, None), "{later}");
        let reads = f.reads(CHANNEL);
        f.sweep(31).await;
        assert_eq!(f.reads(CHANNEL), reads, "{later}: not read again");
        f.finish().await;
    }
}

/// Discord never says anything about two posts. The bot asks four times in half an hour
/// and then closes them. A post in another channel does not wait for that.
#[tokio::test]
async fn a_channel_that_stays_unclear_is_read_four_times() {
    for (case, answer) in unclear_answers() {
        let f = Fixture::new().await;
        *f.discord.closed.lock().unwrap() = Some(answer);
        let hidden = [
            f.lose("9001", 0, 1_000, 0, FAR).await,
            f.lose("9001", 1_000, 1_000, 0, FAR).await,
        ];
        let valid = f.lose_at(1).await;
        let (mut read_at, mut closed_at) = (Vec::new(), Vec::new());
        for minute in 10..90 {
            let reads = f.reads("9001");
            f.sweep(minute).await;
            if f.reads("9001") > reads {
                read_at.push(minute);
            }
            for post in &hidden {
                let (status, message) = f.saved(post).await;
                assert_eq!(message, None, "{case}");
                if status == LfgStatus::Closed && closed_at.len() < hidden.len() {
                    closed_at.push(minute);
                }
            }
            assert_eq!(f.saved(&valid).await, open(&valid), "{case}");
        }
        assert_eq!(read_at, [10, 11, 21, 41], "{case}");
        assert_eq!(closed_at, [41, 41], "{case}");
        assert_eq!(f.reads("9001"), 4, "{case}: one read for both");
        f.finish().await;
    }
}

/// A post ends while the bot may not read its channel. It is closed on time all the same.
/// When the bot may read again, it turns the menu off.
#[tokio::test]
async fn a_post_ends_on_time_in_a_channel_that_stays_unclear() {
    for back_at in [45, i64::MAX] {
        let f = Fixture::new().await;
        *f.discord.closed.lock().unwrap() = Some(ScriptedResponse::status(403));
        let post = f.lose("9001", 0, 1_000, 0, 10 * MINUTE).await;
        let mut closed_at = None;
        for minute in 10..200 {
            if minute == back_at {
                *f.discord.closed.lock().unwrap() = None;
            }
            f.sweep(minute).await;
            if f.saved(&post).await.0 == LfgStatus::Closed {
                closed_at.get_or_insert(minute);
            }
        }
        assert_eq!(closed_at, Some(25), "fifteen minutes after its start");
        let (found, reads) = (f.saved(&post).await.1, f.reads("9001"));
        let requests = f.finish().await;
        let edits = requests.iter().filter(|r| r.method == "PATCH").count();
        if back_at == 45 {
            assert_eq!((found, edits), (Some(post.message), 1));
        } else {
            assert_eq!((found, edits), (None, 0));
        }
        assert!(reads <= 8, "{reads} reads");
    }
}

/// Many posts whose channels stay unclear are older than a valid one. More of them wait
/// than fit in one sweep. The valid one still gets its turn, and no channel is read more
/// than four times.
#[tokio::test]
async fn unclear_channels_do_not_hold_back_a_later_post() {
    let f = Fixture::new().await;
    *f.discord.closed.lock().unwrap() = Some(ScriptedResponse::json(200, json!([])));
    let mut hidden = Vec::new();
    for n in 0..45 {
        let channel = format!("9{n:03}");
        hidden.push((f.lose(&channel, n, 1_000, 0, FAR).await, channel));
        // The quota allows 20 open posts.
        set_status(&f, "closed").await;
    }
    let valid = f.lose_at(1).await;
    set_status(&f, "open").await;
    for minute in 10..13 {
        f.sweep(minute).await;
    }
    assert_eq!(f.saved(&valid).await, open(&valid));
    for minute in 13..90 {
        f.sweep(minute).await;
    }
    for (post, channel) in &hidden {
        assert_eq!(f.saved(post).await, (LfgStatus::Closed, None));
        assert_eq!(f.reads(channel), 4, "{channel}");
    }
    f.finish().await;
}

async fn set_status(f: &Fixture, status: &str) {
    sqlx::query("UPDATE lfg_posts SET status = $1")
        .bind(status)
        .execute(f.db.pool())
        .await
        .unwrap();
}

/// The clock of the bot is wrong by this many seconds. One read reaches the message.
#[tokio::test]
async fn a_wrong_clock_hides_no_message() {
    let mut wrong = Vec::new();
    for ahead in [0, 50, 90, 600, -90] {
        let f = Fixture::new().await;
        f.say((1..=30).map(|n| chat(-60_000 + n * 1_900)));
        let post = f.lose(CHANNEL, 0, 1_000, ahead, FAR).await;
        f.say((1..=30).map(|n| chat(1_000 + n * 30_000)));
        f.sweep(20).await;
        let saved = f.saved(&post).await;
        if saved != open(&post) {
            wrong.push(format!("{ahead} seconds ahead: {saved:?}"));
        }
        f.finish().await;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The message comes after 250 others, and the bot restarts before each of six sweeps.
#[tokio::test]
async fn a_restart_before_every_sweep_does_not_start_the_search_again() {
    let f = Fixture::new().await;
    f.say((1..=250).map(|n| chat(n * 10)));
    let post = f.lose(CHANNEL, 0, 3_000, 0, FAR).await;
    for minute in 20..26 {
        f.sweep(minute).await;
    }
    assert_eq!(f.saved(&post).await, open(&post));
    assert!(f.reads(CHANNEL) <= 3, "one read for each hundred messages");
    f.finish().await;
}

/// A departed signup on a still-lost open post must not trigger history reads before the
/// orphan age or during search backoff; once the message is recovered, the departed seat
/// is freed on that sweep.
#[tokio::test]
async fn departed_signup_does_not_bypass_orphan_age_or_search_backoff() {
    let f = Fixture::new().await;
    let post = f.lose(CHANNEL, 0, 1_000, 0, FAR).await;
    sqlx::query(
        "INSERT INTO lfg_signups (lfg_id, user_id, role_key, joined_at)
         VALUES ($1, '7777', 'tank', $2)",
    )
    .bind(&post.id)
    .bind(at(10))
    .execute(f.db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO members (guild_id, member_id, left_at)
         VALUES ($1, '7777', $2)",
    )
    .bind(GUILD)
    .bind(at(20))
    .execute(f.db.pool())
    .await
    .unwrap();

    for minute in 1..5 {
        f.sweep(minute).await;
    }
    assert_eq!(
        f.reads(CHANNEL),
        0,
        "lost post under orphan age must not be searched early"
    );

    *f.discord.next.lock().unwrap() = Some(ScriptedResponse::status(403));
    f.sweep(5).await;
    assert_eq!(f.reads(CHANNEL), 1);
    *f.discord.next.lock().unwrap() = Some(ScriptedResponse::status(403));
    f.sweep(6).await;
    assert_eq!(f.reads(CHANNEL), 2);
    for minute in 7..16 {
        f.sweep(minute).await;
    }
    assert_eq!(
        f.reads(CHANNEL),
        2,
        "10-minute search backoff after 2 unclear answers must not be bypassed by a departed signup"
    );

    f.sweep(16).await;
    assert_eq!(f.saved(&post).await, open(&post));
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM lfg_signups WHERE lfg_id = $1")
        .bind(&post.id)
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0, "departed signup freed upon recovery");
    f.finish().await;
}

/// If Discord deletes the message after the history snapshot and before the recovery PATCH,
/// definitive Unknown Message closes the recovered open post instead of leaving it open.
#[tokio::test]
async fn deleted_message_during_recovery_closes_open_post() {
    let f = Fixture::new().await;
    let post = f.lose(CHANNEL, 0, 1_000, 0, FAR).await;
    *f.discord.edit.lock().unwrap() = Some(ScriptedResponse::json(
        404,
        json!({"code": 10008, "message": "Unknown Message"}),
    ));
    f.sweep(20).await;
    assert_eq!(
        f.saved(&post).await,
        (LfgStatus::Closed, Some(post.message.clone()))
    );
    let pending: bool =
        sqlx::query_scalar("SELECT close_refresh_pending FROM lfg_posts WHERE id = $1")
            .bind(&post.id)
            .fetch_one(f.db.pool())
            .await
            .unwrap();
    assert!(!pending);
    f.finish().await;
}

/// A malformed 200 receipt on the initial recovery PATCH must not settle the edit;
/// it arms durable repair so the next sweep retries and closes on Unknown Message.
#[tokio::test]
async fn malformed_recovery_edit_retries_and_closes_when_deleted() {
    let f = Fixture::new().await;
    let post = f.lose(CHANNEL, 0, 1_000, 0, FAR).await;
    *f.discord.edit.lock().unwrap() = Some(ScriptedResponse::json(200, json!({})));
    f.sweep(20).await;
    assert_eq!(f.saved(&post).await, open(&post));
    let pending: bool =
        sqlx::query_scalar("SELECT close_refresh_pending FROM lfg_posts WHERE id = $1")
            .bind(&post.id)
            .fetch_one(f.db.pool())
            .await
            .unwrap();
    assert!(pending, "malformed 200 receipt must keep repair pending");

    *f.discord.edit.lock().unwrap() = Some(ScriptedResponse::json(
        404,
        json!({"code": 10008, "message": "Unknown Message"}),
    ));
    f.sweep(30).await;
    assert_eq!(
        f.saved(&post).await,
        (LfgStatus::Closed, Some(post.message.clone()))
    );
    let pending: bool =
        sqlx::query_scalar("SELECT close_refresh_pending FROM lfg_posts WHERE id = $1")
            .bind(&post.id)
            .fetch_one(f.db.pool())
            .await
            .unwrap();
    assert!(!pending);
    f.finish().await;
}

/// If the runtime lock is held (e.g. by a concurrent deletion) when recovery binds an open
/// post, the delayed verification intent avoids an extra edit on the immediate next tick
/// yet still verifies and closes the deleted post once the delay elapses.
#[tokio::test]
async fn locked_recovery_still_verifies_and_closes_deleted_open_post_after_delay() {
    let f = Fixture::new().await;
    let post = f.lose(CHANNEL, 0, 1_000, 0, FAR).await;
    let mut holder = f.db.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("lfg-runtime:{GUILD}:{}", post.id))
        .execute(&mut *holder)
        .await
        .unwrap();

    f.sweep(20).await;
    assert_eq!(f.saved(&post).await, open(&post));
    holder.rollback().await.unwrap();

    *f.discord.edit.lock().unwrap() = Some(ScriptedResponse::json(
        404,
        json!({"code": 10008, "message": "Unknown Message"}),
    ));
    f.sweep(21).await;
    assert_eq!(
        f.saved(&post).await,
        open(&post),
        "delayed verification does not issue an immediate extra edit at +1 min"
    );

    f.sweep(25).await;
    assert_eq!(
        f.saved(&post).await,
        (LfgStatus::Closed, Some(post.message.clone()))
    );
    let pending: bool =
        sqlx::query_scalar("SELECT close_refresh_pending FROM lfg_posts WHERE id = $1")
            .bind(&post.id)
            .fetch_one(f.db.pool())
            .await
            .unwrap();
    assert!(!pending);
    f.finish().await;
}

/// Closing an open unposted LFG post after history search returns Absent emits
/// a structured warning, increments the bounded metric, and records one
/// idempotent `lfg.close_unposted` audit row without re-posting (#3499).
#[tokio::test]
async fn closing_an_unposted_post_records_audit_warn_and_metric() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl<'a> MakeWriter<'a> for Capture {
        type Writer = CaptureWriter;
        fn make_writer(&'a self) -> Self::Writer {
            CaptureWriter(Arc::clone(&self.0))
        }
    }
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("capture").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn suppressed_count() -> u64 {
        let text = two_bot_core::metrics::global().render(None);
        text.lines()
            .find_map(|line| {
                line.strip_prefix(
                    "two_bot_unconfirmed_posts_suppressed_total{kind=\"lfg_create\"} ",
                )
                .and_then(|value| value.parse::<u64>().ok())
            })
            .expect("lfg_create suppressed counter present")
    }

    let f = Fixture::new().await;
    let id = format!("lfg-{}", id_at(0));
    let row = LfgPost {
        id: id.clone(),
        guild_id: GUILD.into(),
        channel_id: CHANNEL.into(),
        message_id: None,
        title: "Never sent raid".into(),
        starts_at: lfg::iso_millis_utc(at(FAR)),
        status: LfgStatus::Open,
        created_by: "3333".into(),
        created_at: lfg::iso_millis_utc(at(0)),
        closed_at: None,
    };
    let roles = lfg::spec_roles(&id, &lfg::parse_role_spec("tank:Tank:2").expect("roles"));
    store::put_lfg(f.db.pool(), &row, &roles, true)
        .await
        .expect("seed post");
    // Seed one unrelated message so channel history is non-empty and returns Absent.
    f.say([json!({
        "id": id_at(1_000).to_string(),
        "channel_id": CHANNEL,
        "author": {"id": "4444", "bot": false},
        "nonce": null,
        "components": []
    })]);

    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let before = suppressed_count();

    f.sweep(20).await;
    let saved = store::get_lfg(f.db.pool(), GUILD, &id)
        .await
        .expect("read post")
        .expect("retained post");
    assert_eq!(saved.status, LfgStatus::Closed);
    assert_eq!(saved.message_id, None);
    assert!(suppressed_count() >= before + 1);

    let audits: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT action, outcome, reason FROM announcements_audit_log
          WHERE guild_id = $1 AND target_key = $2 ORDER BY id",
    )
    .bind(GUILD)
    .bind(&id)
    .fetch_all(f.db.pool())
    .await
    .expect("read audits");
    assert_eq!(
        audits,
        vec![(
            "lfg.close_unposted".to_owned(),
            "unposted".to_owned(),
            Some("message_missing_after_orphan_age".to_owned()),
        )]
    );

    let text = String::from_utf8_lossy(&capture.0.lock().expect("capture")).into_owned();
    assert!(
        text.lines()
            .any(|line| line.contains("WARN") && line.contains("closed_unposted")),
        "expected closed_unposted WARN, got: {text}"
    );

    // Sweeping again stays idempotent (still one audit row and no extra warn).
    f.sweep(30).await;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM announcements_audit_log
          WHERE guild_id = $1 AND target_key = $2 AND action = 'lfg.close_unposted'",
    )
    .bind(GUILD)
    .bind(&id)
    .fetch_one(f.db.pool())
    .await
    .expect("count audits");
    assert_eq!(count, 1);

    // `finish()` also asserts zero POST requests were issued.
    f.finish().await;
}

/// Closing an expired open unposted LFG post via `close_ended` (before
/// `sweep_lifecycle_row`) also emits a structured warning, increments the
/// bounded metric, and records one idempotent `lfg.close_unposted` audit row
/// without re-posting (#3499).
#[tokio::test]
async fn close_ended_on_unposted_post_records_audit_warn_and_metric() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl<'a> MakeWriter<'a> for Capture {
        type Writer = CaptureWriter;
        fn make_writer(&'a self) -> Self::Writer {
            CaptureWriter(Arc::clone(&self.0))
        }
    }
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("capture").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn suppressed_count() -> u64 {
        let text = two_bot_core::metrics::global().render(None);
        text.lines()
            .find_map(|line| {
                line.strip_prefix(
                    "two_bot_unconfirmed_posts_suppressed_total{kind=\"lfg_create\"} ",
                )
                .and_then(|value| value.parse::<u64>().ok())
            })
            .expect("lfg_create suppressed counter present")
    }

    let f = Fixture::new().await;
    let id = format!("lfg-{}", id_at(10_000));
    let row = LfgPost {
        id: id.clone(),
        guild_id: GUILD.into(),
        channel_id: CHANNEL.into(),
        message_id: None,
        title: "Expired unposted raid".into(),
        starts_at: lfg::iso_millis_utc(at(0)),
        status: LfgStatus::Open,
        created_by: "3333".into(),
        created_at: lfg::iso_millis_utc(at(0)),
        closed_at: None,
    };
    let roles = lfg::spec_roles(&id, &lfg::parse_role_spec("tank:Tank:2").expect("roles"));
    store::put_lfg(f.db.pool(), &row, &roles, true)
        .await
        .expect("seed post");
    f.say([json!({
        "id": id_at(1_000).to_string(),
        "channel_id": CHANNEL,
        "author": {"id": "4444", "bot": false},
        "nonce": null,
        "components": []
    })]);

    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let before = suppressed_count();

    // At minute 20 (> 15-minute expiry grace), `close_ended` closes the post first.
    f.sweep(20).await;
    let saved = store::get_lfg(f.db.pool(), GUILD, &id)
        .await
        .expect("read post")
        .expect("retained post");
    assert_eq!(saved.status, LfgStatus::Closed);
    assert_eq!(saved.message_id, None);
    assert!(suppressed_count() >= before + 1);

    let audits: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT action, outcome, reason FROM announcements_audit_log
          WHERE guild_id = $1 AND target_key = $2 ORDER BY id",
    )
    .bind(GUILD)
    .bind(&id)
    .fetch_all(f.db.pool())
    .await
    .expect("read audits");
    assert_eq!(
        audits,
        vec![(
            "lfg.close_unposted".to_owned(),
            "unposted".to_owned(),
            Some("message_unconfirmed_at_expiry".to_owned()),
        )]
    );

    let text = String::from_utf8_lossy(&capture.0.lock().expect("capture")).into_owned();
    assert!(
        text.lines()
            .any(|line| line.contains("WARN") && line.contains("closed_unposted")),
        "expected closed_unposted WARN, got: {text}"
    );

    f.sweep(30).await;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM announcements_audit_log
          WHERE guild_id = $1 AND target_key = $2 AND action = 'lfg.close_unposted'",
    )
    .bind(GUILD)
    .bind(&id)
    .fetch_one(f.db.pool())
    .await
    .expect("count audits");
    assert_eq!(count, 1);

    f.finish().await;
}
