//! A lobby reply that Discord did not confirm holds the send lane, so each
//! `/help` until the lease ends gets no reply (#3632). The dispatcher, the
//! PostgreSQL admission and the transport are the real ones. Only Discord is a
//! loopback double.

use std::collections::BTreeMap;

use super::*;
use crate::command_runtime::help_ingress::HELP_LIMIT;
use crate::command_runtime::{DISPATCH_LIMITS, LANE_BUSY, LANE_INTERACTIONS};
use crate::discord_test_common::{MockRest as Discord, ScriptedResponse};
use two_bot_core::metrics::Metrics;
use two_bot_core::send_admission::{PgSendAdmission, IN_FLIGHT_LEASE_MS};
use two_bot_testsupport::TestDatabase;

const TOKEN: &str = "help-lane-token";
const LOBBY_PRESS: u64 = 900;

struct Bench {
    db: TestDatabase,
    discord: Discord,
    runtime: Arc<CommandRuntime>,
    metrics: &'static Metrics,
    logs: crate::logging::Capture,
    _logging: tracing::subscriber::DefaultGuard,
}

impl Bench {
    async fn new() -> Self {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database");
        let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("migrated fixture");
        let lobby = format!("/interactions/{LOBBY_PRESS}/");
        let discord = Discord::with_responder(move |request| match request.method.as_str() {
            "PUT" => {
                let commands = serde_json::from_slice(&request.body).expect("command list");
                ScriptedResponse::json(200, commands)
            }
            _ if request.path.contains(&lobby) => ScriptedResponse::status(500),
            _ => ScriptedResponse::status(204),
        })
        .await;
        let lane = PgSendAdmission::new(db.pool().clone(), TOKEN).unwrap();
        let executor =
            ActionExecutor::with_admission(TOKEN.into(), Some(discord.origin()), Arc::new(lane))
                .unwrap();
        let leveling = two_bot_discord::LevelingRuntime::new(
            db.pool().clone(),
            Arc::new(executor.clone()),
            GUILD,
            two_bot_core::OnboardingGates {
                mode: two_bot_core::OnboardingMode::Legacy,
                dry_run: false,
            },
        );
        let runtime = CommandRuntime::build(
            db.pool().clone(),
            executor,
            router_with_commands(gates(true, true)),
            None,
            leveling,
            GUILD,
            Some(Vec::new()),
            None,
            None,
        );
        runtime.set_identity(1111, 1111);
        runtime.publish_registry(Some(1111)).await;
        assert!(runtime.published_commands().is_some());
        let metrics: &'static Metrics = Box::leak(Box::default());
        assert!(runtime.interaction_ack_metrics.set(metrics).is_ok());
        let logs = crate::logging::Capture::default();
        let _logging =
            tracing::subscriber::set_default(crate::logging::capture_subscriber(logs.clone()));
        Self {
            db,
            discord,
            runtime,
            metrics,
            logs,
            _logging,
        }
    }

    /// Discord answers the lobby press with HTTP 500, so the lane stays held.
    async fn fail_lobby_callback(&self) {
        let lost = self
            .runtime
            .executor()
            .answer_interaction(LOBBY_PRESS, "lobby", &callback())
            .await;
        assert!(lost.is_err_and(|error| !error.is_admission_blocked()));
    }

    /// Hand `event` to the bot as the gateway does. Returns whether it was admitted.
    fn send(&self, event: &Event) -> bool {
        self.send_received(event, Instant::now())
    }

    fn send_received(&self, event: &Event, received: Instant) -> bool {
        let now = two_bot_core::now_iso();
        self.runtime.dispatch_received(event, true, received, &now)
    }

