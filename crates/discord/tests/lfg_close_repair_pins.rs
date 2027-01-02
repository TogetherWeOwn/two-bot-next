//! Builder-owned pins for the durable close-refresh repair contract.
//! Covers behaviours the protected acceptance suite does not probe:
//! a message first bound to an already-closed post re-arms repair, a post that is over
//! is closed whatever Discord answers, a lost message is found by its menu or never
//! replaced, one read of a channel serves all its lost posts and is not repeated too
//! soon, posts whose search fails hold back no others, the search keeps no other call
//! waiting, however it ends, and itself waits for a lookup, and a post whose message was
//! never sent is not kept.
//! Only Discord is doubled; close, repair, locks, migrations and restart use
//! real stores, as in the protected acceptance target.
#![cfg(feature = "db")]

use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU16, Ordering},
    Arc, Mutex,
};
use time::{Duration, OffsetDateTime};
use two_bot_core::{
    lfg::{self, LfgPost, LfgStatus, SignupOutcome},
    lfg_store as store,
    send_admission::{PgSendAdmission, SendAdmission},
};
use two_bot_discord::{
    lfg_interactions::{LfgInteractions, LfgRequest},
    ActionExecutor,
};
use two_bot_testsupport::TestDatabase;

#[allow(dead_code)]
mod common;
#[allow(dead_code)]
#[path = "support/lane_relay.rs"]
mod lane_relay;
use common::{MockRest, RestRequest, ScriptedResponse};
use lane_relay::LaneRelay;

const GUILD: &str = "2222";
const CHANNEL: &str = "4444";
const BOT: u64 = 1111;
const OWNER: &str = "3333";
const OLD: &str = "2000-01-01T00:00:00.000Z";
const FAR: &str = "2199-01-01T00:00:00.000Z";
const TOKEN: &str = "offline-lfg-close-repair-pins";
/// Discord answers every read of this channel with 503.
const DOWN: &str = "4466";

fn clock() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(4_102_444_800).expect("2100 UTC")
}

fn post(id: &str, message: Option<&str>, starts_at: &str) -> LfgPost {
    LfgPost {
        id: id.into(),
        guild_id: GUILD.into(),
        channel_id: CHANNEL.into(),
        message_id: message.map(str::to_owned),
        title: "Offline <@3334> raid".into(),
        starts_at: starts_at.into(),
        status: LfgStatus::Open,
        created_by: OWNER.into(),
        created_at: "1990-01-01T00:00:00.000Z".into(),
        closed_at: None,
    }
}

fn is_edit(r: &RestRequest) -> bool {
    r.method == "PATCH" && r.path.starts_with("/api/v10/channels/")
}

fn edits(requests: &[RestRequest]) -> Vec<&RestRequest> {
    requests.iter().filter(|r| is_edit(r)).collect()
}

/// Every mutating channel call must be a closed edit of an allowed saved
/// message; GET history reads may happen but nothing may send or delete.
fn assert_only_closed_edits(requests: &[RestRequest], allowed_messages: &[&str]) {
    for r in requests
        .iter()
        .filter(|r| r.path.starts_with("/api/v10/channels/"))
    {
        if r.method == "GET" {
            continue;
        }
        assert_eq!(r.method, "PATCH", "no replacement send or deletion");
        assert!(
            allowed_messages
                .iter()
                .any(|id| r.path == format!("/api/v10/channels/{CHANNEL}/messages/{id}")),
            "edit only the exact saved message: {}",
            r.path
        );
        let body: Value = serde_json::from_slice(&r.body).expect("edit JSON");
        assert_eq!(
            body["components"],
            json!([]),
            "closed controls cannot return"
        );
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
    }
}

struct Fixture {
    db: TestDatabase,
    rest: MockRest,
    executor: ActionExecutor,
    status: Arc<AtomicU16>,
    history: Arc<Mutex<ScriptedResponse>>,
    /// All messages of the channel, oldest first. If there are any, Discord gives them in
    /// pages instead of `history`.
    messages: Arc<Mutex<Vec<Value>>>,
}

