// Acceptance: voice authority warming-up reply for cold guild-role facts.
//
// When required guild-role facts have not loaded, a protected voice
// interaction must reply that the bot is warming up and ask for a retry,
// fail closed, and produce no command side effects. It must not report a
// permanent permission denial for that transient condition. Once facts are
// available, authorized interactions keep existing behavior and genuinely
// denied interactions keep permanent denials. Channel-scoped
// `member.permissions` must never authorize guild-wide actions, missing-
// member/malformed handling stays separate from a known cold state, and
// existing owner/timeout protections stay unchanged.
//
// Inventory of guild-authority seams covered or guarded:
// - dispatch gate: `handle_voice_interaction_full` builds `access_member`
//   from `guild_permissions` and runs `command_gate` before dispatch;
// - `/create`, `/textchannels`, `/position`, `/group`,
//   `/inheritpermissions`, `/defaultlimit`, `/alwaysprivate` check
//   `may_create` (Manage Channels);
// - `/access` and `/logging` check `member.is_admin` (same Manage Channels
//   helper);
// - `/export`, `/import` (upload + Confirm/Cancel) check
//   `may_manage_server` (Manage Guild).
// Representative protected commands below plus the cold-to-ready transition
// exercise the shared `guild_permissions: None` collapse point. Synthetic
// fixtures only; no Discord, database, or REST calls.

use super::*;

fn is_warming_up(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let warming = lower.contains("warm");
    let retry = lower.contains("try again") || lower.contains("retry") || lower.contains("moment");
    let permanent = text.contains("You need Manage Channels")
        || text.contains("You need Manage Server")
        || text.contains("You do not have a role")
        || text.contains("You need the server");
    warming && retry && !permanent
}

fn assert_warming_up(text: &str, what: &str) {
    assert!(
        is_warming_up(text),
        "{what}: expected warming-up + retry reply, got: {text:?}"
    );
}

fn assert_permanent_denial(text: &str, what: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        !lower.contains("warm"),
        "{what}: permanent denial must not claim warming up, got: {text:?}"
    );
    assert!(
        text.contains("You need Manage Channels") || text.contains("You need Manage Server"),
        "{what}: expected permanent denial, got: {text:?}"
    );
}

/// Raw dispatch seam without auto-warming. `handle_capture` publishes a
/// snapshot when no actor exists; cold fixtures here deliberately skip it so
/// `guild_permissions` stays `None`.
async fn cold_handle<S, H>(
    runtime: &VoiceRuntime<S, H>,
    interaction: &Interaction,
) -> (bool, Option<InteractionResponse>)
where
    S: RoomPersistence + Send + 'static,
    H: RoomWrites + Send + 'static,
{
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None::<InteractionResponse>));
    let writer = seen.clone();
    let owned = handle_voice_interaction(runtime, interaction, |response| {
        *writer.lock().unwrap() = Some(response);
        async {}
    })
    .await;
    let response = seen.lock().unwrap().clone();
    (owned, response)
}

#[tokio::test]
async fn cold_create_replies_warming_up_and_creates_nothing() {
    let trace = Trace::default();
    let runtime = test_runtime(trace.clone());
    let interaction = voice_interaction(
        Some(command_data(
            "create",
            vec![command_option("name", "lobby")],
        )),
        Some(Permissions::MANAGE_CHANNELS),
        true,
    );
    let (owned, response) = cold_handle(&runtime, &interaction).await;
    assert!(
        owned,
        "cold /create must be answered, not left to another sink"
    );
    let text = response_text(&response.expect("cold /create must reply"));
    assert_warming_up(&text, "cold /create");
    assert!(
        trace.lock().unwrap().is_empty(),
        "cold /create must not create or persist, trace: {:?}",
        trace.lock().unwrap()
    );
}

#[tokio::test]
async fn cold_administrator_claim_still_warming_up() {
    let trace = Trace::default();
    let runtime = test_runtime(trace.clone());
    let interaction = voice_interaction(
        Some(command_data(
            "create",
            vec![command_option("name", "lobby")],
        )),
        Some(Permissions::ADMINISTRATOR),
        true,
    );
    let (owned, response) = cold_handle(&runtime, &interaction).await;
    assert!(owned);
    let text = response_text(&response.expect("cold admin-claim /create must reply"));
    assert_warming_up(&text, "cold admin-claim /create");
    assert!(
        trace.lock().unwrap().is_empty(),
        "cold admin-claim must fail closed, trace: {:?}",
        trace.lock().unwrap()
    );
}

#[tokio::test]
async fn cold_to_ready_create_transition_succeeds_after_snapshot() {
    let trace = Trace::default();
    let runtime = test_runtime(trace.clone());
    let interaction = voice_interaction(
        Some(command_data(
            "create",
            vec![command_option("name", "lobby")],
        )),
        Some(Permissions::MANAGE_CHANNELS),
        true,
    );
    let (owned_cold, cold_response) = cold_handle(&runtime, &interaction).await;
    assert!(owned_cold);
    let cold_text = response_text(&cold_response.expect("cold must reply first"));
    assert_warming_up(&cold_text, "cold phase");
    assert!(
        trace.lock().unwrap().is_empty(),
        "cold phase must not create, trace: {:?}",
        trace.lock().unwrap()
    );

    assert!(runtime.publish_snapshot(GUILD, command_snapshot()));
    let (owned_ready, ready_response) = cold_handle(&runtime, &interaction).await;
    assert!(owned_ready);
    let ready_text = response_text(&ready_response.expect("ready must reply"));
    assert!(
        ready_text.contains("Created <#500>"),
        "ready authorized /create must succeed, got: {ready_text:?}"
    );
    assert!(
        !ready_text.to_ascii_lowercase().contains("warm"),
        "ready authorized /create must not claim warming up: {ready_text:?}"
    );
}

