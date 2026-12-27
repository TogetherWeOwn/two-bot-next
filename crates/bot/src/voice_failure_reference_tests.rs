#![cfg(test)]
//! What Discord receives when a voice-room interaction fails: the real
//! responder and transport against a loopback Discord.

use super::*;
use axum::{extract::Request, http::StatusCode, Router};
use serde_json::Value;
use twilight_model::gateway::payload::incoming::InteractionCreate;
use two_bot_core::reference::Reference;

const FLOW: u64 = 1_445_123_456_789_012_345;
const COLD: &str = "The voice worker isn't warmed up yet — try again in a moment.";

fn slash(name: &str, options: Vec<CommandDataOption>, admin: bool) -> Interaction {
    let permissions = admin.then_some(Permissions::MANAGE_CHANNELS);
    voice_interaction_as(Some(command_data(name, options)), permissions, MEMBER)
}

#[derive(Clone, Default)]
struct FlowLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for FlowLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn visible_texts(message: &Value) -> Vec<&str> {
    let embeds = message["embeds"].as_array().into_iter().flatten();
    std::iter::once(&message["content"])
        .chain(embeds.map(|embed| &embed["description"]))
        .filter_map(Value::as_str)
        .filter(|text| !text.is_empty())
        .collect()
}

/// Run `interaction` and return the one text Discord was told to show.
async fn member_sees(
    warm: bool,
    broken: impl Fn(&mut Store) + Send + Sync + 'static,
    mut interaction: Interaction,
) -> String {
    let requests = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
    let seen = Arc::clone(&requests);
    let app = Router::new().fallback(move |request: Request| {
        let seen = Arc::clone(&seen);
        async move {
            let target = format!("{} {}", request.method(), request.uri());
            let bytes = axum::body::to_bytes(request.into_body(), 65_536)
                .await
                .expect("fixture body");
            seen.lock().unwrap().push((target, bytes.to_vec()));
            StatusCode::NO_CONTENT
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let trace = Trace::default();
    let runtime = Arc::new(VoiceRuntime::new(
        move || {
            let mut store = Store::new(trace.clone());
            broken(&mut store);
            (store, Http::new(trace.clone()))
        },
        Duration::from_millis(10),
        true,
    ));
    if warm {
        assert!(runtime.publish_snapshot(GUILD, command_snapshot()));
    }
    interaction.id = Id::new(FLOW);
    let callback = format!(
        "POST /api/v10/interactions/{FLOW}/{}/callback",
        interaction.token
    );
    let original = format!(
        "PATCH /api/v10/webhooks/{}/{}/messages/@original",
        interaction.application_id, interaction.token
    );
    tracing_capture::global();
    let log = FlowLog::default();
    let writer = log.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let http = RoomHttp::for_loopback_test(port).expect("loopback transport");
    let sink = VoiceResponder::new(runtime, Arc::new(http));
    sink.handle(
        &Event::InteractionCreate(Box::new(InteractionCreate(interaction))),
        &DefaultInMemoryCache::new(),
    );
    let every_permit = VOICE_RESPONDER_MAX_IN_FLIGHT as u32;
    let _answered = tokio::time::timeout(
        Duration::from_secs(5),
        sink.admission.permits.acquire_many(every_permit),
    )
    .await
    .expect("the interaction was answered");
    server.abort();

    let requests: Vec<(String, Value)> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|(target, bytes)| {
            let body: serde_json::Map<String, Value> =
                serde_json::from_slice(bytes).expect("a JSON object");
            (target.clone(), Value::Object(body))
        })
        .collect();
    let sent: Vec<_> = requests
        .iter()
        .map(|(target, body)| (target.as_str(), body["type"].as_u64()))
        .collect();
    let direct = [(callback.as_str(), Some(4))];
    let deferred = [(callback.as_str(), Some(5)), (original.as_str(), None)];
    assert!(
        sent == direct || sent == deferred,
        "one direct reply, or a deferral and then its edit: {sent:?}"
    );
    let first = &requests[0].1["data"];
    let reply = if sent == direct {
        first
    } else {
        assert!(
            visible_texts(first).is_empty(),
            "text in a deferral: {first}"
        );
        &requests[1].1
    };
    let texts = visible_texts(reply);
    let [text] = texts.as_slice() else {
        panic!("one member-visible text, got {texts:?}");
    };
    let line = format!("-# Ref: {}", Reference::from_snowflake(FLOW));
    let references = text.lines().filter(|shown| *shown == line).count();
    assert_eq!(text.matches("Ref:").count(), references, "{text}");
    let outcome = match references {
        0 => "ok",
        1 => "failed",
        _ => panic!("one reference at most: {text}"),
    };
    let log = String::from_utf8(log.0.lock().unwrap().clone()).expect("UTF-8 log");
    let completed: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("interaction_completed"))
        .collect();
    let [completed] = completed.as_slice() else {
        panic!("one completion, got {completed:?}");
    };
    for field in [
        format!("interaction_id={FLOW} "),
        format!(" outcome=\"{outcome}\""),
    ] {
        assert!(completed.contains(&field), "{field} in {completed}");
    }
    (*text).to_owned()
}

#[tokio::test]
async fn a_failed_voice_interaction_shows_one_reference() {
    let reference = format!("-# Ref: {}", Reference::from_snowflake(FLOW));
    let healthy = |_: &mut Store| {};
    let settings_down = |store: &mut Store| store.access_error = Some(StoreError::Unavailable);
    let config_down = |store: &mut Store| store.config_error = Some(StoreError::Unavailable);
    let read_down = |store: &mut Store| store.creator_for_error = Some(StoreError::Unavailable);
    let save_down = |store: &mut Store| {
        *store.add_creator_error.lock().unwrap() = Some(StoreError::CredentialRefused);
    };
    let edit = || {
        let options = vec![
            channel_option("channel", CREATOR),
            command_option("position", "below"),
        ];
        slash("position", options, true)
    };
    let restore = two_bot_core::voice_custom_id::name_restore_custom_id(500);
    let approve = "two:voice:join-approve:500:1";
    let ballot = "votekick:7000000111222333444:yes";
    let cases = [
        (
            "embed, store down",
            member_sees(true, settings_down, slash("limit", vec![], false)).await,
            "Voice-room settings are unavailable right now. Try again shortly.",
        ),
        (
            "embed, cold worker",
            member_sees(false, healthy, slash("myroom", vec![], false)).await,
            COLD,
        ),
        (
            "deferred button, store down",
            member_sees(true, config_down, component_interaction(&restore, None, MEMBER)).await,
            "Voice settings are unavailable right now. Nothing was changed; try again.",
        ),
        (
            "direct button, cold worker",
            member_sees(false, healthy, component_interaction(approve, None, MEMBER)).await,
            COLD,
        ),
        (
            "join decision, store down",
            member_sees(true, settings_down, component_interaction(approve, None, MEMBER)).await,
            "Voice-room settings are unavailable right now. Try again shortly.",
        ),
        (
            "ballot, store down",
            member_sees(true, settings_down, component_interaction(ballot, None, MEMBER)).await,
            "Voice-room settings are unavailable right now. Try again shortly.",
        ),
        (
            "admin read, store down",
            member_sees(true, read_down, edit()).await,
            "Could not read the creator channel (the store is unavailable). Try again.",
        ),
        (
            "admin save, credential refused",
            member_sees(true, save_down, edit()).await,
            "Voice rooms are paused: the database refused the bot credential. Tell an admin to fix it, then restart the bot.",
        ),
    ];
    for (case, text, copy) in cases {
        assert_eq!(text, format!("{copy}\n{reference}"), "{case}");
    }
}

#[tokio::test]
async fn an_answered_or_refused_voice_interaction_shows_no_reference() {
    let healthy = |_: &mut Store| {};
    let pong = member_sees(true, healthy, slash("ping", vec![], false)).await;
    assert!(
        pong.starts_with("Pong!") && !pong.contains("Ref:"),
        "{pong}"
    );
    let refused = member_sees(true, healthy, slash("position", vec![], false)).await;
    assert_eq!(refused, "You need Manage Channels to use /position.");
    for (control, copy) in [
        (
            "two:voice:join-approve:500:1",
            "That room no longer exists.",
        ),
        (
            "votekick:7000000111222333444:yes",
            "That vote has already ended.",
        ),
    ] {
        let refused =
            member_sees(true, healthy, component_interaction(control, None, MEMBER)).await;
        assert_eq!(refused, copy, "{control}");
    }
}

/// The `(outcome, error class)` of every flow that finished in `capture`.
pub(in crate::voice_rooms) fn completions(
    capture: &tracing_capture::Capture,
) -> Vec<(String, String)> {
    let text = capture.text();
    let field = |line: &str, name: &str| {
        let value = line.split(&format!(" {name}=\"")).nth(1);
        let value = value.and_then(|rest| rest.split('"').next());
        value.unwrap_or_default().to_owned()
    };
    text.lines()
        .filter(|line| line.contains("interaction_completed"))
        .map(|line| (field(line, "outcome"), field(line, "error_class")))
        .collect()
}

/// Capture this thread's log lines until the guard drops.
pub(in crate::voice_rooms) fn capture_flows(
) -> (tracing_capture::Capture, tracing::subscriber::DefaultGuard) {
    tracing_capture::global();
    let capture = tracing_capture::Capture::default();
    let guard = tracing::subscriber::set_default(capture.clone());
    (capture, guard)
}

/// Send `interaction` with the given delivery errors. Returns what the bot
/// tried to deliver, in order, and how the flow finished.
async fn delivers(
    interaction: Interaction,
    broken: impl Fn(&mut Store) + Send + Sync + 'static,
    defer_error: Option<RoomHttpError>,
    reply_error: Option<RoomHttpError>,
) -> (Vec<String>, Vec<(String, String)>) {
    let trace = Trace::default();
    let store_trace = trace.clone();
    let runtime = Arc::new(VoiceRuntime::new(
        move || {
            let mut store = Store::new(store_trace.clone());
            broken(&mut store);
            (store, Http::new(store_trace.clone()))
        },
        Duration::from_millis(10),
        true,
    ));
    assert!(runtime.publish_snapshot(GUILD, command_snapshot()));
    let mut replies = Replies::new(trace.clone());
    replies.defer_error = defer_error;
    replies.complete_error = reply_error;
    let sink = VoiceResponder::new(runtime, Arc::new(replies));
    let (capture, _guard) = capture_flows();
    sink.handle(
        &Event::InteractionCreate(Box::new(InteractionCreate(interaction))),
        &DefaultInMemoryCache::new(),
    );
    let every_permit = VOICE_RESPONDER_MAX_IN_FLIGHT as u32;
    let _answered = tokio::time::timeout(
        Duration::from_secs(5),
        sink.admission.permits.acquire_many(every_permit),
    )
    .await
    .expect("the interaction finished");
    let mut calls = trace.lock().unwrap().clone();
    calls.retain(|call| ["defer", "complete", "respond"].contains(&call.as_str()));
    (calls, completions(&capture))
}

fn finished(outcome: &str, error_class: &str) -> Vec<(String, String)> {
    vec![(outcome.to_owned(), error_class.to_owned())]
}

#[tokio::test]
async fn an_undelivered_voice_reply_finishes_failed_and_is_not_retried() {
    let healthy = |_: &mut Store| {};
    let settings_down = |store: &mut Store| store.access_error = Some(StoreError::Unavailable);
    let lost = Some(RoomHttpError::UnknownOutcome);
    let failed = finished("failed", "voice_delivery");

    let (calls, flows) = delivers(create_interaction(), healthy, lost, None).await;
    assert_eq!((calls, flows), (vec!["defer".to_owned()], failed.clone()));

    let ballot = "votekick:7000000111222333444:yes";
    let modal = two_bot_core::voice_custom_id::name_custom_custom_id(500);
    for (case, interaction, sent) in [
        (
            "completion",
            create_interaction(),
            vec!["defer", "complete"],
        ),
        (
            "ballot",
            component_interaction(ballot, None, MEMBER),
            vec!["respond"],
        ),
        (
            "join decision",
            component_interaction("two:voice:join-approve:500:1", None, MEMBER),
            vec!["respond"],
        ),
        (
            "name modal",
            component_interaction(&modal, None, MEMBER),
            vec!["respond"],
        ),
    ] {
        let (calls, flows) = delivers(interaction.clone(), healthy, None, lost).await;
        assert_eq!(
            (calls, flows),
            (
                sent.iter().map(ToString::to_string).collect(),
                failed.clone()
            ),
            "{case}"
        );
        let (calls, flows) = delivers(interaction, healthy, None, None).await;
        assert_eq!(
            (calls, flows),
            (
                sent.iter().map(ToString::to_string).collect(),
                finished("ok", "")
            ),
            "{case}, delivered"
        );
    }

    let limit = slash("limit", vec![], false);
    let (calls, flows) = delivers(limit, settings_down, None, lost).await;
    assert_eq!(calls, ["defer", "complete"]);
    assert_eq!(
        flows,
        finished("failed", "voice_store"),
        "the first failure stays"
    );
}

#[tokio::test]
async fn an_undelivered_kick_vote_finishes_failed_and_is_not_retried() {
    for (reply_error, expected) in [
        (
            Some(RoomHttpError::UnknownOutcome),
            finished("failed", "voice_delivery"),
        ),
        (None, finished("ok", "")),
    ] {
        let trace = Trace::default();
        let members = [KICK_VOTER, KICK_TARGET].map(|member| voice_member_in(member, KICK_ROOM));
        let runtime = kick_room_runtime(&trace, true, members.to_vec());
        let mut replies = Replies::new(trace.clone());
        replies.complete_error = reply_error;
        let interaction = kick_sink_interaction(KICK_TARGET, KICK_VOTER);
        let (capture, _guard) = capture_flows();
        let vote = VoiceResponder::start_kick_vote(&runtime, &replies, &interaction);
        assert!(two_bot_discord::flow::in_interaction_flow(&interaction, vote).await);
        assert_eq!(replies.completed.lock().unwrap().len(), 1);
        assert_eq!(completions(&capture), expected);
    }
}