impl Fixture {
    async fn with_history(status: u16, history: Value) -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL")
            .expect("disposable test bootstrap required; no skip");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated disposable database");
        let status = Arc::new(AtomicU16::new(status));
        let mode = status.clone();
        let history = Arc::new(Mutex::new(ScriptedResponse::json(200, history)));
        let answer = Arc::clone(&history);
        let messages = Arc::new(Mutex::new(Vec::new()));
        let all = Arc::clone(&messages);
        let rest = MockRest::with_responder(move |r| {
            if is_edit(r) {
                let code = mode.load(Ordering::SeqCst);
                ScriptedResponse::json(code, json!({"id": "5001"}))
            } else if r.method == "GET" && r.path.contains(DOWN) {
                ScriptedResponse::status(503)
            } else if r.method == "GET" {
                match &all.lock().unwrap()[..] {
                    [] => answer.lock().unwrap().clone(),
                    all => page_of(all, &r.path),
                }
            } else if r.path.starts_with("/api/v10/interactions/") {
                ScriptedResponse::status(204)
            } else {
                ScriptedResponse::json(200, json!({"id": "5001"}))
            }
        })
        .await;
        let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(rest.origin()))
            .expect("loopback executor");
        Self {
            db,
            rest,
            executor,
            status,
            history,
            messages,
        }
    }

    /// Long enough after the last search of a channel for the next one.
    async fn pause(&self) {
        let earlier =
            "UPDATE automation_audit_log SET created_at = created_at - interval '15 seconds'";
        sqlx::raw_sql(earlier)
            .execute(self.db.pool())
            .await
            .unwrap();
    }

    fn reads(&self) -> usize {
        let requests = self.rest.requests();
        requests.iter().filter(|r| r.method == "GET").count()
    }

    /// An executor with the real send lane, and that lane.
    fn production(&self) -> (ActionExecutor, Arc<PgSendAdmission>) {
        self.production_with(self.db.pool().clone())
    }

    fn production_with(&self, pool: sqlx::PgPool) -> (ActionExecutor, Arc<PgSendAdmission>) {
        let lane = Arc::new(PgSendAdmission::new(pool, TOKEN).unwrap());
        let origin = Some(self.rest.origin());
        let executor = ActionExecutor::with_admission(TOKEN.into(), origin, lane.clone());
        (executor.expect("loopback executor"), lane)
    }

    async fn first_request(&self) {
        while self.rest.requests().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    async fn seed(&self, row: &LfgPost) {
        let roles = lfg::spec_roles(
            &row.id,
            &lfg::parse_role_spec("tank:Tank:2,healer:Healer:2").expect("roles"),
        );
        store::put_lfg(self.db.pool(), row, &roles, true)
            .await
            .expect("seed post");
        if row.status == LfgStatus::Open {
            assert_eq!(
                store::signup_lfg(
                    self.db.pool(),
                    &row.guild_id,
                    &row.id,
                    "tank",
                    "3334",
                    "1999-01-01T00:00:00.000Z"
                )
                .await
                .expect("seed retained member"),
                SignupOutcome::Joined
            );
            // The message already shows this member.
            store::clear_lfg_close_refresh(self.db.pool(), &row.guild_id, &row.id)
                .await
                .expect("seed shown roster");
        }
    }

    async fn saved(&self, id: &str) -> LfgPost {
        store::get_lfg(self.db.pool(), GUILD, id)
            .await
            .expect("read post")
            .expect("retained post")
    }

    async fn tick(&self, at: OffsetDateTime, limit: usize) -> usize {
        let peer = self.db.independent_pool().await.expect("restart pool");
        let service = LfgInteractions::new(peer.clone());
        let result = service
            .sweep_lifecycle(&self.executor, GUILD, BOT, at, limit)
            .await;
        drop(service);
        peer.close().await;
        result.expect("bounded sweep")
    }

    async fn settled(&self, at: OffsetDateTime) -> bool {
        let before = edits(&self.rest.requests()).len();
        self.tick(at, 20).await;
        edits(&self.rest.requests()).len() == before
    }

    async fn finish(self) -> Vec<RestRequest> {
        let requests = self.rest.requests();
        self.rest.shutdown().await;
        drop(self.executor);
        self.db.close().await.expect("explicit fixture teardown");
        requests
    }
}

/// The recovery-gain case: a close commits without a saved message, the
/// no-message refresh settles the intent, and later the accepted message is
/// recovered from history and bound to the closed post. That bind must
/// re-arm durable repair so the next sweep removes the signup controls;
/// here the recovery bind is exercised through the sweep's own history
/// recovery, then converted to a settled-but-unbound state to prove that
/// the first bind re-arms repair.
#[tokio::test]
async fn recovery_bound_message_rearms_repair_after_a_failed_closed_edit() {
    let id = "lfg-97701";
    let history = json!([{
        "id": "5001", "channel_id": CHANNEL,
        "author": {"id": BOT.to_string(), "bot": true}, "nonce": lfg::lfg_nonce(id)
    }]);
    let f = Fixture::with_history(403, history).await;
    f.seed(&post(id, None, OLD)).await;
    let swept = f.tick(clock(), 20).await;
    let closed = f.saved(id).await;
    assert_eq!(swept, 1);
    assert_eq!(closed.status, LfgStatus::Closed);
    assert_eq!(closed.message_id.as_deref(), Some("5001"));
    assert_eq!(edits(&f.rest.requests()).len(), 1, "expiry edit failed");
    sqlx::query(
        "UPDATE lfg_posts SET message_id = NULL, close_refresh_pending = FALSE,
         close_refresh_attempts = 0, close_refresh_next_at = NULL
         WHERE guild_id = $1 AND id = $2",
    )
    .bind(GUILD)
    .bind(id)
    .execute(f.db.pool())
    .await
    .expect("model prior no-message settlement");
    let settled = store::get_lfg_close_refresh(f.db.pool(), GUILD, id)
        .await
        .expect("refresh state")
        .expect("post refresh state");
    assert!(!settled.pending, "fixture must start settled");
    store::save_lfg_message_id(f.db.pool(), GUILD, id, "5001")
        .await
        .expect("recovered bind");
    f.status.store(200, Ordering::SeqCst);
    let repaired = f.tick(clock() + Duration::days(1), 20).await;
    let quiet = f.settled(clock() + Duration::days(2)).await;
    let after = f.saved(id).await;
    let requests = f.finish().await;
    assert_eq!(after, closed, "repair must not rewrite domain state");
    assert!(
        repaired > 0,
        "a message first bound to a closed post must keep durable repair"
    );
    assert_eq!(
        edits(&requests).len(),
        2,
        "exactly one repair edit of the recovered message"
    );
    assert!(quiet, "confirmed repair clears the rearmed intent");
    assert_only_closed_edits(&requests, &["5001"]);
}

