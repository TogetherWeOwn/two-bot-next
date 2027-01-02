//! Automod while another Discord call has the send lane (#3512). Discord is a mock that
//! remembers the messages, and the lane is busy before the calls that a test names.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::{advance, Instant};
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey,
};
use two_bot_discord::automod_lane::{LANE_WAIT, LAST_START, STUCK_PAUSE};

use super::*;

const TOKEN: &str = "automod-lane-token";
const STAFF_ROLE: &str = "666666666666666666";
const EXEMPT_ROLE: &str = "888888888888888888";
/// The worker's limit for one delivery.
const PROCESS_MAX: Duration = Duration::from_secs(12);
const FREE: Duration = Duration::ZERO;
const SHORT: Duration = Duration::from_secs(1);
const FOR_LONG: Duration = Duration::from_secs(3_600);

/// The messages and their author as Discord knows them now, and how it answers.
struct World {
    messages: HashMap<String, serde_json::Value>,
    author_roles: Vec<&'static str>,
    author_role_permissions: &'static str,
    owner: &'static str,
    answers_after: Duration,
    delete_answer: Option<ScriptedResponse>,
}

fn answer(world: &mut World, request: &common::RestRequest) -> ScriptedResponse {
    let path = request.path.strip_prefix("/api/v10").unwrap();
    let guild = format!("/guilds/{STAGING_GUILD_ID}");
    let missing = || ScriptedResponse::json(404, json!({"code": 10008, "message": "Unknown"}));
    let role = |id: &str, position: u8, permissions: String| json!({"id": id, "position": position, "permissions": permissions});
    let answer = if let Some(id) = path.strip_prefix(&format!("/channels/{CHANNEL}/messages/")) {
        if request.method == "DELETE" {
            match world.messages.remove(id) {
                Some(_) => world
                    .delete_answer
                    .clone()
                    .unwrap_or(ScriptedResponse::status(204)),
                None => missing(),
            }
        } else {
            let message = world.messages.get(id).cloned();
            message.map_or_else(missing, |message| ScriptedResponse::json(200, message))
        }
    } else if path == guild {
        let bot = PERM_MODERATE_MEMBERS | (1 << 13);
        ScriptedResponse::json(
            200,
            json!({"id": STAGING_GUILD_ID, "owner_id": world.owner, "roles": [
                role(STAGING_GUILD_ID, 0, "0".into()),
                role(AUTHOR_ROLE, 1, world.author_role_permissions.into()),
                role(EXEMPT_ROLE, 2, "0".into()),
                // May ban, so automod protects it.
                role(STAFF_ROLE, 3, "4".into()), role(BOT_ROLE, 5, bot.to_string()),
            ]}),
        )
    } else if path == "/users/@me" {
        ScriptedResponse::json(200, json!({"id": BOT, "username": "bot", "bot": true}))
    } else if path == format!("{guild}/members/{BOT}") {
        ScriptedResponse::json(200, member_json(BOT, BOT_ROLE))
    } else if path == format!("{guild}/members/{AUTHOR}") {
        let member = json!({"user": {"id": AUTHOR}, "roles": world.author_roles});
        ScriptedResponse::json(200, member)
    } else {
        panic!("unexpected request: {} {path}", request.method)
    };
    let delay = answer.delay.max(world.answers_after);
    answer.delayed(delay)
}

type Change = Box<dyn FnOnce(&mut World) + Send>;

#[derive(Default)]
struct Busy {
    /// How long the lane stays busy when each next call comes.
    before: VecDeque<Duration>,
    until: Option<Instant>,
    /// Calls that got the lane.
    calls: usize,
    /// What happens when the lane refuses the call with this number.
    change: Option<(usize, Change)>,
}

/// The lane as `PgSendAdmission` behaves: one holder, and everyone else is refused.
struct Lane {
    key: TokenKey,
    held: Arc<AtomicBool>,
    busy: Mutex<Busy>,
    refused: AtomicUsize,
    world: Arc<Mutex<World>>,
}

impl std::fmt::Debug for Lane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Lane")
    }
}

struct Release(Arc<AtomicBool>);

impl SendCompletion for Release {
    fn complete(
        self: Box<Self>,
        _: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        self.0.store(false, Ordering::SeqCst);
        Box::pin(ready(Ok(())))
    }
}

