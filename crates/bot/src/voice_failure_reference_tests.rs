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

/// Run `interaction` and return the one text Discord was told to show.
async fn member_sees(
    warm: bool,
    broken: impl Fn(&mut Store) + Send + Sync + 'static,
    mut interaction: Interaction,
) -> String {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&bodies);
    let app = Router::new().fallback(move |request: Request| {
        let seen = Arc::clone(&seen);
        async move {
            let bytes = axum::body::to_bytes(request.into_body(), 65_536)
                .await
                .expect("fixture body");
            let body = serde_json::from_slice(&bytes).expect("JSON body");
            seen.lock().unwrap().push(body);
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

    let bodies = bodies.lock().unwrap();
    let texts: Vec<String> = bodies
        .iter()
        .map(|body| body.get("data").unwrap_or(body))
        .flat_map(|data| [&data["content"], &data["embeds"][0]["description"]])
        .filter_map(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    let [text] = texts.as_slice() else {
        panic!("one member-visible text, got {texts:?}");
    };
    text.clone()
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
}