fn menu(id: &str, author: u64) -> ScriptedResponse {
    ScriptedResponse::json(200, json!([card("5001", CHANNEL, id, author)]))
}

/// The message of the post `id`.
fn card(message: &str, channel: &str, id: &str, author: u64) -> Value {
    let menu = json!({"type": 3, "custom_id": lfg::lfg_custom_id(id)});
    let row = json!({"type": 1, "components": [menu]});
    json!({"id": message, "channel_id": channel,
        "author": {"id": author.to_string(), "bot": true}, "components": [row]})
}

/// The page that Discord gives for this path, newest message first.
/// <https://docs.discord.com/developers/resources/message#get-channel-messages>
fn page_of(messages: &[Value], path: &str) -> ScriptedResponse {
    let bound = |name: &str| {
        let value = path
            .split(['?', '&'])
            .find_map(|part| part.strip_prefix(name))?;
        value.parse::<u64>().ok()
    };
    let id = |message: &Value| message["id"].as_str().unwrap().parse::<u64>().unwrap();
    let limit = usize::try_from(bound("limit=").unwrap()).unwrap();
    let mut page: Vec<&Value> = match (bound("after="), bound("before=")) {
        (Some(after), _) => messages
            .iter()
            .filter(|m| id(m) > after)
            .take(limit)
            .collect(),
        (None, before) => {
            let older = messages
                .iter()
                .filter(|m| before.is_none_or(|end| id(m) < end));
            let mut newest: Vec<&Value> = older.rev().take(limit).collect();
            newest.reverse();
            newest
        }
    };
    page.reverse();
    ScriptedResponse::json(200, json!(page))
}

/// The bot stopped between Discord accepting the message and the save of its
/// id. History returns no nonce here, because Discord does not promise one.
/// The post is closed only when Discord shows that the message is not there, and it is
/// never posted again.
#[tokio::test]
async fn a_lost_message_is_found_by_its_menu_and_never_posted_again() {
    let id = "lfg-97801";
    let cases = [
        ("found", menu(id, BOT), LfgStatus::Open, Some("5001")),
        ("copied", menu(id, 9_999), LfgStatus::Closed, None),
        (
            "no Read Message History",
            ScriptedResponse::json(200, json!([])),
            LfgStatus::Open,
            None,
        ),
        (
            "no View Channel",
            ScriptedResponse::status(403),
            LfgStatus::Open,
            None,
        ),
        (
            "outage",
            ScriptedResponse::status(503),
            LfgStatus::Open,
            None,
        ),
    ];
    for (case, answer, status, message) in cases {
        let f = Fixture::with_history(200, json!([])).await;
        f.seed(&post(id, None, FAR)).await;
        *f.history.lock().unwrap() = answer;
        f.tick(clock(), 20).await;
        let saved = f.saved(id).await;
        assert_eq!(saved.status, status, "{case}");
        assert_eq!(saved.message_id.as_deref(), message, "{case}");
        if (status, message) == (LfgStatus::Open, None) {
            f.pause().await;
            *f.history.lock().unwrap() = menu(id, BOT);
            f.tick(clock(), 20).await;
            let saved = f.saved(id).await;
            assert_eq!(saved.status, LfgStatus::Open, "{case}");
            assert_eq!(saved.message_id.as_deref(), Some("5001"), "{case}");
        }
        let requests = f.finish().await;
        assert!(
            requests.iter().all(|r| r.method != "POST"),
            "{case}: a lost message is never replaced"
        );
    }
}

/// Another job has the send lane, so the message never leaves the bot. No post
/// may stay behind that nobody can see or join.
#[tokio::test]
async fn a_post_whose_message_was_never_sent_is_not_kept() {
    let f = Fixture::with_history(200, json!([])).await;
    let lane = Arc::new(PgSendAdmission::new(f.db.pool().clone(), TOKEN).unwrap());
    let other_job = lane.admit().await.expect("free lane");
    let origin = Some(f.rest.origin());
    let executor = ActionExecutor::with_admission(TOKEN.into(), origin, lane).unwrap();
    let service = LfgInteractions::new(f.db.pool().clone());
    let create = |interaction: u64| {
        let request = LfgRequest::Create {
            title: "Offline raid".into(),
            starts_at: FAR.into(),
            roles: "tank:Tank:2".into(),
            channel_id: CHANNEL.into(),
        };
        service.execute(&executor, request, GUILD, OWNER, interaction, BOT)
    };
    let refused = create(97_901).await;
    assert!(refused.is_err(), "{refused:?}");
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM lfg_posts")
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    assert_eq!(kept, 0);

    other_job
        .finish(two_bot_core::send_admission::LaneOutcome::Sent)
        .await
        .expect("release the lane");
    create(97_902).await.expect("the next try is posted");
    let saved: Vec<Option<String>> = sqlx::query_scalar("SELECT message_id FROM lfg_posts")
        .fetch_all(f.db.pool())
        .await
        .unwrap();
    assert_eq!(saved, [Some("5001".to_owned())]);
    let requests = f.finish().await;
    let posts = requests
        .iter()
        .filter(|r| r.method == "POST" && r.path.starts_with("/api/v10/channels/"));
    assert_eq!(posts.count(), 1);
}