impl Lane {
    fn claim(&self) -> Result<AdmissionPermit, AdmissionError> {
        let mut busy = self.busy.lock().unwrap();
        let now = Instant::now();
        let until = match busy.until {
            Some(until) => until,
            None => now + busy.before.pop_front().unwrap_or(FREE),
        };
        busy.until = Some(until);
        if now < until || self.held.load(Ordering::SeqCst) {
            self.refused.fetch_add(1, Ordering::SeqCst);
            let calls = busy.calls;
            if let Some((_, change)) = busy.change.take_if(|(call, _)| *call == calls) {
                change(&mut self.world.lock().unwrap());
            }
            return Err(AdmissionError::Blocked);
        }
        busy.until = None;
        busy.calls += 1;
        self.held.store(true, Ordering::SeqCst);
        Ok(AdmissionPermit::new(Box::new(Release(self.held.clone()))))
    }
}

impl SendAdmission for Lane {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(ready(self.claim()))
    }
}

/// One server with a bad message `9001`, and automod with the real lookups.
struct Bench {
    activation: AutomodActivation<MemLedger, RestAutomodFacts>,
    ledger: MemLedger,
    lane: Arc<Lane>,
    world: Arc<Mutex<World>>,
    mock: MockRest,
}

const BAD: &str = "9001";

impl Bench {
    async fn new() -> Self {
        Self::with_bypass(EXEMPT_ROLE).await
    }

    async fn with_bypass(bypass_role_ids: &str) -> Self {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let world = Arc::new(Mutex::new(World {
            messages: HashMap::new(),
            author_roles: vec![AUTHOR_ROLE],
            author_role_permissions: "0",
            owner: OWNER,
            answers_after: FREE,
            delete_answer: None,
        }));
        let state = world.clone();
        let mock =
            MockRest::with_responder(move |request| answer(&mut state.lock().unwrap(), request))
                .await;
        let lane = Arc::new(Lane {
            key: TokenKey::for_bot_token(TOKEN).unwrap(),
            held: Arc::default(),
            busy: Mutex::default(),
            refused: AtomicUsize::new(0),
            world: world.clone(),
        });
        let rest = ActionExecutor::with_admission(TOKEN.into(), Some(mock.origin()), lane.clone())
            .expect("governed executor builds against the mock");
        let ledger = MemLedger::default();
        let facts = RestAutomodFacts::new(rest.clone(), OWNER.into(), HashSet::new());
        let vars = [
            ("TWO_AUTOMOD", "1"),
            ("TWO_AUTOMOD_ENFORCE", "1"),
            ("TWO_AUTOMOD_BAD_WORDS", "blocked"),
            ("TWO_AUTOMOD_BYPASS_ROLE_IDS", bypass_role_ids),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()));
        let runtime = AutomodRuntime::new(
            AutomodConfig::from_map(&HashMap::from(vars)).unwrap(),
            AutomodScope {
                guild_id: STAGING_GUILD_ID.into(),
                live_approved: false,
            },
        );
        let bench = Self {
            activation: AutomodActivation::new(runtime, ledger.clone(), facts, rest),
            ledger,
            lane,
            world,
            mock,
        };
        bench.says(BAD, "blocked");
        bench
    }

    /// The message is on Discord. Its event has not arrived yet.
    fn says(&self, id: &str, content: &str) {
        let message = message_json(id, content);
        let mut world = self.world.lock().unwrap();
        world.messages.insert(id.into(), message);
    }

    fn busy(&self, before: impl IntoIterator<Item = Duration>) {
        *self.lane.busy.lock().unwrap() = Busy {
            before: before.into_iter().collect(),
            ..Busy::default()
        };
    }

    fn changes_at(&self, call: usize, change: impl FnOnce(&mut World) + Send + 'static) {
        self.lane.busy.lock().unwrap().change = Some((call, Box::new(change)));
    }

    async fn process(&self, delivery: MessageDelivery) -> ActivationOutcome {
        self.activation.process(delivery, AT).await.outcome
    }

    fn refused(&self) -> usize {
        self.lane.refused.load(Ordering::SeqCst)
    }

    /// The messages that Discord was told to delete, in order.
    fn deletes(&self) -> Vec<String> {
        let calls = calls(&self.mock).into_iter();
        calls
            .filter(|(method, _)| method == "DELETE")
            .map(|(_, path)| path.rsplit('/').next().unwrap().to_owned())
            .collect()
    }

    /// Deletes, and the author's count.
    fn effects(&self) -> (usize, u64) {
        (self.deletes().len(), self.ledger.violations())
    }
}