#[tokio::test]
async fn ready_denied_create_retains_permanent_denial() {
    let trace = Trace::default();
    let runtime = test_runtime(trace.clone());
    assert!(runtime.publish_snapshot(GUILD, command_snapshot()));
    let interaction = voice_interaction(
        Some(command_data(
            "create",
            vec![command_option("name", "lobby")],
        )),
        None,
        true,
    );
    let (owned, response) = cold_handle(&runtime, &interaction).await;
    assert!(owned);
    let text = response_text(&response.expect("ready denied must reply"));
    assert_permanent_denial(&text, "ready denied /create");
    assert!(
        trace.lock().unwrap().is_empty(),
        "denied /create must not create, trace: {:?}",
        trace.lock().unwrap()
    );
}

#[tokio::test]
async fn missing_guild_stays_unowned_and_separate_from_cold() {
    let trace = Trace::default();
    let runtime = test_runtime(trace.clone());
    let interaction = voice_interaction(
        Some(command_data(
            "create",
            vec![command_option("name", "lobby")],
        )),
        Some(Permissions::MANAGE_CHANNELS),
        false,
    );
    let (owned, response) = cold_handle(&runtime, &interaction).await;
    assert!(!owned, "missing guild must stay unowned for other sinks");
    assert!(response.is_none(), "missing guild must not reply");
    assert!(trace.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ready_owner_and_timeout_protections_unchanged() {
    use twilight_model::util::Timestamp;

    // Warm guild owner still resolves to all permissions.
    let trace = Trace::default();
    let runtime = test_runtime(trace);
    assert!(runtime.publish_snapshot(GUILD, command_snapshot()));
    let owner = voice_interaction_as(
        Some(command_data(
            "create",
            vec![command_option("name", "lobby")],
        )),
        None,
        998,
    );
    let (owned, response) = cold_handle(&runtime, &owner).await;
    assert!(owned);
    let text = response_text(&response.expect("owner must reply"));
    assert!(
        text.contains("Created <#500>"),
        "warm owner /create must succeed, got: {text:?}"
    );

    // Warm timed-out member keeps only readable bits, so the permanent
    // Manage Channels denial remains (not warming up).
    let trace2 = Trace::default();
    let runtime2 = test_runtime(trace2.clone());
    assert!(runtime2.publish_snapshot(GUILD, command_snapshot()));
    let mut timed_out = voice_interaction(
        Some(command_data(
            "create",
            vec![command_option("name", "lobby")],
        )),
        Some(Permissions::MANAGE_CHANNELS),
        true,
    );
    let until = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000
        + 28 * 24 * 60 * 60 * 1_000_000;
    timed_out
        .member
        .as_mut()
        .unwrap()
        .communication_disabled_until =
        Some(Timestamp::from_micros(i64::try_from(until).unwrap()).unwrap());
    let (owned2, response2) = cold_handle(&runtime2, &timed_out).await;
    assert!(owned2);
    let text2 = response_text(&response2.expect("timed-out must reply"));
    assert_permanent_denial(&text2, "warm timed-out /create");
    assert!(
        trace2.lock().unwrap().is_empty(),
        "timed-out /create must not create, trace: {:?}",
        trace2.lock().unwrap()
    );
}

#[tokio::test]
async fn cold_import_confirm_replies_warming_up_and_retains_preview() {
    let trace = Trace::default();
    let runtime = test_runtime(trace.clone());
    let hash = "0123456789abcdef";
    runtime.remember_pending_import(GUILD, super::UPLOADER, hash, super::full_config());
    let custom_id = two_bot_core::voice_custom_id::import_confirm_custom_id(super::UPLOADER, hash);
    let interaction = super::component_interaction(&custom_id, super::manager(), super::UPLOADER);
    let (owned, response) = cold_handle(&runtime, &interaction).await;
    assert!(owned, "cold Import Confirm must be answered");
    let response = response.expect("cold Import Confirm must reply");
    assert_eq!(
        response.data.as_ref().and_then(|data| data.flags),
        Some(twilight_model::channel::message::MessageFlags::EPHEMERAL),
        "cold Import Confirm must reply privately"
    );
    let text = response_text(&response);
    assert_eq!(
        text,
        super::super::WARMING_UP_REPLY,
        "cold Import Confirm must send the shared warming-up reply"
    );
    assert_warming_up(&text, "cold Import Confirm");
    assert!(
        trace.lock().unwrap().is_empty(),
        "cold Import Confirm must not write, trace: {:?}",
        trace.lock().unwrap()
    );
    assert!(
        runtime
            .pending_imports
            .lock()
            .expect("voice runtime lock")
            .contains_key(&(GUILD, super::UPLOADER, hash.to_owned())),
        "cold Import Confirm must retain the preview for retry"
    );
}