/// Discord does not answer the search for a lost message. A click that another worker
/// kept from the send lane for a moment still goes out at once, and the post is kept
/// for the next sweep.
#[tokio::test]
async fn a_search_without_an_answer_keeps_no_other_call_waiting() {
    let f = Fixture::with_history(200, json!([])).await;
    let id = "lfg-97951";
    f.seed(&post(id, None, FAR)).await;
    let never = std::time::Duration::from_secs(60);
    *f.history.lock().unwrap() = ScriptedResponse::status(503).delayed(never);
    let (executor, lane) = f.production();
    let service = LfgInteractions::new(f.db.pool().clone());
    let member = async {
        f.first_request().await;
        let reservation = lane.admit().await.expect("the lane");
        let worker = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            reservation
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .expect("still its own");
        };
        let defer = two_bot_discord::interactions::deferred_response(true);
        let click = executor.answer_interaction(
            97_951,
            "click",
            &defer,
            two_bot_discord::LanePolicy::InteractionCallback,
        );
        let clicked = std::time::Instant::now();
        let (answered, ()) = tokio::join!(click, worker);
        assert!(answered.is_ok(), "the click: {answered:?}");
        assert!(clicked.elapsed() < std::time::Duration::from_secs(1));
    };
    let sweep = service.sweep_lifecycle(&executor, GUILD, BOT, clock(), 20);
    let (_, ()) = tokio::join!(sweep, member);
    let saved = f.saved(id).await;
    assert_eq!((saved.status, saved.message_id), (LfgStatus::Open, None));
    let requests = f.finish().await;
    let mut calls = requests
        .iter()
        .filter(|r| !r.path.contains("/interactions/"));
    assert!(calls.all(|r| r.method == "GET"), "nothing posted");
}

/// The post has expired, and a lookup has the send lane when the search for its lost
/// message starts. The search waits for the lookup. If it gave up, the post would be
/// closed and its message would stay open.
#[tokio::test]
async fn a_search_waits_for_a_lookup_that_has_the_lane() {
    let f = Fixture::with_history(200, json!([])).await;
    let id = "lfg-97961";
    f.seed(&post(id, None, OLD)).await;
    let slow = std::time::Duration::from_millis(500);
    *f.history.lock().unwrap() = ScriptedResponse::json(200, json!([])).delayed(slow);
    let (executor, _) = f.production();
    let lookups = executor.clone();
    let lookup = tokio::spawn(async move { lookups.servers().await });
    f.first_request().await;
    *f.history.lock().unwrap() = menu(id, BOT);
    let service = LfgInteractions::new(f.db.pool().clone());
    let sweep = service.sweep_lifecycle(&executor, GUILD, BOT, clock(), 20);
    let _ = sweep.await;
    assert!(lookup.await.unwrap().is_ok(), "the lookup");
    let saved = f.saved(id).await;
    assert_eq!(saved.message_id.as_deref(), Some("5001"));
    assert_eq!(saved.status, LfgStatus::Closed);
    let requests = f.finish().await;
    assert_eq!(edits(&requests).len(), 1);
    assert_only_closed_edits(&requests, &["5001"]);
}

async fn a_click_goes_out(executor: &ActionExecutor, interaction: u64) -> bool {
    let defer = two_bot_discord::interactions::deferred_response(true);
    let click = executor.answer_interaction(
        interaction,
        "click",
        &defer,
        two_bot_discord::LanePolicy::InteractionCallback,
    );
    click.await.is_ok()
}

/// The worker dies right after the database has done one of the statements that admit the
/// search, so the search is not sent yet. It does not matter which statement that is, the
/// next click goes out.
#[tokio::test]
async fn a_worker_that_dies_before_its_search_goes_out_keeps_no_call_waiting() {
    let mut deaths = 0;
    for nth in 1.. {
        let f = Fixture::with_history(200, json!([])).await;
        let id = "lfg-97971";
        f.seed(&post(id, None, FAR)).await;
        *f.history.lock().unwrap() = menu(id, BOT);
        let relay = LaneRelay::start(&f.db.pool().connect_options(), nth).await;
        let worker = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("worker");
        let sweep = {
            let _inside = worker.enter();
            let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy_with(relay.options());
            let (executor, _) = f.production_with(pool.clone());
            worker.spawn(async move {
                let service = LfgInteractions::new(pool);
                let sweep = service.sweep_lifecycle(&executor, GUILD, BOT, clock(), 20);
                sweep.await.is_ok()
            })
        };
        tokio::select! {
            () = relay.reached() => {}
            swept = sweep => panic!("statement {nth} never came: {swept:?}"),
        }
        let searched = !f.rest.requests().is_empty();
        worker.shutdown_background();
        if !searched {
            deaths += 1;
            let (executor, _) = f.production();
            assert!(a_click_goes_out(&executor, 97_971).await, "statement {nth}");
        }
        f.finish().await;
        if searched {
            break;
        }
    }
    assert!(deaths > 0, "no statement admitted the search");
}