fn edit(world: &mut World, content: &str) {
    let mut message = message_json(BAD, content);
    message["edited_timestamp"] = json!("2026-10-02T00:01:00.000000+00:00");
    world.messages.insert(BAD.into(), message);
}

fn edited() -> MessageDelivery {
    let edit = json!({"id": BAD, "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID,
        "edited_timestamp": "2026-10-02T00:01:00.000000+00:00"});
    partial_edit_delivery(
        &PartialEdit::from_dispatch(&edit).unwrap(),
        1_790_726_460_000,
    )
}

/// The lane is free until call `n`, and then busy for `long`.
fn busy_at(n: usize, long: Duration) -> Vec<Duration> {
    let mut before = vec![FREE; n];
    before.push(long);
    before
}

/// A create makes four reads and the delete. An edit reads the message and its author
/// before them.
#[tokio::test(start_paused = true)]
async fn a_busy_lane_delays_the_delete_and_does_not_lose_it() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (is_edit, calls) in [(false, 5), (true, 7)] {
        let each = (0..calls).map(|n| (format!("before call {n}"), busy_at(n, SHORT)));
        let all = ("before every call".to_owned(), vec![SHORT / 10; calls + 2]);
        for (name, before) in each.chain([all]) {
            let bench = Bench::new().await;
            let delivery = || {
                if is_edit {
                    edited()
                } else {
                    create(BAD, "blocked")
                }
            };
            if is_edit {
                edit(&mut bench.world.lock().unwrap(), "blocked");
            }
            bench.busy(before);
            let began = Instant::now();
            let outcome = bench.process(delivery()).await;
            let took = began.elapsed();
            assert_eq!(
                (outcome, bench.effects()),
                (completed(true, CompletionKind::Deleted), (1, 1)),
                "edit: {is_edit}, busy {name}"
            );
            assert!(bench.refused() > 0, "busy {name}");
            // The waits, and the reads that the executor sends 110 ms apart.
            assert!(took < LANE_WAIT + SHORT, "busy {name}: it took {took:?}");

            let again = bench.process(delivery()).await;
            if is_edit {
                // An edit reads its message first, and that is deleted now.
                assert_eq!(again, ActivationOutcome::Unavailable);
            } else {
                assert!(matches!(again, ActivationOutcome::Duplicate(Some(_))));
            }
            assert_eq!(bench.effects(), (1, 1), "a replay does nothing");
            bench.mock.shutdown().await;
        }
    }
}

struct Meanwhile {
    name: &'static str,
    change: fn(&mut World),
    /// Deletes, count and outcome if it happens before the message is counted.
    uncounted: (usize, u64, CompletionKind),
    /// The same if it happens while the delete waits.
    counted: (usize, u64, CompletionKind),
}

