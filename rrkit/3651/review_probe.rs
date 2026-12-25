//! Independent reviewer probes for #3651. Self-contained, so the common part also compiles on main.
use std::sync::Mutex;

use serde_json::{json, Value};
use tokio::time::{sleep, timeout, Instant};
use two_bot_core::{
    put_scheduled,
    router::RouterGates,
    send_admission::{PgSendAdmission, SendAdmission},
    sticky::{store, ActivityOutcome, PutSticky},
    ScheduledWrite,
};
use two_bot_testsupport::TestDatabase;

use super::*;
use crate::{
    command_runtime::{router_with_commands, CommandRuntime},
    command_runtime_tests::message,
    discord_test_common::{MockRest, RestRequest, ScriptedResponse},
};

const G: &str = "700";
const C: &str = "800";
const BASE_ID: u64 = 8_000_000_000_000_000_000;
const TOKEN: &str = "independent-review-token";
const S: u64 = 1_000;

#[derive(Default)]
struct State {
    next: u64,
    shown: Vec<(u64, String)>,
    log: Vec<(Instant, String)>,
    post_delay_ms: u64,
    /// statuses for sticky posts, front first; 0 = normal, 503 = posted but answer lost
    sticky_post: Vec<u16>,
    /// statuses for deletes, front first
    delete: Vec<u16>,
}

struct Bench {
    db: TestDatabase,
    st: Arc<Mutex<State>>,
    mock: MockRest,
    rest: ActionExecutor,
    bot: Arc<CommandRuntime>,
    t0: u64,
}

fn respond(st: &Mutex<State>, r: &RestRequest) -> ScriptedResponse {
    let mut s = st.lock().unwrap();
    let path = r.path.strip_prefix("/api/v10/channels/800/messages").unwrap_or_else(|| panic!("route {}", r.path));
    if r.method == "DELETE" {
        let id: u64 = path[1..].parse().unwrap();
        s.log.push((Instant::now(), format!("DELETE {}", id - BASE_ID)));
        let code = if s.delete.is_empty() { 0 } else { s.delete.remove(0) };
        match code {
            0 => {}
            429 => return ScriptedResponse::rate_limited(0.3, "0.3"),
            other => return ScriptedResponse::status(other),
        }
        s.shown.retain(|(i, _)| *i != id);
        return ScriptedResponse::status(204);
    }
    assert_eq!(r.method, "POST");
    let body: Value = serde_json::from_slice(&r.body).unwrap();
    let text = body["content"].as_str().unwrap().to_owned();
    s.log.push((Instant::now(), format!("POST {text}")));
    let code = if text == "rules" && !s.sticky_post.is_empty() { s.sticky_post.remove(0) } else { 0 };
    if code == 403 {
        return ScriptedResponse::status(403);
    }
    s.next += 1;
    let id = BASE_ID + s.next;
    s.shown.push((id, text));
    if code == 503 {
        return ScriptedResponse::status(503);
    }
    ScriptedResponse::json(200, json!({"id": id.to_string()})).delayed(Duration::from_millis(s.post_delay_ms))
}

