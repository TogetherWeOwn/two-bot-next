#![cfg(test)]
//! What each press gets while every voice responder permit is held: the real
//! responder and transport against a loopback Discord that answers on demand.

use super::*;
use axum::{extract::Request, http::StatusCode, Router};
use serde_json::Value;
use std::collections::BTreeMap;
use tokio::sync::watch;
use twilight_model::gateway::payload::incoming::InteractionCreate;
use two_bot_core::reference::Reference;

/// Presses the responder admits, then the busy replies it may have in flight.
const HELD: u64 = 16;
const BUSY: u64 = 8;
const BUSY_TEXT: &str = "The bot is busy right now. Try again in a few seconds.";

/// The callbacks a loopback Discord received, by interaction ID.
#[derive(Default)]
struct Received(Mutex<BTreeMap<u64, Vec<Value>>>);

impl Received {
    fn of(&self, id: u64) -> Vec<Value> {
        let callbacks = self.0.lock().unwrap();
        callbacks.get(&id).cloned().unwrap_or_default()
    }

    fn count(&self) -> usize {
        self.0.lock().unwrap().values().map(Vec::len).sum()
    }
}

/// JSON log lines written while the guard lives.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        tracing_capture::global();
        let lines = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_writer(move || lines.clone())
                .finish(),
        )
    }

    /// Every `interaction_completed` line: interaction ID, outcome, class.
    fn completions(&self) -> Vec<(u64, String, String)> {
        let bytes = self.0.lock().unwrap().clone();
        let text = String::from_utf8(bytes).expect("UTF-8 log");
        let string = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        text.lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON log line"))
            .filter(|line| line["fields"]["msg"] == "interaction_completed")
            .map(|line| {
                let id = string(&line["span"]["interaction_id"]);
                let fields = &line["fields"];
                (
                    id.parse().expect("interaction ID"),
                    string(&fields["outcome"]),
                    string(&fields["error_class"]),
                )
            })
            .collect()
    }
}