#[tokio::test(start_paused = true)]
async fn automod_acts_on_the_message_as_it_is_after_the_wait() {
    use CompletionKind::{AlreadyProcessed, Deleted, Protected};
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let meanwhile = |name, change, uncounted, counted| Meanwhile {
        name,
        change,
        uncounted,
        counted,
    };
    let (gone, counted) = ((0, 0, AlreadyProcessed), (0, 1, AlreadyProcessed));
    let deleted = (1, 1, Deleted);
    let changes = [
        meanwhile("nothing", |_| {}, deleted, deleted),
        meanwhile("cleaned", |world| edit(world, "fine"), gone, counted),
        meanwhile(
            "still bad",
            |world| edit(world, "blocked too"),
            deleted,
            deleted,
        ),
        meanwhile("removed", |world| world.messages.clear(), gone, counted),
        meanwhile(
            "now exempt",
            |world| world.author_roles.push(EXEMPT_ROLE),
            gone,
            counted,
        ),
        meanwhile(
            "now staff",
            |world| world.author_roles.push(STAFF_ROLE),
            (0, 1, Protected),
            counted,
        ),
        meanwhile(
            "their role may ban now",
            |world| world.author_role_permissions = "4",
            (0, 1, Protected),
            counted,
        ),
        meanwhile(
            "now the owner",
            |world| world.owner = AUTHOR,
            (0, 1, Protected),
            counted,
        ),
    ];
    // Reads 0 to 3 are about the server, the bot and the author. After a wait, read 4 is
    // the message.
    let twice = |first, second| {
        let mut before = busy_at(first, SHORT / 2);
        before.resize(second, FREE);
        before.push(SHORT / 2);
        (before, second)
    };
    let uncounted = [0, 1, 2, 3]
        .map(|n| (busy_at(n, SHORT), n))
        .into_iter()
        .chain([twice(0, 2), twice(0, 4)]);
    // Without a wait before it, the delete is call 4. After its refusal, calls 4 to 7
    // read the server, the bot, the author and the message. With a wait before it, the
    // delete is call 5.
    let counted = [(busy_at(4, SHORT), 4), twice(0, 5)]
        .into_iter()
        .chain([5, 6, 7].map(|n| twice(4, n)));
    let waits = uncounted
        .map(|wait| (wait, false))
        .chain(counted.map(|wait| (wait, true)));
    let mut wrong = Vec::new();
    for ((before, call), is_counted) in waits {
        for change in &changes {
            let bench = Bench::new().await;
            bench.busy(before.clone());
            bench.changes_at(call, change.change);
            let outcome = bench.process(create(BAD, "blocked")).await;
            assert!(bench.lane.busy.lock().unwrap().change.is_none());

            let (deletes, violations, kind) = if is_counted {
                change.counted
            } else {
                change.uncounted
            };
            let expected = (completed(kind == Deleted, kind), (deletes, violations));
            let found = (outcome, bench.effects());
            if found != expected {
                let name = change.name;
                wrong.push(format!(
                    "{name} at call {call}: {found:?}, want {expected:?}"
                ));
            }
            bench.mock.shutdown().await;
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Protected staff keep their message, and it counts, as without a wait.
#[tokio::test(start_paused = true)]
async fn a_wait_does_not_change_what_staff_get() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for before in [vec![], busy_at(0, SHORT), busy_at(3, SHORT)] {
        let bench = Bench::new().await;
        bench.world.lock().unwrap().author_roles = vec![STAFF_ROLE];
        bench.busy(before);
        let outcome = bench.process(create(BAD, "blocked")).await;
        assert_eq!(outcome, completed(false, CompletionKind::Protected));
        assert_eq!(bench.effects(), (0, 1));
        bench.mock.shutdown().await;
    }
}

/// The third copy of a message is deleted and counted once, with an unrelated message
/// between the copies. A copy that names an erased member has no claim on record.
#[tokio::test(start_paused = true)]
async fn a_repeat_survives_the_wait_whichever_copies_are_on_record() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for unrecorded in [vec![], vec!["9101"], vec!["9102"], vec!["9101", "9102"]] {
        for before in [vec![], busy_at(0, SHORT), busy_at(4, SHORT)] {
            let bench = Bench::new().await;
            let private = MemLedger::default();
            for (id, content) in [("9101", "again"), ("9102", "again"), ("9103", "hello")] {
                bench.says(id, content);
                let delivery = create(id, content);
                let outcome = if unrecorded.contains(&id) {
                    let activation = &bench.activation;
                    activation
                        .process_with(&private, delivery, AT)
                        .await
                        .outcome
                } else {
                    bench.process(delivery).await
                };
                assert!(matches!(outcome, ActivationOutcome::Completed(done) if !done.matched));
            }
            bench.says("9104", "again");
            bench.busy(before.clone());
            let outcome = bench.process(create("9104", "again")).await;
            assert_eq!(
                (outcome, bench.deletes(), bench.ledger.violations()),
                (
                    completed(true, CompletionKind::Deleted),
                    vec!["9104".to_owned()],
                    1
                ),
                "not on record: {unrecorded:?}, busy: {before:?}"
            );
            assert_eq!(private.violations(), 0);
            bench.mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_lane_that_stays_busy_costs_one_wait_for_all_messages() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let bench = Bench::new().await;
    bench.busy([FOR_LONG]);
    let began = Instant::now();
    for id in (9001..9021).map(|id| id.to_string()) {
        let id = id.as_str();
        bench.says(id, "blocked");
        let outcome = bench.process(create(id, "blocked")).await;
        assert_eq!(outcome, ActivationOutcome::Unavailable);
    }
    // One wait, and then one refused read each, 110 ms apart.
    let took = began.elapsed();
    assert!((LANE_WAIT..LANE_WAIT * 2).contains(&took), "{took:?}");
    assert_eq!(bench.effects(), (0, 0));
    assert!(calls(&bench.mock).is_empty());

    // The holder's lease ends. A lane that is busy for a moment is worth a wait again.
    advance(STUCK_PAUSE).await;
    bench.busy([SHORT]);
    let outcome = bench.process(create(BAD, "blocked")).await;
    assert_eq!(outcome, completed(true, CompletionKind::Deleted));
    assert_eq!(bench.effects(), (1, 1));
    bench.mock.shutdown().await;
}

/// The next call that gets through ends the pause early.
#[tokio::test(start_paused = true)]
async fn automod_waits_again_as_soon_as_a_call_gets_through() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let bench = Bench::new().await;
    bench.busy([FOR_LONG]);
    bench.process(create(BAD, "blocked")).await;
    bench.busy(busy_at(1, SHORT));
    let outcome = bench.process(create(BAD, "blocked")).await;
    assert_eq!(outcome, completed(true, CompletionKind::Deleted));
    assert_eq!(bench.effects(), (1, 1));
    bench.mock.shutdown().await;
}

/// The lane is lost between the count and the delete. The message stays up, as it does
/// without a wait, and no later delivery deletes it.
#[tokio::test(start_paused = true)]
async fn a_delete_that_never_gets_the_lane_is_never_sent() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let bench = Bench::new().await;
    bench.busy(busy_at(4, FOR_LONG));
    let began = Instant::now();
    let outcome = bench.process(create(BAD, "blocked")).await;
    let took = began.elapsed();
    let kept = ActivationOutcome::Retained(RetainReason::UncertainDelete);
    assert_eq!(outcome, kept);
    assert!(took < LANE_WAIT + SHORT, "{took:?}");
    bench.busy([]);
    let again = bench.process(create(BAD, "blocked")).await;
    assert_eq!(again, ActivationOutcome::Duplicate(None));
    assert_eq!(bench.effects(), (0, 1));
    bench.mock.shutdown().await;
}

/// A message counts only if its delete still has its whole wait before the last start.
#[tokio::test(start_paused = true)]
async fn a_message_does_not_count_when_too_little_time_is_left_to_delete_it() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (answers_after, in_time) in [(150, true), (250, false)] {
        let bench = Bench::new().await;
        // A wait of 2.4 s and five reads: 3.2 s or 3.7 s of the 3.5 s that it may take.
        bench.world.lock().unwrap().answers_after = Duration::from_millis(answers_after);
        bench.busy([Duration::from_millis(2_400)]);
        let outcome = bench.process(create(BAD, "blocked")).await;
        let expected = if in_time {
            (completed(true, CompletionKind::Deleted), (1, 1))
        } else {
            (ActivationOutcome::Unavailable, (0, 0))
        };
        assert_eq!((outcome, bench.effects()), expected, "{answers_after} ms");
        bench.mock.shutdown().await;
    }
}