impl Bench {
    /// `rules` is in the channel as message +0, posted `age_s` seconds ago.
    async fn new(cooldown: u64, age_s: u64) -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("probe needs a database");
        crate::gateway::ensure_crypto_provider();
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations")).await.unwrap();
        let st = Arc::new(Mutex::new(State::default()));
        st.lock().unwrap().shown.push((BASE_ID, "rules".into()));
        let s2 = st.clone();
        let mock = MockRest::with_responder(move |r| respond(&s2, r)).await;
        let lane = Arc::new(PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap());
        let rest = ActionExecutor::with_admission(TOKEN.to_owned(), Some(mock.origin()), lane).unwrap();
        let gates = RouterGates {
            configured_guild: Some(700), scorecard: false, automations: true, announcements: false,
            moderation: false, voice: false, voice_assistant: false, tickets: false, self_roles: false,
            onboarding_picker: false, session_picker: false,
        };
        let bot = CommandRuntime::new(db.pool().clone(), rest.clone(), router_with_commands(gates), 700, true);
        let b = Self { db, st, mock, rest, bot, t0: now_ms() };
        store::put_sticky(b.db.pool(), &PutSticky {
            guild_id: G, channel_id: C, body: "rules", debounce_seconds: cooldown, enabled: true,
            actor_id: "1", now_ms: (b.t0 - age_s * S) as i64,
        }).await.unwrap();
        sqlx::query("UPDATE sticky_messages SET last_message_id=$1, last_posted_at=to_timestamp($2::float8/1000)")
            .bind(BASE_ID.to_string()).bind((b.t0 - age_s * S) as i64).execute(b.db.pool()).await.unwrap();
        b
    }
    async fn schedule(&self, id: &str, text: &str, due: u64, every: Option<i64>) {
        let at = format_iso_ms(self.t0);
        assert!(put_scheduled(self.db.pool(), &ScheduledWrite {
            id: id.into(), guild_id: G.into(), channel_id: C.into(), body: text.into(),
            next_run_at: format_iso_ms(due), interval_seconds: every, enabled: true,
            created_by: "1".into(), created_at: at.clone(), updated_by: "1".into(), updated_at: at,
        }).await.unwrap());
    }
    async fn tick(&self, now: u64) -> Result<(), ErrorClass> {
        let from = Instant::now();
        tick(self.db.pool(), &self.rest, G, move || now + from.elapsed().as_millis() as u64).await
    }
    fn shown(&self) -> Vec<(u64, String)> {
        self.st.lock().unwrap().shown.iter().map(|(i, t)| (i - BASE_ID, t.clone())).collect()
    }
    fn texts(&self) -> Vec<String> { self.shown().into_iter().map(|x| x.1).collect() }
    fn count(&self, what: &str) -> usize {
        self.st.lock().unwrap().log.iter().filter(|(_, l)| l == what).count()
    }
    async fn row(&self) -> (Option<u64>, bool, Option<String>) {
        let (id, locked, claim): (Option<String>, bool, Option<String>) = sqlx::query_as(
            "SELECT last_message_id, delivery_uncertain, claim_token FROM sticky_messages")
            .fetch_one(self.db.pool()).await.unwrap();
        (id.map(|i| i.parse::<u64>().unwrap() - BASE_ID), locked, claim)
    }
    async fn audits(&self) -> Vec<(String, Option<String>)> {
        sqlx::query_as("SELECT outcome, reason FROM automation_audit_log WHERE action='sticky.run' ORDER BY created_at")
            .fetch_all(self.db.pool()).await.unwrap()
    }
    async fn show(&self, label: &str) {
        println!("OBSERVED {label}: channel={:?} saved={:?} audits={:?}", self.shown(), self.row().await, self.audits().await);
    }
    /// One sticky, last, saved id equal to the visible one, unlocked and unclaimed.
    async fn good(&self) {
        let shown = self.shown();
        assert_eq!(shown.iter().filter(|x| x.1 == "rules").count(), 1, "{shown:?}");
        let last = shown.last().unwrap();
        assert_eq!(last.1, "rules", "{shown:?}");
        assert_eq!(self.row().await, (Some(last.0), false, None));
    }
    async fn heard(&self, id: u64, from_bot: bool) -> ActivityOutcome {
        let mut m = message(1, 800, from_bot, Some(700));
        m.id = twilight_model::id::Id::new(BASE_ID + id);
        self.bot.on_message(&m).await
    }
    async fn replay_all(&self) {
        for (id, _) in self.shown() {
            assert_eq!(self.heard(id, true).await, ActivityOutcome::None);
        }
    }
    /// Another process with the same token takes the lane between the sticky's post and the
    /// delete of its old copy, and keeps it for `ms`.
    async fn contend(&self, ms: u64) {
        self.st.lock().unwrap().post_delay_ms = 150;
        timeout(Duration::from_secs(20), async {
            while self.count("POST rules") == 0 { sleep(Duration::from_millis(2)).await; }
        }).await.unwrap();
        let mut row = self.db.pool().begin().await.unwrap();
        sqlx::query("SELECT 1 FROM sticky_messages FOR UPDATE").execute(&mut *row).await.unwrap();
        let other = PgSendAdmission::new(self.db.pool().clone(), TOKEN).unwrap();
        let permit = timeout(Duration::from_secs(5), async {
            loop {
                match other.admit().await { Ok(p) => break p, Err(_) => sleep(Duration::from_millis(3)).await }
            }
        }).await.unwrap();
        assert_eq!(self.st.lock().unwrap().log.iter().filter(|(_, l)| l.starts_with("DELETE")).count(), 0);
        let began = Instant::now();
        row.commit().await.unwrap();
        sleep(Duration::from_millis(ms)).await;
        permit.complete(None).await.unwrap();
        let end = Instant::now();
        sleep(Duration::from_millis(200)).await;
        let del = self.st.lock().unwrap().log.iter().find(|(_, l)| l.starts_with("DELETE")).map(|x| x.0);
        println!("CONTENTION held={:?} delete_after_release={:?}", end - began, del.map(|d| d.saturating_duration_since(end)));
        if let Some(d) = del { assert!(d >= began + Duration::from_millis(ms), "delete went out while the lane was taken"); }
    }
    async fn close(self) { drop(self.bot); self.mock.shutdown().await; self.db.close().await.unwrap(); }
}

