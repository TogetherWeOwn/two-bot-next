//! A choice whose acknowledgement has no clear outcome keeps the send slot that production
//! uses (#3712). Until its lease ends, the slot refuses everything else the bot sends.

use super::late_choice::{choice, choice_in};
use super::*;
use two_bot_core::send_admission::{ClaimFuture, PgSendAdmission};

const UNCONFIRMED: &str = "7121";
/// Confirmed before the slot was taken, and not answered yet.
const CONFIRMED: &str = "7122";
/// Made once the slot is free again.
const NEXT: &str = "7123";

struct Slot {
    bench: Bench,
}

/// The real slot behind a database that takes a while for each claim.
#[derive(Debug)]
struct SlowClaims(PgSendAdmission, Duration);

impl SendAdmission for SlowClaims {
    fn token_key(&self) -> &TokenKey {
        self.0.token_key()
    }

    fn admit(&self) -> ClaimFuture<'_> {
        Box::pin(async {
            tokio::time::sleep(self.1).await;
            self.0.admit().await
        })
    }
}

impl Slot {
    async fn new(acknowledged: ScriptedResponse, answered: ScriptedResponse) -> Self {
        let mut bench = Bench::new().await;
        let world = bench.world.clone();
        bench.mock = MockRest::with_responder(move |request| {
            if choice_in(&request.path, "/callback") == Some(UNCONFIRMED) {
                acknowledged.clone()
            } else if choice_in(&request.path, "/messages/@original").is_some() {
                answered.clone()
            } else {
                answer(&world.lock().unwrap(), request)
            }
        })
        .await;
        for member in MEMBER..MEMBER + 3 {
            bench.world().here.insert(member, JOINED_AT);
        }
        Self { bench }
    }

    fn admission(&self) -> PgSendAdmission {
        PgSendAdmission::new(self.bench.db.pool().clone(), TOKEN).unwrap()
    }

    fn runtime(&self, admission: impl SendAdmission + 'static) -> OnboardingRuntime {
        ensure_crypto_provider();
        let origin = Some(self.bench.mock.origin());
        let executor = ActionExecutor::with_admission(TOKEN.into(), origin, Arc::new(admission));
        self.bench.runtime(executor.unwrap())
    }

    async fn start(&self) -> (GatewayFixture, Runner) {
        self.bench.start_with(self.runtime(self.admission())).await
    }

    async fn held(&self) -> bool {
        sqlx::query_scalar("SELECT in_flight FROM public.discord_send_admission")
            .fetch_one(self.bench.db.pool())
            .await
            .unwrap()
    }

    async fn end_lease(&self) {
        sqlx::query(
            "UPDATE public.discord_send_admission SET in_flight_since_ms = in_flight_since_ms - $1",
        )
        .bind(IN_FLIGHT_LEASE_MS)
        .execute(self.bench.db.pool())
        .await
        .unwrap();
    }

    /// How often the bot acknowledged a choice and how often it answered it.
    fn sent(&self, id: &str) -> (usize, usize) {
        let requests = self.bench.mock.requests();
        let count = |end| {
            let about = requests.iter().filter_map(|it| choice_in(&it.path, end));
            about.filter(|about| *about == id).count()
        };
        (count("/callback"), count("/messages/@original"))
    }

    async fn settled(&self, runner: &mut Runner, seq: u64) -> (String, i32) {
        tokio::select! {
            stopped = &mut runner.task => panic!(
                "the gateway stopped: {stopped:?}; (acknowledged, answered) unconfirmed {:?}, confirmed {:?}",
                self.sent(UNCONFIRMED),
                self.sent(CONFIRMED)
            ),
            settled = self.bench.settled(seq) => settled,
        }
    }
}

fn receipt() -> ScriptedResponse {
    ScriptedResponse::json(200, json!({"id":"98"}))
}

