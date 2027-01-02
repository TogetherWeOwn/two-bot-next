//! An operator erases a member. Discord may still hold events about them from
//! before that, and nothing on record tells those from new ones. So the bot must
//! pass over them.

use std::collections::BTreeSet;

use two_bot_core::funnel::now_millis_for_test;
use two_bot_core::onboarding::START_BUTTON_ID;
use two_bot_cutover::db::{record_event, FunnelWrite};
use two_bot_cutover::deletion_intake::request_member_deletion;
use two_bot_cutover::retention::fulfill_user_deletion;

use super::lost_session::{describe_session, in_session, run_with, start_after, wait_too_long};
use super::restart::{delete_member, joins, leaves, next_start_sends_nothing_more, saved};
use super::*;

/// What happened while the bot was away, before the erasure.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Missed {
    Join,
    JoinAndLeave,
    Leave,
    LeaveAndRejoin,
}

impl Missed {
    fn events(self) -> Vec<Value> {
        match self {
            Self::Join => vec![join(3, MEMBER, JOINED_AT)],
            Self::JoinAndLeave => vec![join(3, MEMBER, JOINED_AT), left(4, MEMBER)],
            Self::Leave => vec![left(3, MEMBER)],
            Self::LeaveAndRejoin => vec![left(3, MEMBER), join(4, MEMBER, REJOINED_AT)],
        }
    }

    /// When the stay began in which the member is now.
    fn here_since(self) -> Option<i64> {
        match self {
            Self::Join => Some(JOINED_AT),
            Self::LeaveAndRejoin => Some(REJOINED_AT),
            Self::JoinAndLeave | Self::Leave => None,
        }
    }
}

async fn nothing_is_known_or_sent(bench: &Bench, when: &str) {
    assert_eq!((bench.welcomed(), bench.goodbyes()), (vec![], 0), "{when}");
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM members WHERE member_id = $1)
              + (SELECT count(*) FROM events WHERE member_id = $1)
              + (SELECT count(*) FROM gateway_onboarding_jobs WHERE strpos(payload, $1) > 0)",
    )
    .bind(MEMBER.to_string())
    .fetch_one(bench.db.pool())
    .await
    .unwrap();
    assert_eq!(rows, 0, "{when}: a record or a marker came back");
}