/// Discord answers the search with a limit of four seconds, and the database refuses to
/// save it once. No click goes out before the limit ends, and other workers see it too.
#[tokio::test]
async fn a_limit_of_a_search_counts_after_the_database_refused_it_once() {
    let f = Fixture::with_history(200, json!([])).await;
    let id = "lfg-97981";
    // The rate guard of the process remembers this channel's limit for all tests.
    let mut lost = post(id, None, FAR);
    lost.channel_id = "4498".into();
    f.seed(&lost).await;
    *f.history.lock().unwrap() = ScriptedResponse::rate_limited(4.0, "4");
    sqlx::raw_sql(
        "CREATE SEQUENCE limits;
         CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF nextval('limits') = 1 THEN RAISE EXCEPTION 'refused'; END IF;
           RETURN NEW; END $$;
         CREATE TRIGGER refuse BEFORE INSERT OR UPDATE ON discord_send_admission
           FOR EACH ROW WHEN (NEW.hold_until_ms > extract(epoch FROM clock_timestamp()) * 1000)
           EXECUTE FUNCTION refuse()",
    )
    .execute(f.db.pool())
    .await
    .expect("refuse the first limit");
    let (executor, _) = f.production();
    let (sweeper, pool) = (executor.clone(), f.db.pool().clone());
    let sweep = tokio::spawn(async move {
        let service = LfgInteractions::new(pool);
        let sweep = service.sweep_lifecycle(&sweeper, GUILD, BOT, clock(), 20);
        sweep.await.is_ok()
    });
    f.first_request().await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!a_click_goes_out(&f.production().0, 97_981).await);
    assert_eq!(f.rest.requests().len(), 1, "only the search");
    let (tries, saved): (i64, bool) = sqlx::query_as(
        "SELECT last_value, EXISTS (SELECT FROM discord_send_admission
           WHERE hold_until_ms > extract(epoch FROM clock_timestamp()) * 1000) FROM limits",
    )
    .fetch_one(f.db.pool())
    .await
    .unwrap();
    assert!(tries > 1 && saved, "refused once and then saved");
    *f.history.lock().unwrap() = menu(id, BOT);
    sweep.await.expect("the sweep ends");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(a_click_goes_out(&executor, 97_982).await, "after the limit");
    f.finish().await;
}

/// The search for a lost message does not run, or gets no answer. A post that is over is
/// closed all the same, and a later sweep turns its menu off. An open post stays open, and
/// a later sweep finds its message.
#[tokio::test]
async fn a_search_without_a_result_is_made_again() {
    const OWN_CHANNEL: &str = "4497";
    let id = "lfg-97901";
    let cases = [
        ("another job has just read the channel", None),
        ("a limit", Some(ScriptedResponse::rate_limited(0.2, "0.2"))),
        ("an outage", Some(ScriptedResponse::status(503))),
    ];
    for (case, answer) in cases {
        for (starts_at, status) in [(FAR, LfgStatus::Open), (OLD, LfgStatus::Closed)] {
            let case = format!("{case}, {status:?}");
            let f = Fixture::with_history(200, json!([])).await;
            let mut lost = post(id, None, starts_at);
            lost.channel_id = OWN_CHANNEL.into();
            f.seed(&lost).await;
            let reads = usize::from(answer.is_some());
            if let Some(answer) = answer.clone() {
                *f.history.lock().unwrap() = answer;
            } else {
                let other = store::claim_history(f.db.pool(), GUILD, OWN_CHANNEL);
                assert!(other.await.unwrap());
            }
            f.tick(clock(), 20).await;
            let saved = f.saved(id).await;
            assert_eq!((saved.status, saved.message_id), (status, None), "{case}");
            assert_eq!(f.reads(), reads, "{case}");

            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            f.pause().await;
            let found = json!([card("5001", OWN_CHANNEL, id, BOT)]);
            *f.history.lock().unwrap() = ScriptedResponse::json(200, found);
            f.tick(clock() + Duration::minutes(1), 20).await;
            let saved = f.saved(id).await;
            assert_eq!(saved.message_id.as_deref(), Some("5001"), "{case}");
            assert_eq!(saved.status, status, "{case}");
            let requests = f.finish().await;
            let edits = edits(&requests);
            assert_eq!(edits.len(), 1, "{case}");
            let edit: Value = serde_json::from_slice(&edits[0].body).unwrap();
            let menu_is_off = edit["components"] == json!([]);
            assert_eq!(menu_is_off, status == LfgStatus::Closed, "{case}");
        }
    }
}