/// The slot stays held for `longer` after the unconfirmed choice has ended. In that time
/// the confirmed one either still waits for its first read or can no longer be completed.
async fn unconfirmed_choice_ends_alone(acknowledged: ScriptedResponse, longer: Duration) {
    let slot = Slot::new(acknowledged, receipt()).await;
    let bench = &slot.bench;
    let result = bounded_by(DEADLINE + longer, async {
        let (ws, mut runner) = slot.start().await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        // Choices are acknowledged when they arrive and handled once they are saved. The
        // writer stalls, so the confirmed one still has everything to do when the
        // acknowledgement of the other takes the slot.
        let mut stall = bench.db.pool().begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("gateway:{}:0", server()))
            .execute(&mut *stall)
            .await
            .unwrap();
        let confirmed = choice(3, CONFIRMED, MEMBER + 1);
        ws.send(confirmed.clone()).await;
        let callback = |id| format!("/api/v10/interactions/{id}/token-{id}/callback");
        wait_request(&bench.mock, "POST", &callback(CONFIRMED)).await;
        while slot.held().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let unconfirmed = choice(4, UNCONFIRMED, MEMBER);
        ws.send(unconfirmed.clone()).await;
        wait_request(&bench.mock, "POST", &callback(UNCONFIRMED)).await;
        stall.rollback().await.unwrap();

        let ended = slot.settled(&mut runner, 4).await;
        assert_eq!(ended, ("interrupted".into(), 1));
        assert_eq!(slot.sent(UNCONFIRMED), (1, 0));
        let too_long = tokio::time::timeout(longer, slot.settled(&mut runner, 3)).await;
        assert!(too_long.is_err(), "the confirmed choice has no answer yet");
        assert!(slot.held().await, "that outcome is still unknown");
        assert_eq!(slot.sent(CONFIRMED), (1, 0), "nothing passes a held slot");

        slot.end_lease().await;
        let answered = slot.settled(&mut runner, 3).await;
        assert_eq!(answered, ("completed".into(), 1));
        ws.send(choice(5, NEXT, MEMBER + 2)).await;
        let next = slot.settled(&mut runner, 5).await;
        assert_eq!(next, ("completed".into(), 1));
        assert_eq!(slot.sent(NEXT), (1, 1));
        let routed = if longer.is_zero() {
            vec![MEMBER + 1, MEMBER + 2]
        } else {
            vec![MEMBER + 2]
        };
        assert_eq!(bench.recorded(EVENT_CHANNEL_ROUTED).await, routed);

        // Nor does a restart run any of them again, even if Discord repeats them.
        runner.stop().await;
        drop(ws);
        let (ws, runner) = slot.start().await;
        for packet in [confirmed, unconfirmed, resumed(6)] {
            ws.send(packet).await;
        }
        wait_sequence(&bench.store(), 6).await;
        assert_eq!(bench.open_jobs().await, 0);
        assert_eq!(slot.sent(UNCONFIRMED), (1, 0));
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        assert_eq!(bench.recorded(EVENT_CHANNEL_ROUTED).await, routed);
        assert!(!runner.task.is_finished());
        runner.stop().await;
    })
    .await;
    slot.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_acknowledgement_that_times_out_ends_only_its_choice() {
    let late = ScriptedResponse::status(204).delayed(Duration::from_secs(6));
    unconfirmed_choice_ends_alone(late, Duration::ZERO).await;
}

/// The confirmed choice gives up its reads after ten seconds. What it has to say then
/// waits for the slot.
#[tokio::test]
async fn onboarding_queue_confirmed_choice_is_answered_after_a_long_hold() {
    let late = ScriptedResponse::status(204).delayed(Duration::from_secs(6));
    unconfirmed_choice_ends_alone(late, Duration::from_secs(11)).await;
}

#[tokio::test]
async fn onboarding_queue_acknowledgement_with_a_server_error_ends_only_its_choice() {
    unconfirmed_choice_ends_alone(ScriptedResponse::status(500), Duration::ZERO).await;
}

#[tokio::test]
async fn onboarding_queue_acknowledgement_that_is_cut_off_ends_only_its_choice() {
    unconfirmed_choice_ends_alone(receipt().truncated_body(), Duration::ZERO).await;
}

/// The answer to a confirmed choice fails and takes the slot itself. That is not a choice
/// without an acknowledgement, so it still ends the start with its cause.
#[tokio::test]
async fn onboarding_queue_failed_answer_still_stops_the_gateway() {
    let slot = Slot::new(ScriptedResponse::status(204), ScriptedResponse::status(500)).await;
    let result = bounded(async {
        let (ws, runner) = slot.start().await;
        ws.send(join(2, MEMBER, JOINED_AT)).await;
        assert_eq!(slot.bench.settled(2).await, ("completed".into(), 1));
        ws.send(choice(3, CONFIRMED, MEMBER + 1)).await;
        let reason = failure(runner).await;
        assert!(
            reason.contains("onboarding worker failed (discord)"),
            "{reason}"
        );
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        assert!(slot.held().await);
    })
    .await;
    slot.bench.finish(result).await;
}