    /// Whether the lane is held, and by which send.
    async fn lane(&self) -> (bool, i64) {
        sqlx::query_as("SELECT in_flight, generation FROM public.discord_send_admission")
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    async fn end_lease(&self) {
        sqlx::query(
            "UPDATE public.discord_send_admission SET in_flight_since_ms = in_flight_since_ms - $1",
        )
        .bind(IN_FLIGHT_LEASE_MS)
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    /// Every finished flow by interaction ID, each as `outcome/error_class`.
    fn finished(&self) -> BTreeMap<u64, Vec<String>> {
        let mut finished = BTreeMap::<u64, Vec<String>>::new();
        for line in self.logs.lines() {
            if line["msg"] == "interaction_completed" {
                let id = line["interaction_id"].as_str().unwrap().parse().unwrap();
                let outcome = line["outcome"].as_str().unwrap();
                let class = line["error_class"].as_str().unwrap_or("none");
                let flow = finished.entry(id).or_default();
                flow.push(format!("{outcome}/{class}"));
            }
        }
        finished
    }

    async fn until_finished(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.finished().len() < count {
            assert!(
                Instant::now() < deadline,
                "{count} uses, finished: {:?}",
                self.finished()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A second line for the same use would follow at once.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// Callbacks that Discord received after the command list, by interaction ID.
    fn callbacks(&self) -> BTreeMap<u64, usize> {
        let mut callbacks = BTreeMap::new();
        for request in &self.discord.requests()[1..] {
            let path: Vec<_> = request.path.split('/').collect();
            let ["", "api", "v10", "interactions", id, _, "callback"] = path[..] else {
                panic!("unexpected call: {} {}", request.method, request.path);
            };
            *callbacks.entry(id.parse().unwrap()).or_default() += 1;
        }
        callbacks
    }

    /// Failed uses in the metrics: slash commands, then page buttons.
    fn errored(&self) -> [u64; 2] {
        let text = self.metrics.render(None);
        [
            "two_bot_command_invocations_total{command=\"help\",outcome=\"errored\"} ",
            "two_bot_interaction_outcomes_total{kind=\"component\",command=\"help\",outcome=\"errored\"} ",
        ]
        .map(|series| {
            let count = text.lines().find_map(|line| line.strip_prefix(series));
            count.map_or(0, |count| count.parse().unwrap())
        })
    }

    async fn close(self) {
        self.discord.shutdown().await;
        self.db.close().await.unwrap();
    }
}

fn callback() -> twilight_model::http::interaction::InteractionResponse {
    twilight_model::http::interaction::InteractionResponse {
        kind: twilight_model::http::interaction::InteractionResponseType::DeferredChannelMessageWithSource,
        data: None,
    }
}

/// `/help` from member `id`, as interaction `id`.
fn pages(id: u64) -> Event {
    interaction_event(from_member(
        slash("help", Some(CHANNEL), Vec::new()),
        id,
        Permissions::empty(),
    ))
}

/// `/help command:help`, which the shared command lane answers.
fn detail(id: u64) -> Event {
    let command = option("command", CommandOptionValue::String("help".into()));
    interaction_event(from_member(
        slash("help", Some(CHANNEL), vec![command]),
        id,
        Permissions::empty(),
    ))
}

/// A page button from an older bot version. It gets a private explanation.
fn button(id: u64) -> Event {
    let pressed = stale_unknown_component("h1:stale", ComponentType::Button, Vec::new());
    interaction_event(from_member(pressed, id, Permissions::empty()))
}

#[tokio::test]
async fn each_unanswered_help_is_one_failure_until_the_lease_ends() {
    let bench = Bench::new().await;
    bench.fail_lobby_callback().await;
    let held = bench.lane().await;
    assert!(held.0, "an unconfirmed reply holds the lane");

    for (id, event) in [(1, pages(1)), (2, detail(2)), (3, button(3))] {
        assert!(bench.send(&event), "use {id}");
    }
    bench.until_finished(3).await;
    let mut expected = all(1..4, "failed/help_delivery");
    assert_eq!(bench.finished(), expected);
    assert_eq!(bench.callbacks(), BTreeMap::from([(LOBBY_PRESS, 1)]));
    assert_eq!(bench.lane().await, held, "the lease is untouched");

    bench.end_lease().await;
    for (id, event) in [(11, pages(11)), (12, detail(12)), (13, button(13))] {
        assert!(bench.send(&event), "use {id}");
    }
    bench.until_finished(6).await;
    expected.extend(all(11..14, "ok/none"));
    assert_eq!(bench.finished(), expected);
    let sent = [(11, 1), (12, 1), (13, 1), (LOBBY_PRESS, 1)];
    assert_eq!(bench.callbacks(), BTreeMap::from(sent), "nothing sent late");
    assert_eq!(bench.errored(), [2, 1], "each failure is counted once");
    bench.close().await;
}

fn all(ids: std::ops::Range<u64>, outcome: &str) -> BTreeMap<u64, Vec<String>> {
    ids.map(|id| (id, vec![outcome.to_owned()])).collect()
}

/// Each `/help` waits for the lane, so a burst during the lease fills the limits.
#[tokio::test]
async fn a_help_above_the_limits_is_one_failure_too() {
    let bench = Bench::new().await;
    bench.fail_lobby_callback().await;

    let mut expected = BTreeMap::new();
    let limit = HELP_LIMIT as u64;
    for id in 1..2 * limit + 3 {
        assert!(bench.send(&pages(id)));
    }
    expected.extend(all(1..limit + 1, "failed/help_delivery"));
    expected.extend(all(limit + 1..2 * limit + 1, "failed/help_unavailable"));
    expected.extend(all(2 * limit + 1..2 * limit + 3, "failed/help_dropped"));

    let shared = 101 + DISPATCH_LIMITS[LANE_INTERACTIONS] as u64;
    let busy = shared + DISPATCH_LIMITS[LANE_BUSY] as u64;
    for id in 101..busy + 2 {
        assert_eq!(bench.send(&detail(id)), id < shared, "use {id}");
    }
    expected.extend(all(101..shared, "failed/help_delivery"));
    expected.extend(all(shared..busy, "failed/dispatch_busy"));
    expected.extend(all(busy..busy + 2, "failed/help_dropped"));

    // One is too late on arrival. The other is too late once its task runs.
    let budget = Duration::from_millis(two_bot_discord::executor::RECEIPT_ADMISSION_BUDGET_MS);
    let late = |id, left| bench.send_received(&pages(id), Instant::now() - budget + left);
    bench.until_finished(expected.len()).await;
    let left = Duration::from_millis(50);
    assert!(late(201, Duration::ZERO));
    assert!(late(202, left));
    std::thread::sleep(left);
    expected.extend(all(201..203, "failed/help_dropped"));

    // Discord can send an interaction again while its first copy runs.
    assert!(bench.send(&pages(203)));
    assert!(bench.send(&pages(203)));
    expected.extend(all(203..204, "failed/help_delivery"));

    bench.until_finished(expected.len()).await;
    assert_eq!(bench.finished(), expected);
    assert_eq!(bench.callbacks(), BTreeMap::from([(LOBBY_PRESS, 1)]));
    assert_eq!(bench.errored(), [expected.len() as u64, 0]);
    bench.close().await;
}

/// A second `/help` gets the page while there is room. A second page button does not: the
/// two edits could arrive in the wrong order.
#[tokio::test]
async fn a_members_second_help_gets_the_page_but_a_second_button_does_not() {
    let bench = Bench::new().await;
    assert!(bench.send(&with_id(pages(8), 80)));
    bench.until_finished(1).await;
    let page = bench.discord.requests().pop().expect("the first page");
    let page: serde_json::Value = serde_json::from_slice(&page.body).unwrap();
    let press = |id| with_id(next_page(8, &page["data"]), id);

    bench.fail_lobby_callback().await;
    for id in [71, 72, 73] {
        assert!(bench.send(&with_id(pages(7), id)));
    }
    for id in [81, 82] {
        assert!(bench.send(&press(id)));
    }
    bench.end_lease().await;
    bench.until_finished(6).await;
    let outcomes = [
        (71, "ok/none"),
        (72, "ok/none"),
        (73, "failed/help_dropped"),
        (80, "ok/none"),
        (81, "ok/none"),
        (82, "failed/help_unavailable"),
    ];
    let expected = outcomes.map(|(id, outcome)| (id, vec![outcome.to_owned()]));
    assert_eq!(bench.finished(), BTreeMap::from(expected));
    let sent = [71, 72, 80, 81, 82, LOBBY_PRESS].map(|id| (id, 1));
    assert_eq!(bench.callbacks(), BTreeMap::from(sent));
    bench.close().await;
}

fn with_id(mut event: Event, id: u64) -> Event {
    if let Event::InteractionCreate(interaction) = &mut event {
        interaction.0.id = Id::new(id);
    }
    event
}

/// Member `actor` presses the button for the next page on `page`, their own help message.
fn next_page(actor: u64, page: &serde_json::Value) -> Event {
    let custom_id = page["components"][0]["components"][0]["custom_id"].as_str();
    let mut pressed = stale_unknown_component(
        custom_id.expect("a second page"),
        ComponentType::Button,
        Vec::new(),
    );
    let mut source = message(1, CHANNEL, true, Some(GUILD));
    source.author.id = Id::new(1111);
    source.flags = Some(MessageFlags::EPHEMERAL);
    source.components = serde_json::from_value(page["components"].clone()).unwrap();
    let asked = serde_json::json!({
        "id": "1",
        "type": 2,
        "user": { "id": actor.to_string(), "username": "actor", "discriminator": "0" },
        "authorizing_integration_owners": { "0": GUILD.to_string() },
    });
    source.interaction_metadata = serde_json::from_value(asked).unwrap();
    pressed.message = Some(source);
    interaction_event(from_member(pressed, actor, Permissions::empty()))
}