struct Bench {
    sink: VoiceResponder<Store, Http, RoomHttp>,
    received: Arc<Received>,
    /// Callbacks for IDs below this wait for their answer.
    held_below: watch::Sender<u64>,
    trace: Trace,
    lines: Lines,
    _guard: tracing::subscriber::DefaultGuard,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Bench {
    async fn new(held_below: u64) -> Self {
        let lines = Lines::default();
        let guard = lines.capture();
        let received = Arc::new(Received::default());
        let held_below = watch::Sender::new(held_below);
        let (seen, gate) = (Arc::clone(&received), held_below.clone());
        let app = Router::new().fallback(move |request: Request| {
            let (seen, mut gate) = (Arc::clone(&seen), gate.subscribe());
            async move {
                let (parts, body) = request.into_parts();
                let path: Vec<_> = parts.uri.path().split('/').collect();
                if let ["", "api", "v10", "interactions", id, _, "callback"] = path[..] {
                    let id: u64 = id.parse().expect("interaction ID");
                    let bytes = axum::body::to_bytes(body, 65_536).await.expect("body");
                    let body = serde_json::from_slice(&bytes).expect("JSON body");
                    seen.0.lock().unwrap().entry(id).or_default().push(body);
                    let _ = gate.wait_for(|below| id >= *below).await;
                }
                StatusCode::NO_CONTENT
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let trace = Trace::default();
        let runtime = Arc::new(test_runtime(trace.clone()));
        assert!(runtime.publish_snapshot(GUILD, command_snapshot()));
        let http = RoomHttp::for_loopback_test(port).expect("loopback transport");
        Self {
            sink: VoiceResponder::new(runtime, Arc::new(http)),
            received,
            held_below,
            trace,
            lines,
            _guard: guard,
            server,
        }
    }

    fn press(&self, id: u64, mut interaction: Interaction) {
        interaction.id = Id::new(id);
        self.sink.handle(
            &Event::InteractionCreate(Box::new(InteractionCreate(interaction))),
            &DefaultInMemoryCache::new(),
        );
    }

    fn rooms_created(&self) -> usize {
        let trace = self.trace.lock().unwrap();
        trace.iter().filter(|entry| *entry == "create").count()
    }

    async fn until(&self, what: &str, ready: impl Fn(&Self) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !ready(self) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{what}: {} callbacks, finished {:?}",
                self.received.count(),
                self.lines.completions()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Hold every responder permit with one room creation each.
    async fn saturate(&self) {
        for id in 1..=HELD {
            self.press(id, create_as(id));
        }
        self.until("every permit is held", |bench| {
            bench.received.count() == HELD as usize
        })
        .await;
        assert_eq!(self.sink.admission.permits.available_permits(), 0);
    }
}

fn create_as(id: u64) -> Interaction {
    let options = vec![command_option("name", "lobby")];
    let command = command_data("create", options);
    voice_interaction_as(
        Some(command),
        Some(Permissions::MANAGE_CHANNELS),
        20_000 + id,
    )
}

/// One of each kind of voice control, by turns.
fn control(id: u64) -> Interaction {
    let button = |custom_id: &str| component_interaction(custom_id, None, MEMBER);
    match id % 5 {
        0 => create_as(id),
        1 => button(&two_bot_core::voice_custom_id::name_restore_custom_id(500)),
        2 => button(&two_bot_core::voice_custom_id::name_custom_custom_id(500)),
        3 => button("two:voice:join-approve:500:1"),
        _ => button("votekick:7000000111222333444:yes"),
    }
}

#[tokio::test]
async fn a_press_above_the_limit_gets_one_timely_busy_reply_and_one_failed_line() {
    let bench = Bench::new(HELD + 1).await;
    bench.saturate().await;

    let extra = HELD + 1..=HELD + BUSY;
    for id in extra.clone() {
        bench.press(id, control(id));
    }
    // The held presses are still waiting, so no reply here waited for a permit.
    bench
        .until("every extra press finished", |bench| {
            bench.lines.completions().len() >= BUSY as usize
        })
        .await;
    assert_eq!(bench.sink.admission.permits.available_permits(), 0);
    for id in extra.clone() {
        let callbacks = bench.received.of(id);
        let [callback] = callbacks.as_slice() else {
            panic!("press {id}: one callback, got {callbacks:?}");
        };
        assert_eq!(callback["type"], 4, "press {id}");
        assert_eq!(callback["data"]["flags"], 64, "press {id} is ephemeral");
        let reference = Reference::from_snowflake(id);
        assert_eq!(
            callback["data"]["content"],
            format!("{BUSY_TEXT}\n-# Ref: {reference}"),
            "press {id}"
        );
    }

    bench.held_below.send_replace(0);
    let after = HELD + BUSY + 1;
    bench
        .until("the held presses finished", |bench| {
            bench.lines.completions().len() >= (HELD + BUSY) as usize
        })
        .await;
    bench.press(after, create_as(after));
    bench
        .until("a later press finished", |bench| {
            bench.lines.completions().len() > (HELD + BUSY) as usize
        })
        .await;

    let mut finished = bench.lines.completions();
    finished.sort();
    let expected: Vec<_> = (1..=after)
        .map(|id| {
            let (outcome, class) = if extra.contains(&id) {
                ("failed", "voice_busy")
            } else {
                ("ok", "")
            };
            (id, outcome.to_owned(), class.to_owned())
        })
        .collect();
    assert_eq!(finished, expected, "one line per press");
    assert_eq!(bench.received.count(), after as usize, "one callback each");
    assert_eq!(bench.rooms_created(), HELD as usize + 1);
}

#[tokio::test]
async fn a_press_above_both_limits_is_recorded_once_and_never_answered_late() {
    let bench = Bench::new(u64::MAX).await;
    bench.saturate().await;
    let answered = HELD + BUSY;
    for id in HELD + 1..=answered {
        bench.press(id, control(id));
    }
    bench
        .until("every busy reply is held", |bench| {
            bench.received.count() == answered as usize
        })
        .await;

    let silent = answered + 1..=answered + 40;
    for id in silent.clone() {
        bench.press(id, control(id));
    }
    let failed = |id, class: &str| (id, "failed".to_owned(), class.to_owned());
    let dropped: Vec<_> = silent
        .clone()
        .map(|id| failed(id, "voice_dropped"))
        .collect();
    assert_eq!(bench.lines.completions(), dropped, "recorded at once");

    bench.held_below.send_replace(0);
    let total = *silent.end() as usize;
    bench
        .until("the held replies finished", |bench| {
            bench.lines.completions().len() >= total
        })
        .await;
    // Both limits are free again: the next burst is admitted and answered.
    let next = *silent.end() + 1;
    bench.press(next, create_as(next));
    bench
        .until("a later press finished", |bench| {
            bench.lines.completions().len() > total
        })
        .await;
    let mut finished = bench.lines.completions();
    finished.sort();
    let busy = (HELD + 1..=answered).map(|id| failed(id, "voice_busy"));
    assert_eq!(
        finished[HELD as usize..total],
        busy.chain(dropped).collect::<Vec<_>>()
    );
    assert_eq!(finished[total], (next, "ok".to_owned(), String::new()));
    for id in silent {
        assert_eq!(bench.received.of(id), [] as [Value; 0], "press {id}");
    }
    assert_eq!(bench.received.count(), answered as usize + 1);
    assert_eq!(bench.rooms_created(), HELD as usize + 1);
}

#[tokio::test]
async fn a_busy_reply_first_run_after_the_start_limit_is_not_sent() {
    let bench = Bench::new(HELD + 1).await;
    bench.saturate().await;
    let extra = HELD + 1..=HELD + BUSY;
    for id in extra.clone() {
        bench.press(id, control(id));
    }
    // The test runtime has one thread, so no spawned reply runs meanwhile.
    std::thread::sleep(REPLY_START_LIMIT + Duration::from_millis(50));
    bench
        .until("every extra press finished", |bench| {
            bench.lines.completions().len() >= (HELD + BUSY) as usize
        })
        .await;
    let mut finished = bench.lines.completions();
    finished.sort();
    // The stall also outlasted the held callbacks. Only the extra presses matter here.
    finished.retain(|(id, ..)| extra.contains(id));
    let unsent: Vec<_> = extra
        .map(|id| (id, "failed".to_owned(), "voice_unsent".to_owned()))
        .collect();
    assert_eq!(finished, unsent);
    assert_eq!(bench.received.count(), HELD as usize, "no late callback");
}
