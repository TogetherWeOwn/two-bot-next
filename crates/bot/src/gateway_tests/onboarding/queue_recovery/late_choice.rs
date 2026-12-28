//! A choice that Discord gave up on before the bot could acknowledge it (#3666).

use super::*;

/// Discord takes the acknowledgement of a choice for this long.
const ACKNOWLEDGE_WITHIN: Duration = Duration::from_secs(3);
const LATE: &str = "6601";
const TIMELY: &str = "6602";

/// Discord's side of the choices. One that was never acknowledged has no response, so
/// there is nothing to edit.
struct Choices {
    made: HashMap<String, std::time::Instant>,
    acknowledged: Vec<String>,
    unknown_response: fn() -> ScriptedResponse,
}

impl Choices {
    fn answer(&mut self, request: &RestRequest) -> Option<ScriptedResponse> {
        if let Some(id) = choice_in(&request.path, "/callback") {
            if self.made[id].elapsed() > ACKNOWLEDGE_WITHIN {
                let body = json!({"code":10062,"message":"Unknown interaction"});
                return Some(ScriptedResponse::json(404, body));
            }
            self.acknowledged.push(id.to_owned());
            return Some(ScriptedResponse::status(204));
        }
        let id = choice_in(&request.path, "/messages/@original")?;
        Some(if self.acknowledged.iter().any(|known| known == id) {
            ScriptedResponse::json(200, json!({"id":"98"}))
        } else {
            (self.unknown_response)()
        })
    }
}

/// The choice that a request is about. Its token is `token-` and its ID.
pub(super) fn choice_in<'a>(path: &'a str, end: &str) -> Option<&'a str> {
    path.strip_suffix(end)?
        .rsplit_once("/token-")
        .map(|it| it.1)
}

fn unknown_webhook() -> ScriptedResponse {
    ScriptedResponse::json(404, json!({"code":10015,"message":"Unknown Webhook"}))
        .delayed(Duration::from_millis(500))
}

struct Table {
    bench: Bench,
    choices: Arc<Mutex<Choices>>,
}

impl Table {
    async fn new(unknown_response: fn() -> ScriptedResponse) -> Self {
        let mut bench = Bench::new().await;
        let choices = Arc::new(Mutex::new(Choices {
            made: HashMap::new(),
            acknowledged: Vec::new(),
            unknown_response,
        }));
        let (world, seen) = (bench.world.clone(), choices.clone());
        bench.mock = MockRest::with_responder(move |request| {
            let choice = seen.lock().unwrap().answer(request);
            choice.unwrap_or_else(|| answer(&world.lock().unwrap(), request))
        })
        .await;
        for member in [MEMBER, MEMBER + 1] {
            bench.world().here.insert(member, JOINED_AT);
        }
        Self { bench, choices }
    }

