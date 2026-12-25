//! A choice whose acknowledgement has no clear outcome keeps the send slot that production
//! uses (#3712). Until its lease ends, the slot refuses everything else the bot sends.

use super::late_choice::{choice, choice_in};
use super::*;
use two_bot_core::send_admission::{PgSendAdmission, IN_FLIGHT_LEASE_MS};

const UNCONFIRMED: &str = "7121";
/// Confirmed before the slot was taken, and not answered yet.
const CONFIRMED: &str = "7122";
/// Made once the slot is free again.
const NEXT: &str = "7123";

struct Slot {
    bench: Bench,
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

    async fn start(&self) -> (GatewayFixture, Runner) {
        ensure_crypto_provider();
        let slot = PgSendAdmission::new(self.bench.db.pool().clone(), TOKEN).unwrap();
        let origin = Some(self.bench.mock.origin());
        let executor = ActionExecutor::with_admission(TOKEN.into(), origin, Arc::new(slot));
        self.bench
            .start_with(self.bench.runtime(executor.unwrap()))
            .await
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
