//! Builder-owned pins for the durable close-refresh repair contract.
//! Covers six behaviours the protected acceptance suite does not probe:
//! a message first bound to an already-closed post re-arms repair, rows
//! deferred past the sweep clock cannot crowd expiry work out of the shared
//! 20-row batch, a lost message is found by its menu or never replaced, the search
//! for it keeps no other call waiting, however it ends, and itself waits for a lookup,
//! and a post whose message was never sent is not kept.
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
const TOKEN: &str = "offline-lfg-close-repair-pins";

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
        let rest = MockRest::with_responder(move |r| {
            if is_edit(r) {
                let code = mode.load(Ordering::SeqCst);
                ScriptedResponse::json(code, json!({"id": "5001"}))
            } else if r.method == "GET" {
                answer.lock().unwrap().clone()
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
        }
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
    let menu = json!({"type": 3, "custom_id": lfg::lfg_custom_id(id)});
    let row = json!({"type": 1, "components": [menu]});
    let message = json!({"id": "5001", "channel_id": CHANNEL,
        "author": {"id": author.to_string(), "bot": true}, "components": [row]});
    ScriptedResponse::json(200, json!([message]))
}

/// The bot stopped between Discord accepting the message and the save of its
/// id. History returns no nonce here, because Discord does not promise one.
/// The post is closed only when Discord says that the message is not there or
/// that the bot may not look, and it is never posted again.
#[tokio::test]
async fn a_lost_message_is_found_by_its_menu_and_never_posted_again() {
    let id = "lfg-97801";
    let cases = [
        ("found", menu(id, BOT), LfgStatus::Open, Some("5001")),
        ("copied", menu(id, 9_999), LfgStatus::Closed, None),
        (
            "no Read Message History",
            ScriptedResponse::json(200, json!([])),
            LfgStatus::Closed,
            None,
        ),
        (
            "no View Channel",
            ScriptedResponse::status(403),
            LfgStatus::Closed,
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
        f.seed(&post(id, None, "2199-01-01T00:00:00.000Z")).await;
        *f.history.lock().unwrap() = answer;
        f.tick(clock(), 20).await;
        let saved = f.saved(id).await;
        assert_eq!(saved.status, status, "{case}");
        assert_eq!(saved.message_id.as_deref(), message, "{case}");
        if case == "outage" {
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
            starts_at: "2199-01-01T00:00:00.000Z".into(),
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

    other_job.complete(None).await.expect("release the lane");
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
    f.seed(&post(id, None, "2199-01-01T00:00:00.000Z")).await;
    let never = std::time::Duration::from_secs(60);
    *f.history.lock().unwrap() = ScriptedResponse::status(503).delayed(never);
    let (executor, lane) = f.production();
    let service = LfgInteractions::new(f.db.pool().clone());
    let member = async {
        f.first_request().await;
        let reservation = lane.admit().await.expect("the lane");
        let worker = async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            reservation.complete(None).await.expect("still its own");
        };
        let defer = two_bot_discord::interactions::deferred_response(true);
        let click = executor.answer_interaction_with_blocked_retry(97_951, "click", &defer);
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
    let click = executor.answer_interaction_with_blocked_retry(interaction, "click", &defer);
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
        f.seed(&post(id, None, "2199-01-01T00:00:00.000Z")).await;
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
    let mut lost = post(id, None, "2199-01-01T00:00:00.000Z");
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

/// Another worker has just read the channel. A post that is still open waits for the
/// next sweep. One that is over is closed now, as when its channel cannot be read.
#[tokio::test]
async fn only_an_open_post_waits_for_another_search() {
    let open = ("lfg-97901", "2199-01-01T00:00:00.000Z", LfgStatus::Open, 0);
    let over = ("lfg-97902", OLD, LfgStatus::Closed, 1);
    for (id, starts_at, status, reads) in [open, over] {
        let f = Fixture::with_history(200, json!([])).await;
        f.seed(&post(id, None, starts_at)).await;
        let other = store::claim_history(f.db.pool(), GUILD, CHANNEL, Some("other worker"));
        assert!(other.await.unwrap());
        f.tick(clock(), 20).await;
        assert_eq!(f.saved(id).await.status, status, "{starts_at}");
        assert_eq!(f.finish().await.len(), reads, "{starts_at}: reads");
    }
}

/// A worker does not wait for its own search, or a post whose search keeps failing would
/// keep every later post of the channel waiting too.
#[tokio::test]
async fn one_sweep_looks_for_every_lost_post_of_a_channel() {
    let ids = ["lfg-97911", "lfg-97912"];
    let f = Fixture::with_history(200, json!([])).await;
    for id in ids {
        f.seed(&post(id, None, "2199-01-01T00:00:00.000Z")).await;
    }
    f.tick(clock(), 20).await;
    for id in ids {
        assert_eq!(f.saved(id).await.status, LfgStatus::Closed, "{id}");
    }
    assert_eq!(f.finish().await.len(), ids.len(), "one read for each");
}