/// `/reopen`. Its answer is a menu, or plain text if there is no such picker.
fn reopen(seq: u64, id: &str, member: u64, kind: &str) -> Value {
    let mut packet = choice(seq, id, member);
    packet["d"]["type"] = json!(2);
    packet["d"]["data"] = json!({"id":"444","name":"reopen","type":1,
        "options":[{"name":"kind","type":3,"value":kind}]});
    packet
}

/// Every round of attempts ends with one that begins just before its limit and is still
/// asking for the slot when that is over. This is no failure of the answer.
#[tokio::test]
async fn onboarding_queue_menu_waits_for_a_held_slot_beside_another_choice() {
    const MENU: &str = NEXT;
    let late = ScriptedResponse::status(204).delayed(Duration::from_secs(6));
    let slot = Slot::new(late, receipt()).await;
    let bench = &slot.bench;
    let result = bounded_by(DEADLINE + Duration::from_secs(10), async {
        let claims = SlowClaims(slot.admission(), Duration::from_millis(300));
        let (ws, mut runner) = bench.start_with(slot.runtime(claims)).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        let mut stall = bench.db.pool().begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("gateway:{}:0", server()))
            .execute(&mut *stall)
            .await
            .unwrap();
        let callback = |id| format!("/api/v10/interactions/{id}/token-{id}/callback");
        for (id, packet) in [
            (CONFIRMED, choice(3, CONFIRMED, MEMBER + 1)),
            (MENU, reopen(4, MENU, MEMBER + 2, "session")),
        ] {
            ws.send(packet).await;
            wait_request(&bench.mock, "POST", &callback(id)).await;
            while slot.held().await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        ws.send(choice(5, UNCONFIRMED, MEMBER)).await;
        wait_request(&bench.mock, "POST", &callback(UNCONFIRMED)).await;
        stall.rollback().await.unwrap();

        let two_rounds = Duration::from_secs(6);
        let too_long = tokio::time::timeout(two_rounds, slot.settled(&mut runner, 4)).await;
        assert!(too_long.is_err(), "nothing passes a held slot");
        slot.end_lease().await;
        for seq in [3, 4] {
            let settled = slot.settled(&mut runner, seq).await;
            assert_eq!(settled, ("completed".into(), 1));
        }
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        assert_eq!(slot.sent(MENU), (1, 1));
        let requests = bench.mock.requests();
        let menu = requests
            .iter()
            .find(|it| choice_in(&it.path, "/messages/@original") == Some(MENU));
        let menu: Value = serde_json::from_slice(&menu.unwrap().body).unwrap();
        assert!(!menu["components"].as_array().unwrap().is_empty());
        runner.stop().await;
    })
    .await;
    slot.bench.finish(result).await;
}

/// The slot is free late in a round and Discord is slow. An answer that was cut off there
/// would have an unknown outcome and hold the slot itself.
async fn answer_that_gets_the_slot_late(kind: &str) {
    let slow = receipt().delayed(Duration::from_secs(3));
    let slot = Slot::new(ScriptedResponse::status(204), slow).await;
    let result = bounded(async {
        let runtime = slot.runtime(slot.admission());
        let packet = reopen(3, CONFIRMED, MEMBER, kind);
        let interaction = serde_json::from_value(packet["d"].clone()).unwrap();
        let held = slot.admission().admit().await.unwrap();
        let free = async {
            tokio::time::sleep(Duration::from_millis(2300)).await;
            held.finish(two_bot_core::send_admission::LaneOutcome::Sent)
                .await
                .unwrap();
        };
        let answer = runtime.handle_acknowledged(&interaction, RECEIPT_AT);
        let (answered, ()) = tokio::join!(answer, free);
        assert!(answered.is_ok(), "{answered:?}");
        assert_eq!(slot.sent(CONFIRMED), (0, 1));
        assert!(!slot.held().await);
    })
    .await;
    slot.bench.finish(result).await;
}

#[tokio::test]
async fn onboarding_queue_menu_that_gets_the_slot_late_keeps_its_time() {
    answer_that_gets_the_slot_late("session").await;
}

#[tokio::test]
async fn onboarding_queue_text_that_gets_the_slot_late_keeps_its_time() {
    answer_that_gets_the_slot_late("no such picker").await;
}