    fn made(&self, id: &str, at: std::time::Instant) {
        self.choices.lock().unwrap().made.insert(id.to_owned(), at);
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

    /// Wait for `work`, which needs the gateway to keep running.
    async fn while_running<T>(&self, runner: &mut Runner, work: impl Future<Output = T>) -> T {
        tokio::select! {
            stopped = &mut runner.task => panic!(
                "the gateway stopped: {stopped:?}; (acknowledged, answered) late {:?}, timely {:?}",
                self.sent(LATE),
                self.sent(TIMELY)
            ),
            done = work => done,
        }
    }
}

pub(super) fn choice(seq: u64, id: &str, member: u64) -> Value {
    let mut choice = component(seq, id, &format!("token-{id}"));
    choice["d"]["guild_id"] = json!(server().to_string());
    choice["d"]["authorizing_integration_owners"] = json!({"0":server().to_string()});
    choice["d"]["member"]["user"]["id"] = json!(member.to_string());
    choice
}

#[tokio::test]
async fn onboarding_queue_late_choice_leaves_the_gateway_and_other_choices_alone() {
    let table = Table::new(unknown_webhook).await;
    let bench = &table.bench;
    let result = bounded(async {
        // The timely choice is still at work when Discord refuses the late one's answer.
        bench.world().read_delay = Duration::from_secs(1);
        let (ws, mut runner) = bench.start().await;
        ws.send(resumed(2)).await;
        wait_sequence(&bench.store(), 2).await;

        // The writer stalls, so the full queue keeps the bot from reading the late choice.
        let mut stall = bench.db.pool().begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("gateway:{}:0", server()))
            .execute(&mut *stall)
            .await
            .unwrap();
        let late = 3 + crate::dispatch::DISPATCH_BACKLOG as u64 + 8;
        for seq in 3..late {
            ws.send(resumed(seq)).await;
        }
        let made = std::time::Instant::now();
        table.made(LATE, made);
        let late_choice = choice(late, LATE, MEMBER);
        ws.send(late_choice.clone()).await;
        tokio::time::sleep(ACKNOWLEDGE_WITHIN + Duration::from_millis(200)).await;
        assert_eq!(table.sent(LATE), (0, 0), "the bot has not read it");
        stall.rollback().await.unwrap();

        let answer = format!("/api/v10/webhooks/1111/token-{LATE}/messages/@original");
        let refused = wait_request(&bench.mock, "PATCH", &answer);
        table.while_running(&mut runner, refused).await;
        table.made(TIMELY, std::time::Instant::now());
        let timely_choice = choice(late + 1, TIMELY, MEMBER + 1);
        ws.send(timely_choice.clone()).await;

        let settled = table.while_running(&mut runner, bench.settled(late + 1));
        assert_eq!(settled.await, ("completed".into(), 1));
        assert_eq!(bench.settled(late).await, ("interrupted".into(), 1));
        assert_eq!(table.sent(LATE), (1, 1));
        assert_eq!(table.sent(TIMELY), (1, 1));
        assert_eq!(bench.recorded(EVENT_CHANNEL_ROUTED).await, [MEMBER + 1]);

        // Nor does a restart run either of them again, even if Discord repeats them.
        runner.stop().await;
        drop(ws);
        let (ws, mut runner) = bench.start().await;
        for packet in [late_choice, timely_choice, resumed(late + 2)] {
            ws.send(packet).await;
        }
        let store = bench.store();
        let caught_up = wait_sequence(&store, late + 2);
        table.while_running(&mut runner, caught_up).await;
        assert_eq!(bench.open_jobs().await, 0);
        assert_eq!(table.sent(LATE), (1, 1));
        assert_eq!(table.sent(TIMELY), (1, 1));
        assert_eq!(bench.recorded(EVENT_CHANNEL_ROUTED).await, [MEMBER + 1]);
        runner.stop().await;
    })
    .await;
    table.bench.finish(result).await;
}

/// Only a missing response is expected. Every other failure of that edit still ends the
/// start with its cause.
#[tokio::test]
async fn onboarding_queue_other_failures_of_a_late_answer_still_stop_the_gateway() {
    let failures: [fn() -> ScriptedResponse; 4] = [
        || ScriptedResponse::json(404, json!({"code":10008,"message":"Unknown Message"})),
        || ScriptedResponse::status(404),
        || ScriptedResponse::json(403, json!({"code":10015,"message":"Unknown Webhook"})),
        || ScriptedResponse::status(500),
    ];
    for unknown_response in failures {
        let table = Table::new(unknown_response).await;
        let result = bounded(async {
            let (ws, runner) = table.bench.start().await;
            // A queue that is still starting can claim a choice before the bot has its token
            // at hand, and then closes it without an answer.
            ws.send(join(2, MEMBER, JOINED_AT)).await;
            assert_eq!(table.bench.settled(2).await, ("completed".into(), 1));
            let long_ago = std::time::Instant::now() - 2 * ACKNOWLEDGE_WITHIN;
            table.made(LATE, long_ago);
            ws.send(choice(3, LATE, MEMBER)).await;
            let reason = failure(runner).await;
            assert!(
                reason.contains("onboarding worker failed (discord)"),
                "{reason}"
            );
            assert_eq!(table.sent(LATE), (1, 1));
        })
        .await;
        table.bench.finish(result).await;
    }
}
