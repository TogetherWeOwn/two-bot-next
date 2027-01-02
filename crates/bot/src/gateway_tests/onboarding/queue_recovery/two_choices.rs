//! Choices that come while the bot sends something else. The send lane takes one request
//! at a time and refuses the next one at once.

use std::collections::BTreeSet;

use two_bot_core::send_admission::PgSendAdmission;

use super::*;

/// How long Discord takes to answer. Longer than the gap that the bot leaves between two
/// requests, so that they meet.
const ANSWERS_IN: Duration = Duration::from_millis(150);

/// Discord's side of the game picker.
#[derive(Default)]
struct Table {
    acknowledged: Vec<String>,
    /// What the bot said in the end.
    answers: HashMap<String, String>,
    roles: HashMap<u64, BTreeSet<String>>,
    slow: bool,
    callback_delay: Option<Duration>,
    channel_delay: Option<Duration>,
    reply_delay: Option<Duration>,
}

impl Table {
    fn answer(&mut self, request: &RestRequest) -> Option<ScriptedResponse> {
        let path = request.path.strip_prefix("/api/v10").unwrap();
        if let Some(path) = path.strip_suffix("/callback") {
            self.acknowledged.push(path.rsplit_once('-')?.1.to_owned());
            return Some(ScriptedResponse::status(204));
        }
        if let Some(path) = path.strip_suffix("/messages/@original") {
            let id = path.rsplit_once('-')?.1.to_owned();
            if !self.acknowledged.contains(&id) {
                let body = json!({"code":10015,"message":"Unknown Webhook"});
                return Some(ScriptedResponse::json(404, body));
            }
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let said = body["content"].as_str().unwrap().to_owned();
            self.answers.insert(id, said);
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

fn games(keys: &[&str]) -> BTreeSet<String> {
    let picks = GAME_PICKS.iter().filter(|pick| keys.contains(&pick.key));
    picks.map(|pick| pick.role_id.to_owned()).collect()
}

fn choice(seq: u64, id: &str, member: u64, keys: &[&str]) -> Value {
    let mut choice = component(seq, id, &format!("token-{id}"));
    choice["d"]["guild_id"] = json!(server().to_string());
    choice["d"]["authorizing_integration_owners"] = json!({"0":server().to_string()});
    choice["d"]["member"]["user"]["id"] = json!(member.to_string());
    choice["d"]["data"]["custom_id"] = json!(GAME_SELECT_ID);
    choice["d"]["data"]["values"] = json!(keys);
    choice
}

struct Picker {
    bench: Bench,
    table: Arc<Mutex<Table>>,
}

impl Picker {
    async fn new(members: u64, slow: bool) -> Self {
        let mut bench = Bench::new().await;
        let table = Arc::new(Mutex::new(Table {
            roles: (MEMBER..MEMBER + members)
                .map(|member| (member, BTreeSet::new()))
                .collect(),
            slow,
            ..Default::default()
        }));
        let (world, seen) = (bench.world.clone(), table.clone());
        bench.mock = MockRest::with_responder(move |request| {
            let mut table = seen.lock().unwrap();
            let response = table
                .answer(request)
                .unwrap_or_else(|| answer(&world.lock().unwrap(), request));
            let delay = if request.path.ends_with("/callback") {
                table
                    .callback_delay
                    .or_else(|| table.slow.then_some(ANSWERS_IN))
            } else if request.path.ends_with("/messages/@original") {
                table
                    .reply_delay
                    .or_else(|| table.slow.then_some(ANSWERS_IN))
            } else if request.path.contains("/channels/") {
                table
                    .channel_delay
                    .or_else(|| table.slow.then_some(ANSWERS_IN))
            } else {
                table.slow.then_some(ANSWERS_IN)
            };
            match delay {
                Some(delay) => response.delayed(delay),
                None => response,
            }
        })
        .await;
        Self { bench, table }
    }

    fn runtime(&self, lane: Arc<dyn SendAdmission>) -> OnboardingRuntime {
        ensure_crypto_provider();
        let origin = Some(self.bench.mock.origin());
        let executor = ActionExecutor::with_admission(TOKEN.into(), origin, lane).unwrap();
        let vars = [
            ("DISCORD_GUILD_ID", server().to_string()),
            ("TWO_ONBOARDING_MODE", "legacy".into()),
        ]
        .map(|(key, value)| (key.to_owned(), value));
        let pool = self.bench.db.pool().clone();
        OnboardingRuntime::new(pool, executor, &HashMap::from(vars), server(), 999).unwrap()
    }

    fn table(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap()
    }

    async fn running(&self, seq: i64) {
        let state = "SELECT state FROM gateway_onboarding_jobs WHERE seq = $1";
        loop {
            let current: Option<String> = sqlx::query_scalar(state)
                .bind(seq)
                .fetch_optional(self.bench.db.pool())
                .await
                .unwrap();
            match current.as_deref() {
                Some("running") => return,
                None | Some("pending") => tokio::time::sleep(Duration::from_millis(5)).await,
                other => panic!("the choice has ended: {other:?}"),
            }
        }
    }

    async fn settled(&self, runner: &mut Runner, seq: u64) -> (String, i32) {
        tokio::select! {
            stopped = &mut runner.task => {
                let table = self.table();
                panic!(
                    "the gateway stopped: {stopped:?}; acknowledged {:?}, answered {:?}",
                    table.acknowledged, table.answers
                )
            }
            settled = self.bench.settled(seq) => settled,
        }
    }
}

#[tokio::test]
async fn onboarding_queue_two_members_who_choose_at_once_both_get_their_roles() {
    let picker = Picker::new(2, true).await;
    let bench = &picker.bench;
    let result = bounded_by(2 * DEADLINE, async {
        let lane = PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap();
        let (ws, mut runner) = bench.start_with(picker.runtime(Arc::new(lane))).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        let (first, second) = (["shooters", "survival"], ["horror", "retro"]);
        ws.send(choice(3, "7301", MEMBER, &first)).await;
        ws.send(choice(4, "7302", MEMBER + 1, &second)).await;
        for seq in [3, 4] {
            let settled = picker.settled(&mut runner, seq).await;
            assert_eq!(settled, ("completed".into(), 1));
        }

        {
            let mut table = picker.table();
            table.acknowledged.sort();
            assert_eq!(table.acknowledged, ["7301", "7302"], "each once");
            for id in ["7301", "7302"] {
                assert!(
                    table.answers[id].starts_with("Done."),
                    "{:?}",
                    table.answers
                );
            }
            assert_eq!(table.roles[&MEMBER], games(&first));
            assert_eq!(table.roles[&(MEMBER + 1)], games(&second));
        }
        let recorded = bench.recorded(EVENT_GAME_ROLES_SELECTED).await;
        assert_eq!(recorded, [MEMBER, MEMBER + 1]);
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

/// Both choices have to wait for the same request. The later one must still be the one
/// that counts.
#[tokio::test]
async fn onboarding_queue_last_of_two_quick_choices_counts() {
    let picker = Picker::new(1, false).await;
    let bench = &picker.bench;
    let result = bounded_by(3 * DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        for round in 0..4 {
            let seq = 3 + 2 * round;
            let (before, after) = (format!("74{seq:02}"), format!("74{:02}", seq + 1));
            let other_request = lane.admit().await.unwrap();
            ws.send(choice(seq, &before, MEMBER, &["shooters"])).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            ws.send(choice(seq + 1, &after, MEMBER, &["survival"]))
                .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            other_request
                .finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .unwrap();
            for seq in [seq, seq + 1] {
                let settled = picker.settled(&mut runner, seq).await;
                assert_eq!(settled, ("completed".into(), 1));
            }
            let table = picker.table();
            assert_eq!(table.roles[&MEMBER], games(&["survival"]), "round {round}");
        }
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

/// Acknowledgement, three reads, the role, three reads, two channels and the answer.
const CHOICE_REQUESTS: usize = 11;

#[tokio::test]
async fn onboarding_queue_choice_waits_when_any_of_its_requests_meets_a_busy_lane() {
    let picker = Picker::new(CHOICE_REQUESTS as u64, false).await;
    let result = bounded_by(3 * DEADLINE, async {
        for held in 0..CHOICE_REQUESTS {
            let member = MEMBER + held as u64;
            let id = format!("75{held:02}");
            let (_, lane) = shared_lane(&picker.bench, held..held + BUSY_ATTEMPTS);
            let made = choice(2, &id, member, &["shooters"])["d"].take();
            let made = OnboardingJob::Interaction(serde_json::from_value(made).unwrap());
            let outcome = picker.runtime(lane.clone()).handle(made, RECEIPT_AT).await;
            let table = picker.table();
            let said = table.answers.get(&id);
            assert!(
                said.is_some_and(|said| said.starts_with("Done.")),
                "request {held} met a busy lane: {outcome:?}, {said:?}"
            );
            assert_eq!(table.roles[&member], games(&["shooters"]));
            assert!(lane.attempts.load(Ordering::SeqCst) >= CHOICE_REQUESTS + BUSY_ATTEMPTS);
        }
    })
    .await;
    picker.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_choice_admitted_near_cutoff_completes_and_frees_lane() {
    let picker = Picker::new(2, true).await;
    let bench = &picker.bench;
    let result = bounded_by(2 * DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        let (first, second) = (["shooters", "survival"], ["horror", "retro"]);
        let held = lane.admit().await.unwrap();
        let sent = tokio::time::Instant::now();
        ws.send(choice(3, "7601", MEMBER, &first)).await;
        wait_sequence(&bench.store(), 3).await;
        // Leave scheduling and Postgres headroom before the 2.5 s receipt cutoff.
        tokio::time::sleep_until(sent + Duration::from_millis(2150)).await;
        held.finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .unwrap();

        let settled = picker.settled(&mut runner, 3).await;
        assert_eq!(settled, ("completed".into(), 1));

        let free = lane
            .admit()
            .await
            .expect("send lane must be free after late acknowledgement");
        free.finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .unwrap();

        ws.send(choice(4, "7602", MEMBER + 1, &second)).await;
        let settled = picker.settled(&mut runner, 4).await;
        assert_eq!(settled, ("completed".into(), 1));

        {
            let table = picker.table();
            assert_eq!(table.acknowledged, ["7601", "7602"]);
            for id in ["7601", "7602"] {
                assert!(
                    table.answers[id].starts_with("Done."),
                    "{:?}",
                    table.answers
                );
            }
            assert_eq!(table.roles[&MEMBER], games(&first));
            assert_eq!(table.roles[&(MEMBER + 1)], games(&second));
        }
        let recorded = bench.recorded(EVENT_GAME_ROLES_SELECTED).await;
        assert_eq!(recorded, [MEMBER, MEMBER + 1]);
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_unanswered_callback_is_never_retried() {
    let picker = Picker::new(1, false).await;
    picker.table().callback_delay = Some(Duration::from_secs(30));
    let bench = &picker.bench;
    let result = bounded_by(DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        let started = tokio::time::Instant::now();
        ws.send(choice(3, "7701", MEMBER, &["shooters"])).await;
        wait_sequence(&bench.store(), 3).await;

        let settled = picker.settled(&mut runner, 3).await;
        assert_eq!(settled, ("interrupted".into(), 1));
        assert!(
            started.elapsed() < Duration::from_secs(12),
            "settled in {:?}",
            started.elapsed()
        );
        {
            let table = picker.table();
            assert_eq!(table.acknowledged, ["7701"], "sent once, never retried");
            assert!(table.answers.is_empty(), "{:?}", table.answers);
            assert!(table.roles[&MEMBER].is_empty(), "{:?}", table.roles);
        }
        assert!(bench.recorded(EVENT_GAME_ROLES_SELECTED).await.is_empty());
        assert!(matches!(lane.admit().await, Err(AdmissionError::Blocked)));
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_unanswered_callback_does_not_hang_other_members() {
    let picker = Picker::new(2, false).await;
    picker.table().callback_delay = Some(Duration::from_secs(30));
    let bench = &picker.bench;
    let result = bounded_by(DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        let started = tokio::time::Instant::now();
        ws.send(choice(3, "7701", MEMBER, &["shooters"])).await;
        wait_sequence(&bench.store(), 3).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        ws.send(choice(4, "7702", MEMBER + 1, &["horror"])).await;
        wait_sequence(&bench.store(), 4).await;

        let other = picker.settled(&mut runner, 4).await;
        assert_eq!(other, ("interrupted".into(), 1));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "other member settled in {:?}",
            started.elapsed()
        );
        let first = picker.settled(&mut runner, 3).await;
        assert_eq!(first, ("interrupted".into(), 1));
        assert!(
            started.elapsed() < Duration::from_secs(12),
            "first member settled in {:?}",
            started.elapsed()
        );
        {
            let table = picker.table();
            assert_eq!(
                table.acknowledged,
                ["7701"],
                "only the first callback hit the wire once"
            );
            assert!(table.answers.is_empty(), "{:?}", table.answers);
            assert!(table.roles[&MEMBER].is_empty(), "{:?}", table.roles);
            assert!(table.roles[&(MEMBER + 1)].is_empty(), "{:?}", table.roles);
        }
        assert!(bench.recorded(EVENT_GAME_ROLES_SELECTED).await.is_empty());
        assert!(matches!(lane.admit().await, Err(AdmissionError::Blocked)));
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_session_change_retracts_first_and_cancels_waiting_second_choice() {
    let picker = Picker::new(1, false).await;
    picker.table().channel_delay = Some(Duration::from_millis(400));
    let bench = &picker.bench;
    let result = bounded_by(DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        ws.send(choice(3, "7801", MEMBER, &["shooters"])).await;
        ws.send(choice(4, "7802", MEMBER, &["survival"])).await;
        loop {
            let acked = {
                let table = picker.table();
                table.acknowledged.len() == 2
            };
            let channel_reads = bench
                .mock
                .requests()
                .iter()
                .filter(|request| request.method == "GET" && request.path.contains("/channels/"))
                .count();
            if acked && channel_reads >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        lane.extend(SendCooldown::FiniteMs(6000)).await.unwrap();
        while bench.recorded(EVENT_GAME_ROLES_SELECTED).await != [MEMBER] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        picker.running(4).await;

        let changed = tokio::time::Instant::now();
        ws.send(json!({"op": 9, "d": true})).await;
        assert_eq!(
            picker.settled(&mut runner, 3).await,
            ("interrupted".into(), 1)
        );
        assert_eq!(
            picker.settled(&mut runner, 4).await,
            ("interrupted".into(), 1)
        );
        assert!(
            changed.elapsed() < Duration::from_secs(4),
            "settled in {:?}",
            changed.elapsed()
        );
        assert!(
            bench.recorded(EVENT_GAME_ROLES_SELECTED).await.is_empty(),
            "committed picker rows must be retracted"
        );
        {
            let table = picker.table();
            assert!(table.answers.is_empty(), "{:?}", table.answers);
            assert_eq!(table.roles[&MEMBER], games(&["shooters"]));
            let mut acked = table.acknowledged.clone();
            acked.sort();
            assert_eq!(acked, ["7801", "7802"]);
        }
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_session_change_keeps_in_flight_first_and_cancels_waiting_second_choice() {
    let picker = Picker::new(1, false).await;
    picker.table().reply_delay = Some(Duration::from_secs(2));
    let bench = &picker.bench;
    let result = bounded_by(DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        ws.send(choice(3, "7811", MEMBER, &["shooters"])).await;
        ws.send(choice(4, "7812", MEMBER, &["survival"])).await;
        while !bench
            .mock
            .requests()
            .iter()
            .any(|request| request.path.ends_with("/token-7811/messages/@original"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        picker.running(4).await;

        let changed = tokio::time::Instant::now();
        ws.send(json!({"op": 9, "d": true})).await;
        assert_eq!(
            picker.settled(&mut runner, 4).await,
            ("interrupted".into(), 1)
        );
        assert!(
            changed.elapsed() < Duration::from_secs(6),
            "waiting second choice cancelled and answered in {:?}",
            changed.elapsed()
        );
        assert_eq!(
            picker.settled(&mut runner, 3).await,
            ("completed".into(), 1)
        );
        assert_eq!(bench.recorded(EVENT_GAME_ROLES_SELECTED).await, [MEMBER]);
        {
            let table = picker.table();
            assert_eq!(table.answers.len(), 2, "{:?}", table.answers);
            assert!(
                table.answers["7811"].starts_with("Done."),
                "{:?}",
                table.answers
            );
            assert!(
                table.answers["7812"].contains("couldn't save")
                    && table.answers["7812"].contains("choose again"),
                "{:?}",
                table.answers
            );
            assert_eq!(table.roles[&MEMBER], games(&["shooters"]));
        }
        let free = lane
            .admit()
            .await
            .expect("send lane must be free after in-flight reply completes");
        free.finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .unwrap();
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_session_change_answers_both_running_and_waiting_members() {
    let picker = Picker::new(2, false).await;
    picker.table().channel_delay = Some(Duration::from_millis(400));
    let bench = &picker.bench;
    let result = bounded_by(DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        let mut wait_second = bench.db.pool().begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{}:{}:game_picker", server(), MEMBER + 1))
            .execute(&mut *wait_second)
            .await
            .unwrap();

        ws.send(choice(3, "7821", MEMBER, &["shooters"])).await;
        ws.send(choice(4, "7822", MEMBER + 1, &["survival"])).await;
        loop {
            let acked = {
                let table = picker.table();
                table.acknowledged.len() == 2
            };
            let channel_reads = bench
                .mock
                .requests()
                .iter()
                .filter(|request| request.method == "GET" && request.path.contains("/channels/"))
                .count();
            if acked && channel_reads >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        lane.extend(SendCooldown::FiniteMs(1000)).await.unwrap();
        while bench.recorded(EVENT_GAME_ROLES_SELECTED).await != [MEMBER] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        picker.running(4).await;

        let changed = tokio::time::Instant::now();
        ws.send(json!({"op": 9, "d": true})).await;
        assert_eq!(
            picker.settled(&mut runner, 3).await,
            ("interrupted".into(), 1)
        );
        assert_eq!(
            picker.settled(&mut runner, 4).await,
            ("interrupted".into(), 1)
        );
        wait_second.rollback().await.unwrap();
        assert!(
            changed.elapsed() < Duration::from_secs(4),
            "settled in {:?}",
            changed.elapsed()
        );
        assert!(
            bench.recorded(EVENT_GAME_ROLES_SELECTED).await.is_empty(),
            "committed picker rows must be retracted"
        );
        {
            let table = picker.table();
            assert_eq!(table.answers.len(), 2, "{:?}", table.answers);
            let first = &table.answers["7821"];
            assert!(
                !first.starts_with("Done.")
                    && first.contains("couldn't finish saving")
                    && first.contains("Some roles may already have changed")
                    && first.contains("choose again"),
                "unexpected answer for 7821: {first:?}"
            );
            let second = &table.answers["7822"];
            assert!(
                !second.starts_with("Done.")
                    && second.contains("couldn't save your choice")
                    && !second.contains("Some roles may already have changed")
                    && second.contains("choose again"),
                "unexpected answer for 7822: {second:?}"
            );
            assert_eq!(table.roles[&MEMBER], games(&["shooters"]));
            assert!(table.roles[&(MEMBER + 1)].is_empty(), "{:?}", table.roles);
        }
        let free = lane
            .admit()
            .await
            .expect("send lane must be free after cut-off answers complete");
        free.finish(two_bot_core::send_admission::LaneOutcome::Sent)
            .await
            .unwrap();
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

impl Picker {
    /// Two choices of one member, acknowledged before the lane closes for `closed_ms`. The
    /// writer stalls until then, so both still have everything else to do.
    async fn two_choices_before_a_closed_lane(
        &self,
        ws: &GatewayFixture,
        lane: &PgSendAdmission,
        closed_ms: u64,
    ) {
        let mut stall = self.bench.db.pool().begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("gateway:{}:0", server()))
            .execute(&mut *stall)
            .await
            .unwrap();
        for (seq, id, game) in [(3, "7901", "shooters"), (4, "7902", "survival")] {
            ws.send(choice(seq, id, MEMBER, &[game])).await;
            while !self.table().acknowledged.iter().any(|done| done == id) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // The acknowledgement gives the lane back.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        lane.extend(SendCooldown::FiniteMs(closed_ms))
            .await
            .unwrap();
        stall.rollback().await.unwrap();
    }
}

/// The first choice gives up after 72 s. That must not come out of the 90 s of the second,
/// which would stop the gateway.
#[tokio::test]
async fn onboarding_queue_second_choice_keeps_its_time_after_a_long_wait_for_the_first() {
    let picker = Picker::new(1, false).await;
    let bench = &picker.bench;
    let result = bounded_by(Duration::from_secs(130), async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (ws, mut runner) = bench.start_with(picker.runtime(lane.clone())).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        picker
            .two_choices_before_a_closed_lane(&ws, &lane, 100_000)
            .await;

        let first = picker.settled(&mut runner, 3).await;
        assert_eq!(first, ("interrupted".into(), 1));
        let second = picker.settled(&mut runner, 4).await;
        assert_eq!(second, ("completed".into(), 1));
        {
            let table = picker.table();
            assert_eq!(table.answers.len(), 1, "{:?}", table.answers);
            assert!(
                table.answers["7902"].starts_with("I couldn't finish your selection."),
                "{:?}",
                table.answers
            );
            assert!(table.roles[&MEMBER].is_empty(), "{:?}", table.roles);
        }
        assert!(bench.recorded(EVENT_GAME_ROLES_SELECTED).await.is_empty());

        ws.send(choice(5, "7903", MEMBER, &["horror"])).await;
        let next = picker.settled(&mut runner, 5).await;
        assert_eq!(next, ("completed".into(), 1));
        assert_eq!(picker.table().roles[&MEMBER], games(&["horror"]));
        runner.stop().await;
    })
    .await;
    picker.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_shutdown_ends_a_choice_that_waits_for_an_earlier_one() {
    let picker = Picker::new(1, false).await;
    let bench = &picker.bench;
    let result = bounded_by(2 * DEADLINE, async {
        let lane = Arc::new(PgSendAdmission::new(bench.db.pool().clone(), TOKEN).unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let shutdown = async {
            let _ = stopped.await;
        };
        let runtime = picker.runtime(lane.clone());
        let (ws, runner) = bench.start_until(runtime, shutdown).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        picker
            .two_choices_before_a_closed_lane(&ws, &lane, 100_000)
            .await;
        for seq in [3, 4] {
            picker.running(seq).await;
        }

        let began = tokio::time::Instant::now();
        stop.send(()).unwrap();
        drained(runner).await;
        assert!(
            began.elapsed() < Duration::from_secs(26),
            "drained in {:?}",
            began.elapsed()
        );
        for seq in [3, 4] {
            let settled = bench.settled_now(seq).await;
            assert_eq!(settled, ("interrupted".into(), 1));
        }
        assert!(picker.table().answers.is_empty());
        assert!(bench.recorded(EVENT_GAME_ROLES_SELECTED).await.is_empty());
    })
    .await;
    picker.bench.finish(result).await;
}