/// The message of a post that is over was never sent, and nobody has written in its
/// channel. The bot stops looking after four empty answers.
#[tokio::test]
async fn a_message_that_is_not_there_is_not_looked_for_again() {
    let f = Fixture::with_history(200, json!([])).await;
    f.seed(&post("lfg-97911", None, OLD)).await;
    *f.history.lock().unwrap() = ScriptedResponse::status(503);
    let mut reads = Vec::new();
    for minute in [0, 1, 2, 12, 32, 90] {
        f.tick(clock() + Duration::minutes(minute), 20).await;
        reads.push(f.reads());
        *f.history.lock().unwrap() = ScriptedResponse::json(200, json!([]));
        f.pause().await;
    }
    assert_eq!(reads, [1, 2, 3, 4, 5, 5]);
    assert_eq!(f.saved("lfg-97911").await.status, LfgStatus::Closed);
    assert_eq!(f.finish().await.len(), 5, "nothing but the reads");
}

/// Discord can refuse a second read of a channel for some seconds, and then every click
/// waits. So no sweep reads a channel that was read less than ten seconds ago, whoever did
/// it.
#[tokio::test]
async fn two_sweeps_of_one_worker_do_not_read_a_channel_twice_in_ten_seconds() {
    let f = Fixture::with_history(200, json!([])).await;
    f.seed(&post("lfg-97921", None, FAR)).await;
    *f.history.lock().unwrap() = ScriptedResponse::status(503);
    f.tick(clock(), 20).await;
    f.tick(clock() + Duration::seconds(3), 20).await;
    assert_eq!(f.reads(), 1);
    f.pause().await;
    f.tick(clock() + Duration::seconds(15), 20).await;
    assert_eq!(f.reads(), 2);
    f.finish().await;
}

/// One read shows the messages of all lost posts of a channel.
#[tokio::test]
async fn one_sweep_reads_a_channel_once_for_all_its_lost_posts() {
    let ids = ["lfg-97931", "lfg-97932", "lfg-97933"];
    let f = Fixture::with_history(200, json!([])).await;
    for id in ids {
        f.seed(&post(id, None, FAR)).await;
    }
    let history = json!([
        card("5002", CHANNEL, ids[1], BOT),
        card("5001", CHANNEL, ids[0], BOT)
    ]);
    *f.history.lock().unwrap() = ScriptedResponse::json(200, history);
    f.tick(clock(), 20).await;
    let mut saved = Vec::new();
    for id in ids {
        let post = f.saved(id).await;
        saved.push((post.status, post.message_id));
    }
    let open = |message: &str| (LfgStatus::Open, Some(message.to_owned()));
    let never_sent = (LfgStatus::Closed, None);
    assert_eq!(saved, [open("5001"), open("5002"), never_sent]);
    assert_eq!(f.reads(), 1);
    f.finish().await;
}

/// Much is written before the message of one lost post, and between two of them. A page
/// says nothing about messages that it does not reach.
#[tokio::test]
async fn a_page_of_a_busy_channel_closes_no_post_that_it_does_not_reach() {
    let start = OffsetDateTime::from_unix_timestamp(1_767_225_600).unwrap();
    let id_at = |ms: i64| {
        let ms = start.unix_timestamp() * 1_000 + ms - 1_420_070_400_000;
        (u64::try_from(ms).unwrap() << 22).to_string()
    };
    let chat = |ms: i64| json!({"id": id_at(ms), "channel_id": CHANNEL, "author": {"id": "3334"}});
    let f = Fixture::with_history(200, json!([])).await;
    let (first, second, never_sent) = ("lfg-97941", "lfg-97942", "lfg-97943");
    for (id, minute) in [(first, 0), (second, 15), (never_sent, 16)] {
        let mut lost = post(id, None, FAR);
        let created = start + Duration::minutes(minute);
        lost.created_at = lfg::iso_millis_utc(created);
        f.seed(&lost).await;
    }
    let (of_first, of_second) = (id_at(20_000), id_at(15 * 60_000 + 2_000));
    let mut messages: Vec<Value> = (1..=130).map(|n| chat(n * 100)).collect();
    messages.push(card(&of_first, CHANNEL, first, BOT));
    messages.extend((1..=130).map(|n| chat(20_000 + n * 4_000)));
    messages.push(card(&of_second, CHANNEL, second, BOT));
    *f.messages.lock().unwrap() = messages;
    let service = LfgInteractions::new(f.db.pool().clone());
    for minute in 0..4 {
        let at = clock() + Duration::minutes(minute);
        let sweep = service.sweep_lifecycle(&f.executor, GUILD, BOT, at, 20);
        sweep.await.expect("sweep");
        f.pause().await;
    }
    for (id, message) in [(first, of_first), (second, of_second)] {
        let saved = f.saved(id).await;
        assert_eq!(saved.message_id, Some(message), "{id}");
        assert_eq!(saved.status, LfgStatus::Open, "{id}");
    }
    assert_eq!(f.saved(never_sent).await.status, LfgStatus::Closed);
    f.finish().await;
}

async fn set_status(f: &Fixture, status: &str) {
    sqlx::query("UPDATE lfg_posts SET status = $1")
        .bind(status)
        .execute(f.db.pool())
        .await
        .unwrap();
}