/// The worker cuts a delivery after 12 s, and a delete that is cut keeps the lane for a
/// minute. So the last call of a delivery that has waited starts early enough to end.
#[tokio::test(start_paused = true)]
async fn slow_answers_after_a_wait_never_reach_the_worker_limit() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mut deleted = 0;
    for answers_after in [0, 100, 200, 300, 500, 700, 1_000, 1_500, 3_000, 4_900] {
        for second in 0..8 {
            for long in [500, 1_500, 2_400] {
                let bench = Bench::new().await;
                bench.world.lock().unwrap().answers_after = Duration::from_millis(answers_after);
                let mut before = busy_at(0, Duration::from_millis(long));
                before.resize(second.max(1), FREE);
                before.push(Duration::from_millis(2_400));
                bench.busy(before);
                let began = Instant::now();
                let outcome =
                    tokio::time::timeout(PROCESS_MAX, bench.process(create(BAD, "blocked")))
                        .await
                        .expect("the worker cut it");
                let case =
                    format!("answers after {answers_after} ms, busy {long} ms, then at {second}");
                let last = bench.mock.requests().last().unwrap().received_at - began;
                assert!(last <= LAST_START, "{case}: a call began after {last:?}");
                let expected = match outcome {
                    ActivationOutcome::Completed(done) if done.deleted => (1, 1),
                    ActivationOutcome::Retained(_) => (0, 1),
                    _ => (0, 0),
                };
                assert_eq!(bench.effects(), expected, "{case}");
                deleted += expected.0;
                bench.mock.shutdown().await;
            }
        }
    }
    assert!(deleted > 0, "nothing was deleted at all");
}