/// A concurrent server lookup lets the edit wait out a cooldown past the old eight-second
/// round limit without dropping an admitted reply or leaving the send slot occupied.
#[tokio::test]
async fn onboarding_queue_answer_keeps_its_time_after_a_lookup_cooldown() {
    let slow = receipt().delayed(Duration::from_secs(3));
    let slot = Slot::new(ScriptedResponse::status(204), slow).await;
    let result = bounded(async {
        let runtime = slot.runtime(slot.admission());
        let packet = reopen(3, CONFIRMED, MEMBER, "other");
        let interaction = serde_json::from_value(packet["d"].clone()).unwrap();
        assert!(
            runtime
                .acknowledge(&interaction, tokio::time::Instant::now())
                .await
        );
        let claims = SlowClaims(slot.admission(), Duration::from_millis(300));
        let lookup = ActionExecutor::with_admission(
            TOKEN.into(),
            Some(slot.bench.mock.origin()),
            Arc::new(claims),
        )
        .unwrap();
        slot.admission()
            .extend(SendCooldown::FiniteMs(6000))
            .await
            .unwrap();
        let (_, answered) = tokio::join!(
            biased;
            lookup.server_page(),
            runtime.handle_acknowledged(&interaction, RECEIPT_AT)
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(answered.is_ok(), "{answered:?}");
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        assert!(slot.admission().admit().await.is_ok());
    })
    .await;
    slot.bench.finish(result).await;
}

/// A gateway generation change that interrupts a confirmed choice while its reply waits
/// for the send slot must retract the committed routing record.
#[tokio::test]
async fn onboarding_queue_interrupted_choice_retracts_its_routing_record() {
    let slot = Slot::new(receipt(), receipt()).await;
    let bench = &slot.bench;
    let result = bounded(async {
        let claims = SlowClaims(slot.admission(), Duration::from_millis(300));
        let (ws, mut runner) = bench.start_with(slot.runtime(claims)).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        ws.send(choice(3, CONFIRMED, MEMBER)).await;
        while bench.recorded(EVENT_CHANNEL_ROUTED).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        slot.admission()
            .extend(SendCooldown::FiniteMs(6000))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(3500)).await;
        ws.send(json!({"op": 9, "d": true})).await;
        assert_eq!(
            slot.settled(&mut runner, 3).await,
            ("interrupted".into(), 1)
        );
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        let replies: Vec<String> = bench
            .mock
            .requests()
            .into_iter()
            .filter(|request| choice_in(&request.path, "/messages/@original") == Some(CONFIRMED))
            .map(|request| String::from_utf8(request.body).unwrap())
            .collect();
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(
            replies[0].contains("couldn't save your choice")
                && replies[0].contains("choose again")
                && !replies[0].contains("On it"),
            "unexpected reply: {:?}",
            replies[0]
        );
        assert!(
            bench.recorded(EVENT_CHANNEL_ROUTED).await.is_empty(),
            "routing record must be retracted when interrupted"
        );
        runner.stop().await;
    })
    .await;
    slot.bench.finish(result).await;
}