/// Discord cannot read the channel of many older posts. They stay open, and they take
/// turns with the later posts. A post that is over is closed by the next sweep.
#[tokio::test]
async fn posts_that_cannot_be_read_do_not_hold_back_later_ones() {
    let (over, known, valid) = ("lfg-97951", "lfg-97952", "lfg-97953");
    for older in [19_usize, 20, 45] {
        let f = Fixture::with_history(200, json!([])).await;
        let unreadable: Vec<String> = (0..older).map(|n| format!("lfg-{}", 90_000 + n)).collect();
        for id in &unreadable {
            let mut lost = post(id, None, FAR);
            lost.channel_id = DOWN.into();
            f.seed(&lost).await;
            // The quota allows 20 open posts. More of them fill more than one sweep.
            set_status(&f, "closed").await;
        }
        for (id, message, starts_at) in [
            (over, None, OLD),
            (known, Some("5002"), OLD),
            (valid, None, FAR),
        ] {
            let mut later = post(id, message, starts_at);
            later.created_at = "1995-01-01T00:00:00.000Z".into();
            f.seed(&later).await;
        }
        set_status(&f, "open").await;
        let history = json!([
            card("5003", CHANNEL, valid, BOT),
            card("5001", CHANNEL, over, BOT)
        ]);
        *f.history.lock().unwrap() = ScriptedResponse::json(200, history);
        f.tick(clock(), 20).await;
        for (id, message) in [(over, "5001"), (known, "5002")] {
            let saved = f.saved(id).await;
            assert_eq!(saved.status, LfgStatus::Closed, "{older}: {id}");
            assert_eq!(saved.message_id.as_deref(), Some(message), "{older}: {id}");
        }
        assert_only_closed_edits(&f.rest.requests(), &["5001", "5002"]);
        assert_eq!(edits(&f.rest.requests()).len(), 2, "{older}: both menus");

        for minute in 1..(older + 3).div_ceil(20) {
            f.pause().await;
            let at = clock() + Duration::minutes(i64::try_from(minute).unwrap());
            f.tick(at, 20).await;
        }
        let saved = f.saved(valid).await;
        assert_eq!(saved.message_id.as_deref(), Some("5003"), "{older}");
        assert_eq!(saved.status, LfgStatus::Open, "{older}");
        for id in &unreadable {
            assert_eq!(f.saved(id).await.status, LfgStatus::Open, "{older}: {id}");
        }
        f.finish().await;
    }
}

/// Two workers sweep at once. One of them may read the channel. The other one has no
/// answer, and that takes nothing away from what the first one finds.
#[tokio::test]
async fn a_worker_without_an_answer_does_not_undo_what_another_one_finds() {
    let f = Fixture::with_history(200, json!([])).await;
    let (over, valid) = ("lfg-97971", "lfg-97972");
    f.seed(&post(over, None, OLD)).await;
    f.seed(&post(valid, None, FAR)).await;
    let history = json!([
        card("5002", CHANNEL, valid, BOT),
        card("5001", CHANNEL, over, BOT)
    ]);
    let slow = std::time::Duration::from_millis(500);
    *f.history.lock().unwrap() = ScriptedResponse::json(200, history).delayed(slow);
    let [one, two] = [0, 1].map(|_| LfgInteractions::new(f.db.pool().clone()));
    let reading = one.sweep_lifecycle(&f.executor, GUILD, BOT, clock(), 20);
    let other = async {
        f.first_request().await;
        let later = clock() + Duration::seconds(1);
        let sweep = two.sweep_lifecycle(&f.executor, GUILD, BOT, later, 20);
        sweep.await.expect("sweep");
    };
    let (read, ()) = tokio::join!(reading, other);
    read.expect("sweep");
    let saved = f.saved(over).await;
    assert_eq!(saved.message_id.as_deref(), Some("5001"));
    assert_eq!(saved.status, LfgStatus::Closed);
    assert_eq!(f.saved(valid).await.message_id.as_deref(), Some("5002"));
    assert_eq!(f.reads(), 1);
    let requests = f.finish().await;
    let edits = edits(&requests).into_iter();
    let edits: Vec<&str> = edits.map(|r| r.path.rsplit('/').next().unwrap()).collect();
    assert_eq!(edits, ["5001", "5002"], "the menu is off at once");
}

/// One worker saves that Discord gave no clear answer. Another one that started before
/// that saves its older state later. The first one counts, or two workers would ask
/// forever.
#[tokio::test]
async fn a_worker_that_knows_less_does_not_make_the_search_start_again() {
    let f = Fixture::with_history(200, json!([])).await;
    let id = "lfg-97973";
    f.seed(&post(id, None, FAR)).await;
    let later = clock() + Duration::minutes(10);
    for (unclear, next_at) in [(2, later), (1, clock())] {
        store::defer_lfg_search(f.db.pool(), GUILD, id, unclear, next_at)
            .await
            .expect("defer");
    }
    let state = store::get_lfg_close_refresh(f.db.pool(), GUILD, id).await;
    let state = state.expect("read state").expect("post");
    assert_eq!((state.attempts, state.next_at), (2, Some(later)));
    f.tick(clock() + Duration::minutes(9), 20).await;
    assert_eq!(f.reads(), 0);
    f.tick(later, 20).await;
    assert_eq!(f.reads(), 1);
    f.finish().await;
}