/// The bot comes back after the erasure and restarts once more. Then the member
/// begins a new stay, and the bot sees it.
async fn late_events_send_nothing(missed: Missed) {
    let bench = Bench::new().await;
    let result = bounded_by(Duration::from_secs(60), async {
        let known = match missed {
            Missed::Leave | Missed::LeaveAndRejoin => {
                vec![fact(EventType::MemberJoin, MEMBER, JOINED_AT)]
            }
            Missed::Join | Missed::JoinAndLeave => vec![],
        };
        bench.store_dispatch(2, known, None).await;
        if let Some(since) = missed.here_since() {
            bench.world().here.insert(MEMBER, since);
        }
        bench.erase(MEMBER).await;

        let (_ws, runner) = start_after(&bench, &missed.events()).await;
        nothing_is_known_or_sent(&bench, "after the erasure").await;
        runner.stop().await;
        let (ws, runner) = start_after(&bench, &[]).await;
        nothing_is_known_or_sent(&bench, "after one more restart").await;

        if missed.here_since().is_some() {
            leaves(&bench, &ws).await;
        }
        let goodbyes = bench.goodbyes();
        joins(&bench, &ws).await;
        assert_eq!(bench.welcomed(), [MEMBER], "a new stay is a normal one");
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        assert_eq!(leaves(&bench, &ws).await, goodbyes + 1);
        runner.stop().await;
        next_start_sends_nothing_more(&bench).await;
        assert_eq!(bench.welcomed(), [MEMBER]);
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_join_from_before_an_operator_erasure_sends_nothing() {
    late_events_send_nothing(Missed::Join).await;
}

#[tokio::test]
async fn onboarding_queue_join_and_leave_from_before_an_operator_erasure_send_nothing() {
    late_events_send_nothing(Missed::JoinAndLeave).await;
}

#[tokio::test]
async fn onboarding_queue_leave_from_before_an_operator_erasure_sends_nothing() {
    late_events_send_nothing(Missed::Leave).await;
}

#[tokio::test]
async fn onboarding_queue_rejoin_from_before_an_operator_erasure_sends_nothing() {
    late_events_send_nothing(Missed::LeaveAndRejoin).await;
}

/// The operator should pause the bot first. If the bot runs on, it may already
/// have the join.
#[tokio::test]
async fn onboarding_queue_operator_erasure_stops_a_running_bot() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let (ws, runner) = bench.start().await;
        ws.send(resumed(2)).await;
        saved(&bench, 2).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.erase(MEMBER).await;
        let late = join(3, MEMBER, JOINED_AT);
        ws.send(late.clone()).await;
        while !runner.task.is_finished() && bench.recorded("member_join").await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        nothing_is_known_or_sent(&bench, "while the bot ran").await;
        let reason = failure(runner).await;
        assert!(reason.contains("record changed from outside"), "{reason}");
        drop(ws);
        assert_eq!(bench.sequence().await, 2, "nothing refused is saved");

        let (ws, runner) = start_after(&bench, &[late]).await;
        nothing_is_known_or_sent(&bench, "after the restart").await;
        let (other, now) = (MEMBER + 1, now_millis_for_test());
        bench.world().here.insert(other, now);
        let seq = bench.sequence().await + 1;
        ws.send(join(seq, other, now)).await;
        assert_eq!(bench.settled(seq).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), [other], "everybody else joins as before");
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The completed request says which stay is older. The operator's erasure takes
/// the request, and nothing says it any more.
#[tokio::test]
async fn onboarding_queue_operator_erasure_after_a_completed_request_sends_nothing() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        bench.erase(MEMBER).await;
        let requests: i64 = sqlx::query_scalar("SELECT count(*) FROM retention_deletion_requests")
            .fetch_one(bench.db.pool())
            .await
            .unwrap();
        assert_eq!(requests, 0);
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (_ws, runner) = start_after(&bench, &[join(2, MEMBER, JOINED_AT)]).await;
        nothing_is_known_or_sent(&bench, "after both").await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Without an operator erasure a completed request can only go with its server's
/// data. What it stopped does not wake up, and the next stay is a normal one.
#[tokio::test]
async fn onboarding_queue_expired_request_does_not_wake_what_it_stopped() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (_ws, runner) = start_after(&bench, &[join(2, MEMBER, JOINED_AT)]).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        assert!(bench.welcomed().is_empty());
        runner.stop().await;

        sqlx::query("DELETE FROM retention_deletion_requests")
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (ws, runner) = start_after(&bench, &[]).await;
        assert!(bench.welcomed().is_empty());
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
        leaves(&bench, &ws).await;
        joins(&bench, &ws).await;
        assert_eq!(bench.welcomed(), [MEMBER]);
        assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The bot cannot read when the request was completed. It keeps the job until it
/// can, and sends nothing before.
#[tokio::test]
async fn onboarding_queue_unreadable_request_sends_nothing_and_keeps_the_job() {
    let bench = Bench::new().await;
    let result = bounded(async {
        delete_member(&bench, "400000000000000000").await;
        bench.store_join(2, MEMBER, JOINED_AT, RECEIPT_AT).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        sqlx::query("ALTER TABLE retention_deletion_requests RENAME TO unreadable")
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (ws, runner) = bench.start().await;
        ws.send(resumed(3)).await;
        let reason = failure(runner).await;
        assert!(
            reason.contains("onboarding worker failed (store)"),
            "{reason}"
        );
        assert!(posts(&bench.mock).is_empty());
        assert_eq!(bench.open_jobs().await, 1);

        sqlx::query("ALTER TABLE unreadable RENAME TO retention_deletion_requests")
            .execute(bench.db.pool())
            .await
            .unwrap();
        let (_ws, runner) = start_after(&bench, &[]).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 2));
        assert!(posts(&bench.mock).is_empty());
        assert!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await.is_empty());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member accepts the rules, or `pending` says that they still have to.
pub(super) fn rules(seq: u64, pending: bool, joined_at: i64) -> Value {
    json!({"op":0,"s":seq,"t":"GUILD_MEMBER_UPDATE","d":{
        "guild_id":server().to_string(),
        "user":{"id":MEMBER.to_string(),"username":"mock-member","discriminator":"0","bot":false},
        "roles":[],"pending":pending,"joined_at":joined_at_wire(joined_at)
    }})
}

/// The member stays, and nothing tells their stay from one before the erasure or
/// the opt-out. They can use the picker, but neither that nor the accepted rules
/// bring a message about them. A new join does.
async fn only_a_new_join_brings_messages(bench: &Bench, ws: &GatewayFixture) {
    opens_the_picker(bench).await;
    let seq = bench.sequence().await;
    ws.send(rules(seq + 1, true, JOINED_AT)).await;
    ws.send(rules(seq + 2, false, JOINED_AT)).await;
    assert_eq!(bench.settled(seq + 2).await, ("completed".into(), 1));
    let prompted = bench.recorded(EVENT_ONBOARDING_PROMPTED).await;
    opens_the_picker(bench).await;
    leaves(bench, ws).await;
    let sent = (bench.welcomed(), bench.goodbyes());
    assert_eq!(sent, (vec![], 0), "in the same stay");
    assert!(prompted.is_empty());

    joins(bench, ws).await;
    assert_eq!(bench.welcomed(), [MEMBER], "a new stay is a normal one");
    assert_eq!(bench.recorded(EVENT_ONBOARDING_PROMPTED).await, [MEMBER]);
    assert_eq!(leaves(bench, ws).await, 1);
}

#[tokio::test]
async fn onboarding_queue_same_stay_after_an_opt_in_sends_nothing() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        let (ws, runner) = bench.start().await;
        let mut waiting = join(2, MEMBER, JOINED_AT);
        waiting["d"]["pending"] = true.into();
        ws.send(waiting).await;
        assert_eq!(bench.settled(2).await, ("completed".into(), 1));
        bench.opt_out_and_back_in(MEMBER).await;
        only_a_new_join_brings_messages(&bench, &ws).await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// The member was here all the time. If `imported`, the operator then loads the
/// member list, which gives them a join time again.
async fn same_stay_after_an_operator_erasure(imported: bool) {
    let bench = Bench::new().await;
    let result = bounded(async {
        let known = vec![fact(EventType::MemberJoin, MEMBER, JOINED_AT)];
        bench.store_dispatch(2, known, None).await;
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.erase(MEMBER).await;
        if imported {
            let listed = FunnelWrite {
                member_id: Some(MEMBER.to_string()),
                guild_id: server().to_string(),
                event_type: "member_join".into(),
                occurred_at: joined_at_wire(JOINED_AT),
                source: "backfill:member_list".into(),
                metadata: None,
            };
            let db = CutoverDb::from_pool(bench.db.pool().clone());
            assert!(record_event(&db, &listed).await.unwrap().0);
        }
        // The bot notices the accepted rules only if this start describes the server.
        wait_too_long(&bench).await;
        let (ws, runner) = start_after(&bench, &[]).await;
        only_a_new_join_brings_messages(&bench, &ws).await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_same_stay_after_an_operator_erasure_sends_nothing() {
    same_stay_after_an_operator_erasure(false).await;
}

#[tokio::test]
async fn onboarding_queue_imported_member_list_is_no_new_join() {
    same_stay_after_an_operator_erasure(true).await;
}

#[tokio::test]
async fn onboarding_queue_opted_out_member_is_not_named_when_they_leave() {
    let bench = Bench::new().await;
    let result = bounded(async {
        let (ws, runner) = bench.start().await;
        joins(&bench, &ws).await;
        let db = CutoverDb::from_pool(bench.db.pool().clone());
        let (guild, member) = (server().to_string(), MEMBER.to_string());
        opt_out_member(&db, &guild, &member, "queue-recovery-test")
            .await
            .unwrap();
        assert_eq!(leaves(&bench, &ws).await, 0);
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// `/reopen`, or the button in the start channel.
fn picker_request(from_start: bool) -> OnboardingJob {
    let server = server().to_string();
    let mut request = json!({
        "application_id":"999","authorizing_integration_owners":{"0":server},
        "id":"333","token":"mock-callback","version":1,"guild_id":server,
        "attachment_size_limit":10485760,
        "member":{"user":{"id":MEMBER.to_string(),"username":"mock-member","discriminator":"0"},
            "permissions":"0","roles":[],"deaf":false,"mute":false,"flags":0},
        "type":2,
        "data":{"id":"444","name":"reopen","type":1,
            "options":[{"name":"kind","type":3,"value":"session"}]}
    });
    if from_start {
        request["type"] = 3.into();
        request["data"] = json!({"custom_id":START_BUTTON_ID,"component_type":2,"values":[]});
        request["message"] = json!({
            "id":"98","channel_id":"12","type":0,"content":"","tts":false,"pinned":false,"flags":0,
            "author":{"id":"999","username":"bot","discriminator":"0","bot":true},
            "timestamp":"2026-12-04T00:00:00.000000+00:00","edited_timestamp":null,
            "mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[]
        });
    }
    OnboardingJob::Interaction(Box::new(serde_json::from_value(request).unwrap()))
}

/// The start channel exists only in production and in staging.
pub(super) async fn opens_the_picker(bench: &Bench) {
    let executor = ActionExecutor::with_proxy(TOKEN.into(), Some(bench.mock.origin())).unwrap();
    let runtime = bench.runtime(executor);
    let replies = || {
        let requests = bench.mock.requests();
        let edits = requests.iter().filter(|request| request.method == "PATCH");
        edits
            .map(|edit| serde_json::from_slice::<Value>(&edit.body).unwrap())
            .collect::<Vec<_>>()
    };
    let has_start = std::env::var_os("TWO_DEPLOY_ENV").is_some();
    for (from_start, answers) in [(false, 1), (true, usize::from(has_start))] {
        let before = replies().len();
        runtime
            .handle(picker_request(from_start), now_millis_for_test())
            .await
            .unwrap();
        let replies = replies();
        assert_eq!(
            replies.len(),
            before + answers,
            "from the start channel: {from_start}"
        );
        let reply = replies.last().unwrap();
        let text = reply["content"].as_str().unwrap();
        assert!(text.contains("Here's your session picker"), "{text}");
        assert_ne!(reply["components"], json!([]));
    }
}

/// The bot missed the join and says nothing. The member can still open the picker
/// themselves.
#[tokio::test]
async fn onboarding_queue_erased_member_can_still_open_the_picker() {
    let bench = Bench::new().await;
    let result = bounded(async {
        bench.world().here.insert(MEMBER, JOINED_AT);
        bench.erase(MEMBER).await;
        let (_ws, runner) = start_after(&bench, &[join(2, MEMBER, JOINED_AT)]).await;
        nothing_is_known_or_sent(&bench, "before they ask").await;
        opens_the_picker(&bench).await;
        nothing_is_known_or_sent(&bench, "after they asked").await;
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}

/// Acknowledgement, three reads, the role, three reads, two channels and the answer.
const GAME_CHOICE_REQUESTS: usize = 11;

struct ChoiceTable {
    roles: HashMap<u64, BTreeSet<String>>,
}

impl ChoiceTable {
    fn answer(&mut self, request: &RestRequest) -> Option<ScriptedResponse> {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        if path.ends_with("/callback") {
            return Some(ScriptedResponse::status(204));
        }
        if path.ends_with("/messages/@original") {
            return Some(ScriptedResponse::json(200, json!({"id":"98"})));
        }
        let path = path.strip_prefix(&format!("/guilds/{}/", server()))?;
        if path == "roles" {
            let role = |id: &str, permissions: &str| json!({"id":id,"permissions":permissions});
            let mut roles = vec![role(&server().to_string(), "3072"), role(BOT_ROLE, "0")];
            roles.extend(GAME_PICKS.iter().map(|pick| role(pick.role_id, "0")));
            return Some(ScriptedResponse::json(200, Value::Array(roles)));
        }
        let (id, role) = match path.strip_prefix("members/")?.split_once("/roles/") {
            Some((id, role)) => (id, Some(role)),
            None => (path.strip_prefix("members/")?, None),
        };
        let held = self.roles.get_mut(&id.parse().unwrap())?;
        let Some(role) = role else {
            let member = json!({"user":{"id":id,"bot":false},"roles":held,"pending":false});
            return Some(ScriptedResponse::json(200, member));
        };
        if request.method == "PUT" {
            held.insert(role.to_owned());
        } else {
            held.remove(role);
        }
        Some(ScriptedResponse::status(204))
    }
}

struct PauseLane {
    key: TokenKey,
    attempts: AtomicUsize,
    pause_at: AtomicUsize,
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl std::fmt::Debug for PauseLane {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PauseLane")
            .field("attempts", &self.attempts)
            .field("pause_at", &self.pause_at)
            .finish_non_exhaustive()
    }
}

impl PauseLane {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            key: TokenKey::for_bot_token(TOKEN).unwrap(),
            attempts: AtomicUsize::new(0),
            pause_at: AtomicUsize::new(usize::MAX),
            reached: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        })
    }

    fn arm(&self, pause_at: usize) {
        self.attempts.store(0, Ordering::SeqCst);
        self.pause_at.store(pause_at, Ordering::SeqCst);
    }
}

impl SendAdmission for PauseLane {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        let pause_at = self.pause_at.load(Ordering::SeqCst);
        Box::pin(async move {
            if attempt == pause_at {
                self.reached.notify_one();
                self.resume.notified().await;
            }
            Ok(AdmissionPermit::new(Box::new(Released)))
        })
    }
}

fn game_choice(seq: u64, id: &str, member: u64, keys: &[&str]) -> Value {
    let mut choice = component(seq, id, &format!("token-{id}"));
    choice["d"]["guild_id"] = json!(server().to_string());
    choice["d"]["authorizing_integration_owners"] = json!({"0":server().to_string()});
    choice["d"]["member"]["user"]["id"] = json!(member.to_string());
    choice["d"]["data"]["custom_id"] = json!(GAME_SELECT_ID);
    choice["d"]["data"]["values"] = json!(keys);
    choice
}

fn legacy_runtime(bench: &Bench, lane: Arc<dyn SendAdmission>) -> OnboardingRuntime {
    ensure_crypto_provider();
    let executor =
        ActionExecutor::with_admission(TOKEN.into(), Some(bench.mock.origin()), lane).unwrap();
    let vars = [
        ("DISCORD_GUILD_ID", server().to_string()),
        ("TWO_ONBOARDING_MODE", "legacy".into()),
    ]
    .map(|(key, value)| (key.to_owned(), value));
    OnboardingRuntime::new(
        bench.db.pool().clone(),
        executor,
        &HashMap::from(vars),
        server(),
        999,
    )
    .unwrap()
}

async fn install_choice_responder(bench: &mut Bench, members: impl Iterator<Item = u64>) {
    let table = Arc::new(Mutex::new(ChoiceTable {
        roles: members.map(|member| (member, BTreeSet::new())).collect(),
    }));
    let world = bench.world.clone();
    bench.mock = MockRest::with_responder(move |request| {
        table
            .lock()
            .unwrap()
            .answer(request)
            .unwrap_or_else(|| answer(&world.lock().unwrap(), request))
    })
    .await;
}

async fn wait_job_started(bench: &Bench, session: &str, seq: u64, must_stay_running: bool) {
    loop {
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM gateway_onboarding_jobs WHERE session_id = $1 AND seq = $2",
        )
        .bind(session)
        .bind(seq as i64)
        .fetch_optional(bench.db.pool())
        .await
        .unwrap();
        match state.as_deref() {
            Some("running") => return,
            Some("completed") if !must_stay_running => return,
            Some("completed") => {
                panic!("job {seq} completed before erasure while advisory lock should hold it")
            }
            _ => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
}

async fn settled_in(bench: &Bench, session: &str, seq: u64) -> (String, i32) {
    loop {
        let row: Option<(String, i32)> = sqlx::query_as(
            "SELECT state, attempts FROM gateway_onboarding_jobs
             WHERE session_id = $1 AND seq = $2",
        )
        .bind(session)
        .bind(seq as i64)
        .fetch_optional(bench.db.pool())
        .await
        .unwrap();
        match row {
            Some(row) if row.0 != "pending" && row.0 != "running" => return row,
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

/// Restart after `erase_member` cleared `verified_checkpoint`, following the
/// real resume -> identify flow into a fresh `session`.
async fn restart_after_erasure(
    bench: &Bench,
    runtime: OnboardingRuntime,
    session: &str,
) -> (GatewayFixture, Runner) {
    let (mut ws, mut next) = (gateway(true).await, gateway(true).await);
    let runner = run_with(
        bench,
        runtime,
        None,
        &ws.mock.url,
        &next.mock.url,
        |_, _| {},
    )
    .await;
    let auth = tokio::select! {
        auth = ws.mock.authentication() => auth,
        auth = next.mock.authentication() => auth,
    };
    assert_eq!(auth["op"], 6);
    let last = auth["d"]["seq"].as_u64().unwrap() + 1;
    ws.send(resumed(last)).await;
    saved(bench, last).await;
    assert_eq!(next.mock.authentication().await["op"], 2);
    describe_session(&next, session, None).await;
    in_session(bench, session).await;
    (next, runner)
}

async fn assert_member_erased(bench: &Bench, member: u64, point: usize) {
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM members WHERE member_id = $1)
              + (SELECT count(*) FROM events WHERE member_id = $1)
              + (SELECT count(*) FROM gateway_onboarding_jobs WHERE strpos(payload, $1) > 0)",
    )
    .bind(member.to_string())
    .fetch_one(bench.db.pool())
    .await
    .unwrap();
    assert_eq!(
        rows, 0,
        "point {point}: erased member kept {rows} row(s) after running and waiting choices finished"
    );
}

async fn step_within<T>(
    bench: &Bench,
    lane: &PauseLane,
    point: usize,
    step: &str,
    future: impl Future<Output = T>,
) -> T {
    match tokio::time::timeout(DEADLINE, future).await {
        Ok(value) => value,
        Err(_) => {
            let jobs: Vec<(i64, String, i32)> = sqlx::query_as(
                "SELECT seq, state, attempts FROM gateway_onboarding_jobs ORDER BY seq",
            )
            .fetch_all(bench.db.pool())
            .await
            .unwrap_or_default();
            panic!(
                "point {point}: timed out at {step} (attempts={}, pause_at={}, jobs={jobs:?})",
                lane.attempts.load(Ordering::SeqCst),
                lane.pause_at.load(Ordering::SeqCst),
            );
        }
    }
}

#[tokio::test]
async fn onboarding_queue_erasing_member_during_game_choice_leaves_no_rows() {
    let mut bench = Bench::new().await;
    install_choice_responder(&mut bench, MEMBER..MEMBER + 2 * GAME_CHOICE_REQUESTS as u64).await;
    let result = bounded_by(6 * DEADLINE, async {
        let lane = PauseLane::new();
        let (mut ws, mut runner) = bench.start_with(legacy_runtime(&bench, lane.clone())).await;
        ws.send(resumed(2)).await;
        step_within(
            &bench,
            &lane,
            0,
            "resume seq 2",
            wait_sequence(&bench.store(), 2),
        )
        .await;
        let mut session = bench.store().load().await.unwrap().unwrap().session_id;
        let mut next_id = 8100_u64;
        let mut expected_others = Vec::new();
        for point in 0..GAME_CHOICE_REQUESTS {
            let member = MEMBER + 2 * point as u64;
            let other = member + 1;
            let first_seq = bench.sequence().await + 1;
            let waiting_seq = first_seq + 1;
            let first_id = format!("{}", next_id);
            let waiting_id = format!("{}", next_id + 1);
            let other_id = format!("{}", next_id + 2);
            next_id += 3;

            lane.arm(point);
            ws.send(game_choice(first_seq, &first_id, member, &["shooters"]))
                .await;
            step_within(
                &bench,
                &lane,
                point,
                "lane.reached",
                lane.reached.notified(),
            )
            .await;
            step_within(
                &bench,
                &lane,
                point,
                "first_seq started",
                wait_job_started(&bench, &session, first_seq, true),
            )
            .await;

            ws.send(game_choice(waiting_seq, &waiting_id, member, &["survival"]))
                .await;
            // At point 0 (ack) and point 10 (reply), the first choice does not hold
            // the game_picker lock, so the waiting choice can complete before polling.
            step_within(
                &bench,
                &lane,
                point,
                "waiting_seq started",
                wait_job_started(&bench, &session, waiting_seq, matches!(point, 1..=9)),
            )
            .await;

            // `erase_member` clears `verified_checkpoint`, so no new dispatch may
            // arrive before the in-flight choices finish; restart afterwards just
            // as an operator must after `erase-member`.
            step_within(&bench, &lane, point, "bench.erase", bench.erase(member)).await;
            lane.pause_at.store(usize::MAX, Ordering::SeqCst);
            lane.resume.notify_one();

            for (label, done) in [
                ("first_seq settled", first_seq),
                ("waiting_seq settled", waiting_seq),
            ] {
                assert_eq!(
                    step_within(
                        &bench,
                        &lane,
                        point,
                        label,
                        settled_in(&bench, &session, done)
                    )
                    .await,
                    ("completed".into(), 1)
                );
            }
            assert_member_erased(&bench, member, point).await;

            step_within(&bench, &lane, point, "runner.stop", runner.stop()).await;
            session = format!("erasure-{point}");
            let (next_ws, next_runner) = step_within(
                &bench,
                &lane,
                point,
                "restart_after_erasure",
                restart_after_erasure(&bench, legacy_runtime(&bench, lane.clone()), &session),
            )
            .await;
            ws = next_ws;
            runner = next_runner;

            let other_seq = bench.sequence().await + 1;
            ws.send(game_choice(other_seq, &other_id, other, &["horror"]))
                .await;
            assert_eq!(
                step_within(
                    &bench,
                    &lane,
                    point,
                    "other_seq settled",
                    settled_in(&bench, &session, other_seq),
                )
                .await,
                ("completed".into(), 1)
            );
            expected_others.push(other);
        }
        assert_eq!(
            bench.recorded(EVENT_GAME_ROLES_SELECTED).await,
            expected_others
        );
        assert_eq!(bench.recorded(EVENT_CHANNEL_ROUTED).await, expected_others);
        assert!(!runner.task.is_finished());
        step_within(
            &bench,
            &lane,
            GAME_CHOICE_REQUESTS,
            "runner.stop",
            runner.stop(),
        )
        .await;
    })
    .await;
    bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_deletion_request_during_game_choice_leaves_no_rows() {
    let mut bench = Bench::new().await;
    let other = MEMBER + 1;
    install_choice_responder(&mut bench, [MEMBER, other].into_iter()).await;
    let result = bounded_by(2 * DEADLINE, async {
        let lane = PauseLane::new();
        let (ws, runner) = bench.start_with(legacy_runtime(&bench, lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        let request_id = request_member_deletion(
            bench.db.pool(),
            &server().to_string(),
            &MEMBER.to_string(),
            "400000000000000000",
        )
        .await
        .unwrap()
        .request_id;

        let session = bench.store().load().await.unwrap().unwrap().session_id;
        // Pause after role writes, right before the choice records its events.
        lane.arm(8);
        ws.send(game_choice(3, "8203", MEMBER, &["shooters"])).await;
        lane.reached.notified().await;
        wait_job_started(&bench, &session, 3, true).await;

        ws.send(game_choice(4, "8204", MEMBER, &["survival"])).await;
        wait_job_started(&bench, &session, 4, true).await;

        fulfill_user_deletion(bench.db.pool(), &request_id)
            .await
            .unwrap();
        lane.pause_at.store(usize::MAX, Ordering::SeqCst);
        lane.resume.notify_one();

        ws.send(game_choice(5, "8205", other, &["horror"])).await;
        for done in [3, 4, 5] {
            assert_eq!(bench.settled(done).await, ("completed".into(), 1));
        }
        assert_member_erased(&bench, MEMBER, 8).await;
        assert_eq!(bench.recorded(EVENT_GAME_ROLES_SELECTED).await, [other]);
        assert_eq!(bench.recorded(EVENT_CHANNEL_ROUTED).await, [other]);
        assert!(!runner.task.is_finished());
        runner.stop().await;
    })
    .await;
    bench.finish(result).await;
}