/// #3646 steps, then many replays and cooldowns.
#[tokio::test]
async fn p01_quiet_channel_and_replays_over_cooldowns() {
    let b = Bench::new(5, 60).await;
    b.schedule("a", "event tonight", b.t0, None).await;
    b.tick(b.t0).await.unwrap();
    b.replay_all().await;
    sleep(Duration::from_secs(6)).await;
    b.show("quiet channel").await;
    assert_eq!(b.texts(), ["event tonight", "rules"]);
    b.good().await;
    for n in 1..=12 {
        b.tick(b.t0 + n * 15 * S).await.unwrap();
        b.replay_all().await;
        b.good().await;
    }
    assert_eq!((b.count("POST rules"), b.count("POST event tonight")), (1, 1));
    b.show("after 12 more ticks and replays").await;
    b.close().await;
}

async fn ticker_contended(ms: u64) -> Bench {
    let b = Bench::new(5, 60).await;
    b.schedule("a", "event tonight", b.t0, None).await;
    let (r, ()) = tokio::join!(b.tick(b.t0), b.contend(ms));
    r.unwrap();
    b.show(&format!("ticker, lane busy {ms} ms at the delete")).await;
    b
}

#[tokio::test]
async fn p02_brief_contention_300ms() { let b = ticker_contended(300).await; assert_eq!(b.texts(), ["event tonight", "rules"]); b.good().await; b.close().await; }
#[tokio::test]
async fn p03_brief_contention_2000ms() { let b = ticker_contended(2_000).await; assert_eq!(b.texts(), ["event tonight", "rules"]); b.good().await; b.close().await; }

/// Characterises the documented limit and whether anything removes the leftover later.
#[tokio::test]
async fn p04_long_contention_3500ms_ticker() {
    let b = ticker_contended(3_500).await;
    assert_eq!(b.texts(), ["rules", "event tonight", "rules"]);
    assert_eq!(b.row().await, (Some(2), false, None));
    for n in 1..=4 { b.tick(b.t0 + n * 60 * S).await.unwrap(); }
    assert_eq!(b.texts(), ["rules", "event tonight", "rules"], "no repost loop");
    b.show("later ticks").await;
    b.close().await;
}

/// The same limit on the member path, which main already has.
#[tokio::test]
async fn p05_long_contention_3500ms_member_path() {
    let b = Bench::new(5, 60).await;
    b.st.lock().unwrap().shown.push((BASE_ID + 900, "hello".into()));
    b.st.lock().unwrap().next = 900;
    let (o, ()) = tokio::join!(b.heard(900, false), b.contend(3_500));
    b.show(&format!("member path {o:?}, lane busy 3500 ms")).await;
    assert_eq!(b.texts(), ["rules", "hello", "rules"]);
    b.close().await;
}

/// A 429 on the delete is not retried, on either path.
#[tokio::test]
async fn p06_rate_limited_delete_member_path() {
    let b = Bench::new(5, 60).await;
    b.st.lock().unwrap().delete = vec![429];
    b.heard(900, false).await;
    b.show("member path, delete 429").await;
    b.close().await;
}
#[tokio::test]
async fn p07_rate_limited_delete_ticker() {
    let b = Bench::new(5, 60).await;
    b.schedule("a", "event tonight", b.t0, None).await;
    b.st.lock().unwrap().delete = vec![429];
    b.tick(b.t0).await.unwrap();
    b.show("ticker, delete 429").await;
    b.close().await;
}

#[tokio::test]
async fn p08_other_bots_move_nothing() {
    let b = Bench::new(5, 60).await;
    for id in 500..505 {
        b.st.lock().unwrap().shown.push((BASE_ID + id, "other bot".into()));
        assert_eq!(b.heard(id, true).await, ActivityOutcome::None);
        b.tick(b.t0 + (id - 499) * 60 * S).await.unwrap();
    }
    assert_eq!(b.count("POST rules"), 0);
    assert_eq!(b.row().await, (Some(0), false, None));
    b.close().await;
}