/// The count and the wait of the search end with it. The menu of a found message is
/// turned off as soon as for a post that was never lost.
#[tokio::test]
async fn a_long_search_does_not_slow_down_the_repair() {
    let id = "lfg-97974";
    for (by_the_sweep, edits_at) in [(true, [11, 12, 22]), (false, [2, 12, 32])] {
        let f = Fixture::with_history(503, json!([])).await;
        f.seed(&post(id, None, OLD)).await;
        for minute in [0, 1] {
            f.tick(clock() + Duration::minutes(minute), 20).await;
            f.pause().await;
        }
        assert_eq!(f.reads(), 2, "two unclear answers");
        if by_the_sweep {
            *f.history.lock().unwrap() = menu(id, BOT);
        } else {
            let late_reply = store::save_lfg_message_id(f.db.pool(), GUILD, id, "5001");
            late_reply.await.expect("save");
        }
        for (edited, minute) in (1..).zip(edits_at) {
            f.tick(clock() + Duration::minutes(minute), 20).await;
            let edits = edits(&f.rest.requests()).len();
            assert_eq!(edits, edited, "by the sweep {by_the_sweep}, {minute} min");
        }
        f.finish().await;
    }
}

/// Another worker has the lock of the post when its message is found. The bot does not
/// have to look for it again.
#[tokio::test]
async fn a_found_message_is_known_even_if_its_post_is_locked() {
    let f = Fixture::with_history(200, json!([])).await;
    let (over, valid) = ("lfg-97981", "lfg-97982");
    f.seed(&post(over, None, OLD)).await;
    f.seed(&post(valid, None, FAR)).await;
    let history = json!([
        card("5002", CHANNEL, valid, BOT),
        card("5001", CHANNEL, over, BOT)
    ]);
    let slow = std::time::Duration::from_millis(500);
    *f.history.lock().unwrap() = ScriptedResponse::json(200, history).delayed(slow);
    let service = LfgInteractions::new(f.db.pool().clone());
    let sweep = service.sweep_lifecycle(&f.executor, GUILD, BOT, clock(), 20);
    let lock = async {
        f.first_request().await;
        let mut holder = f.db.pool().begin().await.unwrap();
        for id in [over, valid] {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("lfg-runtime:{GUILD}:{id}"))
                .execute(&mut *holder)
                .await
                .unwrap();
        }
        holder
    };
    let (swept, holder) = tokio::join!(sweep, lock);
    swept.expect("sweep");
    assert_eq!(f.saved(over).await.message_id.as_deref(), Some("5001"));
    assert_eq!(f.saved(valid).await.message_id.as_deref(), Some("5002"));
    assert!(edits(&f.rest.requests()).is_empty(), "locked");
    holder.rollback().await.unwrap();
    f.tick(clock() + Duration::minutes(1), 20).await;
    assert_eq!(f.reads(), 1);
    let requests = f.finish().await;
    assert_eq!(edits(&requests).len(), 1);
    assert_only_closed_edits(&requests, &["5001"]);
}

/// Two workers find the same post that is over. While one of them waits for the search in
/// another channel, the other one turns the menu off. Nobody does that again.
#[tokio::test]
async fn two_workers_turn_a_menu_off_once() {
    let f = Fixture::with_history(200, json!([])).await;
    let mut lost = post("lfg-97991", None, OLD);
    lost.channel_id = "4445".into();
    f.seed(&lost).await;
    f.seed(&post("lfg-97992", Some("5001"), OLD)).await;
    let slow = std::time::Duration::from_secs(1);
    *f.history.lock().unwrap() = ScriptedResponse::json(200, json!([])).delayed(slow);
    let [one, two] = [0, 1].map(|_| LfgInteractions::new(f.db.pool().clone()));
    let waiting = one.sweep_lifecycle(&f.executor, GUILD, BOT, clock(), 20);
    let other = async {
        f.first_request().await;
        let sweep = two.sweep_lifecycle(&f.executor, GUILD, BOT, clock(), 20);
        sweep.await.expect("sweep");
        edits(&f.rest.requests()).len()
    };
    let (waited, meanwhile) = tokio::join!(waiting, other);
    waited.expect("sweep");
    assert_eq!(meanwhile, 1, "the first search was still waiting");
    let requests = f.finish().await;
    assert_eq!(edits(&requests).len(), 1);
    assert_only_closed_edits(&requests, &["5001"]);
}

/// Discord does not answer the search for one post. Every post that is over is closed
/// before that search starts.
#[tokio::test]
async fn no_search_delays_the_end_of_a_post() {
    let f = Fixture::with_history(200, json!([])).await;
    let ids = ["lfg-97961", "lfg-97962"];
    for (id, channel) in ids.into_iter().zip([CHANNEL, "4445"]) {
        let mut lost = post(id, None, OLD);
        lost.channel_id = channel.into();
        f.seed(&lost).await;
    }
    let never = std::time::Duration::from_secs(60);
    *f.history.lock().unwrap() = ScriptedResponse::status(503).delayed(never);
    let service = LfgInteractions::new(f.db.pool().clone());
    let sweep = service.sweep_lifecycle(&f.executor, GUILD, BOT, clock(), 20);
    tokio::select! {
        swept = sweep => panic!("no search: {swept:?}"),
        () = f.first_request() => {}
    }
    for id in ids {
        assert_eq!(f.saved(id).await.status, LfgStatus::Closed, "{id}");
    }
    f.finish().await;
}