#[tokio::test(start_paused = true)]
async fn a_delete_that_discord_may_have_seen_is_never_sent_again() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let refused = completed(false, CompletionKind::SanctionRefused);
    let uncertain = ActivationOutcome::Retained(RetainReason::UncertainDelete);
    let mut imitates_a_busy_lane = ScriptedResponse::status(503);
    imitates_a_busy_lane.body = AdmissionError::Blocked.to_string().into_bytes();
    let answers = [
        (ScriptedResponse::status(403), &refused),
        (ScriptedResponse::status(404), &refused),
        (ScriptedResponse::rate_limited(1.0, "1"), &uncertain),
        (ScriptedResponse::status(500), &uncertain),
        (imitates_a_busy_lane, &uncertain),
        (
            ScriptedResponse::json(200, json!({})).truncated_body(),
            &uncertain,
        ),
        (
            ScriptedResponse::status(204).delayed(Duration::from_secs(10)),
            &uncertain,
        ),
    ];
    for (nth, (answer, expected)) in answers.into_iter().enumerate() {
        let bench = Bench::new().await;
        bench.world.lock().unwrap().delete_answer = Some(answer);
        bench.busy(busy_at(4, SHORT / 10));
        // In the bot such a call keeps the lane for a minute. Here it gets free at once, so
        // that nothing but the rule keeps automod from another try.
        let free = async {
            loop {
                tokio::time::sleep(SHORT / 20).await;
                bench.lane.held.store(false, Ordering::SeqCst);
            }
        };
        let outcome = tokio::select! {
            outcome = bench.process(create(BAD, "blocked")) => outcome,
            () = free => unreachable!(),
        };
        assert_eq!(&outcome, expected, "answer {nth}");
        bench.lane.held.store(false, Ordering::SeqCst);
        let again = bench.process(create(BAD, "blocked")).await;
        assert!(matches!(again, ActivationOutcome::Duplicate(_)));
        assert_eq!(bench.effects(), (1, 1), "answer {nth}");
        bench.mock.shutdown().await;
    }
}

struct RecoverOnceLedger {
    inner: MemLedger,
    matched: AutomodMatch,
    recover_next: AtomicBool,
}

impl AutomodClaimLedger for RecoverOnceLedger {
    type Claim = MemClaim;
    type Error = String;

    fn author_on_record(&self, author_id: &str) -> bool {
        self.inner.author_on_record(author_id)
    }

    async fn ledger_claim(&self, key: &DeliveryKey) -> Result<LedgerClaim<MemClaim>, String> {
        let claim = self.inner.ledger_claim(key).await?;
        let LedgerClaim::Acquired(claim) = claim else {
            return Ok(claim);
        };
        if !self.recover_next.swap(false, Ordering::SeqCst) {
            return Ok(LedgerClaim::Acquired(claim));
        }
        assert!(self.inner.ledger_preserve(&claim, &self.matched).await?);
        Ok(LedgerClaim::Recovered(
            claim,
            Some(self.matched.clone()),
            false,
        ))
    }

    fn ledger_preserve(
        &self,
        claim: &MemClaim,
        matched: &AutomodMatch,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        self.inner.ledger_preserve(claim, matched)
    }

    fn ledger_mark_started(
        &self,
        claim: &MemClaim,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        self.inner.ledger_mark_started(claim)
    }

    fn ledger_complete(
        &self,
        claim: &MemClaim,
        outcome: &StoredOutcome,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        self.inner.ledger_complete(claim, outcome)
    }

    fn ledger_release(
        &self,
        claim: &MemClaim,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        self.inner.ledger_release(claim)
    }