/// A welcome whose reads took more than two seconds before a failed acknowledgement held
/// the send slot still waits out the full lease instead of stopping the gateway.
#[tokio::test]
async fn onboarding_queue_welcome_outlasts_a_slot_taken_after_slow_reads() {
    let slot = Slot::new(ScriptedResponse::status(500), receipt()).await;
    let bench = &slot.bench;
    let result = bounded_by(Duration::from_secs(85), async {
        bench.world().read_delay = Duration::from_secs(4);
        let (ws, mut runner) = slot.start().await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        ws.send(join(3, MEMBER, JOINED_AT)).await;
        wait_request(
            &bench.mock,
            "GET",
            &format!("/api/v10/guilds/{}/members/{MEMBER}", server()),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        ws.send(choice(4, UNCONFIRMED, MEMBER + 1)).await;
        assert_eq!(
            slot.settled(&mut runner, 4).await,
            ("interrupted".into(), 1)
        );
        assert_eq!(slot.sent(UNCONFIRMED), (1, 0));
        assert!(slot.held().await);
        assert_eq!(slot.settled(&mut runner, 3).await, ("completed".into(), 1));
        assert_eq!(bench.welcomed(), vec![MEMBER]);
        runner.stop().await;
    })
    .await;
    slot.bench.finish(result).await;
}

/// A gateway generation change while a confirmed choice's reply PATCH is already on the
/// wire lets that single reply finish and keeps its committed routing record.
#[tokio::test]
async fn onboarding_queue_generation_change_during_in_flight_reply_keeps_its_routing_record() {
    let slot = Slot::new(receipt(), receipt().delayed(Duration::from_secs(2))).await;
    let bench = &slot.bench;
    let result = bounded(async {
        let (ws, mut runner) = slot.start().await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        ws.send(choice(3, CONFIRMED, MEMBER)).await;
        while slot.sent(CONFIRMED).1 == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ws.send(json!({"op": 9, "d": true})).await;
        assert_eq!(slot.settled(&mut runner, 3).await, ("completed".into(), 1));
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        assert_eq!(bench.recorded(EVENT_CHANNEL_ROUTED).await, vec![MEMBER]);
        assert!(!slot.held().await);
        runner.stop().await;
    })
    .await;
    slot.bench.finish(result).await;
}

/// A gateway generation change while a `/reopen` menu PATCH is already on the wire lets
/// that bounded reply finish and frees the send slot.
#[tokio::test]
async fn onboarding_queue_generation_change_during_in_flight_reopen_menu_frees_the_slot() {
    let slot = Slot::new(receipt(), receipt().delayed(Duration::from_secs(2))).await;
    let bench = &slot.bench;
    let result = bounded(async {
        let (ws, mut runner) = slot.start().await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        ws.send(reopen(3, CONFIRMED, MEMBER, "session")).await;
        while slot.sent(CONFIRMED).1 == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ws.send(json!({"op": 9, "d": true})).await;
        assert_eq!(slot.settled(&mut runner, 3).await, ("completed".into(), 1));
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        let requests = bench.mock.requests();
        let menu = requests
            .iter()
            .find(|it| choice_in(&it.path, "/messages/@original") == Some(CONFIRMED));
        let menu: Value = serde_json::from_slice(&menu.unwrap().body).unwrap();
        assert!(!menu["components"].as_array().unwrap().is_empty());
        assert!(!slot.held().await);
        runner.stop().await;
    })
    .await;
    slot.bench.finish(result).await;
}

/// Real Postgres send admission that skips the acknowledgement's `admit_reply` and pauses
/// after the reply's `admit_reply` claim is granted in the database, before returning the
/// permit to the caller.
#[derive(Debug)]
struct GatedReplyAfterAck {
    inner: PgSendAdmission,
    calls: std::sync::atomic::AtomicUsize,
    granted: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl SendAdmission for GatedReplyAfterAck {
    fn token_key(&self) -> &TokenKey {
        self.inner.token_key()
    }

    fn admit(&self) -> ClaimFuture<'_> {
        self.inner.admit()
    }

    fn admit_reply(&self) -> ClaimFuture<'_> {
        let inner = self.inner.clone();
        let gate = self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 1;
        let granted = Arc::clone(&self.granted);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let permit = inner.admit_reply().await?;
            if gate {
                granted.notify_one();
                release.notified().await;
            }
            Ok(permit)
        })
    }
}

/// A gateway generation change while the database is granting the send slot for an
/// onboarding reply releases that exact unused slot immediately instead of leaving it
/// held until the 60 s lease expires (#3906).
#[tokio::test]
async fn onboarding_queue_generation_change_during_reply_grant_frees_the_slot() {
    let slot = Slot::new(receipt(), receipt()).await;
    let bench = &slot.bench;
    let result = bounded(async {
        let granted = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let claims = GatedReplyAfterAck {
            inner: slot.admission(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            granted: Arc::clone(&granted),
            release: Arc::clone(&release),
        };
        let (ws, mut runner) = bench.start_with(slot.runtime(claims)).await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;
        ws.send(choice(3, CONFIRMED, MEMBER)).await;
        granted.notified().await;
        assert!(slot.held().await, "DB grant must already hold the slot");
        assert_eq!(slot.sent(CONFIRMED), (1, 0), "reply must not be dispatched");
        assert_eq!(
            bench.recorded(EVENT_CHANNEL_ROUTED).await,
            vec![MEMBER],
            "routing must be committed before the reply claim"
        );

        ws.send(json!({"op": 9, "d": true})).await;
        while !bench.recorded(EVENT_CHANNEL_ROUTED).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        release.notify_one();

        assert_eq!(
            slot.settled(&mut runner, 3).await,
            ("interrupted".into(), 1)
        );
        assert!(!slot.held().await, "unused slot must be released at once");
        assert!(slot.admission().admit().await.is_ok());
        assert_eq!(slot.sent(CONFIRMED), (1, 1));
        let replies: Vec<String> = bench
            .mock
            .requests()
            .into_iter()
            .filter(|request| choice_in(&request.path, "/messages/@original") == Some(CONFIRMED))
            .map(|request| String::from_utf8(request.body).unwrap())
            .collect();
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(
            replies[0].contains("couldn't save your choice")
                && replies[0].contains("choose again")
                && !replies[0].contains("On it"),
            "unexpected reply: {:?}",
            replies[0]
        );
        runner.stop().await;
    })
    .await;
    slot.bench.finish(result).await;
}