/// Lost answer: locked, never sent again by ticks, later runs or a member.
#[tokio::test]
async fn p09_uncertain_stays_locked() {
    let b = Bench::new(5, 60).await;
    b.schedule("a", "event tonight", b.t0, Some(60)).await;
    b.st.lock().unwrap().sticky_post = vec![503];
    for n in 0..5 {
        b.tick(b.t0 + n * 61 * S).await.unwrap();
        sqlx::query("UPDATE discord_send_admission SET in_flight_since_ms=1 WHERE in_flight").execute(b.db.pool()).await.unwrap();
    }
    assert_eq!(b.heard(950, false).await, ActivityOutcome::Held);
    b.show("lost answer").await;
    assert_eq!((b.count("POST rules"), b.count("POST event tonight")), (1, 5));
    let r = b.row().await;
    assert_eq!((r.0, r.1), (Some(0), true));
    assert_eq!(b.audits().await.len(), 1);
    b.close().await;
}

/// Eight tickers and four member messages at once: one sticky survives. Repeated.
#[tokio::test]
async fn p10_concurrent_claims() {
    for round in 0..5 {
        let b = Bench::new(5, 60).await;
        b.schedule("a", "event tonight", b.t0, None).await;
        b.st.lock().unwrap().sticky_post = vec![403]; // leaves the sticky buried, then clear the refusal
        b.tick(b.t0).await.unwrap();
        assert_eq!(b.texts(), ["rules", "event tonight"]);
        sqlx::query("DELETE FROM automation_audit_log").execute(b.db.pool()).await.unwrap();
        let later = b.t0 + 15 * S;
        let ticks = futures_util::future::join_all((0..8).map(|_| b.tick(later)));
        if round % 2 == 0 { ticks.await.into_iter().for_each(|r| r.unwrap()); }
        else {
            let mine = futures_util::future::join_all((0..4).map(|n| b.heard(100 + n, false)));
            let (t, m) = tokio::join!(ticks, mine);
            t.into_iter().for_each(|r| r.unwrap());
            println!("members {m:?}");
        }
        b.show(&format!("concurrent round {round}")).await;
        assert_eq!(b.count("POST rules"), 2);
        b.good().await;
        b.close().await;
    }
}

#[tokio::test]
async fn p11_two_messages_in_one_tick_move_it_once() {
    let b = Bench::new(5, 60).await;
    b.schedule("a", "event tonight", b.t0, None).await;
    b.schedule("b", "second", b.t0, None).await;
    b.tick(b.t0).await.unwrap();
    b.show("two scheduled messages").await;
    assert_eq!(b.count("POST rules"), 1);
    b.good().await;
    b.close().await;
}

/// The new post can't be recorded. `ticker` picks the path. Then the database is healthy again.
async fn record_fails(ticker: bool) -> Bench {
    let b = Bench::new(5, 60).await;
    b.schedule("a", "event tonight", if ticker { b.t0 } else { b.t0 + 9_000 * S }, Some(3_600)).await;
    for q in ["CREATE FUNCTION boom() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'review fault'; END $$",
              "CREATE TRIGGER boom BEFORE UPDATE OF last_message_id ON sticky_messages FOR EACH ROW EXECUTE FUNCTION boom()"] {
        sqlx::query(q).execute(b.db.pool()).await.unwrap();
    }
    if ticker { println!("tick result {:?}", b.tick(b.t0).await); } else { println!("member {:?}", b.heard(900, false).await); }
    sqlx::query("DROP TRIGGER boom ON sticky_messages").execute(b.db.pool()).await.unwrap();
    b.show(if ticker { "ticker, record failed" } else { "member path, record failed" }).await;
    b
}
#[tokio::test]
async fn p12_record_failure_ticker_then_suppression_and_recovery() {
    let b = record_fails(true).await;
    assert_eq!(b.texts(), ["rules", "event tonight"]);
    assert_eq!(b.row().await, (Some(0), false, None));
    for n in 1..=5 { b.tick(b.t0 + n * 60 * S).await.unwrap(); }
    b.show("5 healthy ticks later").await;
    assert_eq!(b.count("POST rules"), 1, "suppressed until the next run");
    b.tick(b.t0 + 3_601 * S).await.unwrap();
    b.show("next scheduled run").await;
    b.good().await;
    b.close().await;
}
#[tokio::test]
async fn p13_record_failure_ticker_then_member_recovers() {
    let b = record_fails(true).await;
    assert_eq!(b.heard(900, false).await, ActivityOutcome::Reposted);
    b.show("a member wrote").await;
    b.good().await;
    b.close().await;
}
#[tokio::test]
async fn p14_record_failure_member_path_control() {
    let b = record_fails(false).await;
    assert_eq!(b.texts(), ["rules"]);
    b.close().await;
}