    fn ledger_record(
        &self,
        claim: &MemClaim,
        subject: &MessageSubject,
        filter: AutomodFilter,
        at_iso: &str,
    ) -> impl Future<Output = Result<ViolationRecord, String>> + Send {
        self.inner.ledger_record(claim, subject, filter, at_iso)
    }
}

/// Listing `@everyone` (the guild ID) in the bypass list gives the same answer
/// with and without a wait, and on a recovered claim.
#[tokio::test(start_paused = true)]
async fn everyone_in_the_bypass_list_gives_the_same_answer_with_and_without_a_wait() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for before in [vec![], busy_at(0, SHORT), busy_at(4, SHORT)] {
        let bench = Bench::with_bypass(STAGING_GUILD_ID).await;
        bench.busy(before.clone());
        let outcome = bench.process(create(BAD, "blocked")).await;
        assert_eq!(
            (outcome, bench.effects()),
            (completed(true, CompletionKind::Deleted), (1, 1)),
            "busy: {before:?}"
        );
        bench.mock.shutdown().await;
    }
    let bench = Bench::with_bypass(STAGING_GUILD_ID).await;
    let recovered = RecoverOnceLedger {
        inner: bench.ledger.clone(),
        matched: AutomodMatch {
            subject: MessageSubject {
                guild_id: STAGING_GUILD_ID.into(),
                channel_id: CHANNEL.into(),
                message_id: BAD.into(),
                author_id: AUTHOR.into(),
            },
            filter: AutomodFilter::BadWords,
            funnel: FunnelDisposition::CaptureOnly,
        },
        recover_next: AtomicBool::new(true),
    };
    let outcome = bench
        .activation
        .process_with(&recovered, create(BAD, "blocked"), AT)
        .await
        .outcome;
    assert_eq!(
        (outcome, bench.effects()),
        (completed(true, CompletionKind::Deleted), (1, 1)),
        "recovered claim"
    );
    bench.mock.shutdown().await;
}

struct SlowFenceLedger {
    inner: MemLedger,
    delay: Duration,
}

impl AutomodClaimLedger for SlowFenceLedger {
    type Claim = MemClaim;
    type Error = String;

    fn author_on_record(&self, author_id: &str) -> bool {
        self.inner.author_on_record(author_id)
    }

    fn ledger_claim(
        &self,
        key: &DeliveryKey,
    ) -> impl Future<Output = Result<LedgerClaim<MemClaim>, String>> + Send {
        self.inner.ledger_claim(key)
    }

    fn ledger_preserve(
        &self,
        claim: &MemClaim,
        matched: &AutomodMatch,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        self.inner.ledger_preserve(claim, matched)
    }

    async fn ledger_mark_started(&self, claim: &MemClaim) -> Result<bool, String> {
        tokio::time::sleep(self.delay).await;
        self.inner.ledger_mark_started(claim).await
    }

    fn ledger_complete(
        &self,
        claim: &MemClaim,
        outcome: &StoredOutcome,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        self.inner.ledger_complete(claim, outcome)
    }

    fn ledger_release(
        &self,
        claim: &MemClaim,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        self.inner.ledger_release(claim)
    }

    fn ledger_record(
        &self,
        claim: &MemClaim,
        subject: &MessageSubject,
        filter: AutomodFilter,
        at_iso: &str,
    ) -> impl Future<Output = Result<ViolationRecord, String>> + Send {
        self.inner.ledger_record(claim, subject, filter, at_iso)
    }
}

/// If the mutation fence finishes after `LAST_START` following a wait, the
/// delete call's own start limit refuses to send it.
#[tokio::test(start_paused = true)]
async fn a_delete_delayed_past_last_start_after_a_wait_is_not_sent() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let bench = Bench::new().await;
    bench.busy(busy_at(0, SHORT));
    let slow = SlowFenceLedger {
        inner: bench.ledger.clone(),
        delay: LAST_START,
    };
    let outcome = bench
        .activation
        .process_with(&slow, create(BAD, "blocked"), AT)
        .await
        .outcome;
    assert_eq!(
        (outcome, bench.effects()),
        (
            ActivationOutcome::Retained(RetainReason::UncertainDelete),
            (0, 1)
        )
    );
    bench.mock.shutdown().await;
}
