//! Acceptance tests: member-requested renames pass the same name filter as
//! every other naming path.
//!
//! The fixture blocked term is the invented word `blorp`; no real word list,
//! database, or Discord call is involved. Every hostile case drives the real
//! dispatch path (`RenameRoom`, `SetCustomName`, and the runtime modal
//! submit) and must end with a `name_blocked` refusal and zero Discord
//! rename calls. Hostile `RenameRoom` and `SetCustomName` dispatches must
//! also strictly increase `two_bot_voice_names_total{outcome="name_blocked"}`;
//! a log line alone does not satisfy those two paths. Allowed controls must
//! keep the exact pre-existing coalescer/reply behaviour.

use super::*;

/// Blocked-term evasions the core filter is documented to see through:
/// the plain token, mixed case, and separator confusion (inner spaces,
/// zero-width gaps, full-width forms, trailing punctuation), plus an
/// invite link.
const HOSTILE_NAMES: &[&str] = &[
    "blorp den",
    "BlOrP den",
    "b l o r p den",
    "b\u{200B}l\u{200C}orp den",
    "\u{FF22}\u{FF2C}\u{FF2F}\u{FF32}\u{FF30} den",
    "blorp! den",
    "join discord.gg/abc123",
];

fn voice_names_outcome(outcome: &str) -> u64 {
    global_series(&format!(
        "two_bot_voice_names_total{{outcome=\"{outcome}\"}}"
    ))
}

/// A refused rename must be observable under the stable `name_blocked`
/// audit label: in the tracing output emitted while dispatching, in the
/// worker failure list, or as a voice-names metric outcome (`name_blocked`
/// or the pre-existing template `blocked` outcome). Counters are
/// process-global, so metric checks are lower bounds.
fn name_blocked_recorded(
    worker: &GuildRoomWorker<Store, Http>,
    log_text: &str,
    blocked_before: u64,
    named_before: u64,
) -> bool {
    log_text.contains("name_blocked")
        || worker
            .failures()
            .iter()
            .any(|failure| failure_line(failure).contains("name_blocked"))
        || voice_names_outcome("blocked") > blocked_before
        || voice_names_outcome("name_blocked") > named_before
}

async fn rename_worker() -> (GuildRoomWorker<Store, Http>, Trace) {
    let (live, store, http, trace) = fixture();
    slow_rename_room(&live, &store);
    let worker = GuildRoomWorker::load(live, store, http)
        .await
        .unwrap()
        .with_name_policy(Arc::new(fixture_policy(&["blorp"])));
    (worker, trace)
}

#[tokio::test]
async fn rename_room_dispatch_refuses_hostile_names_with_zero_discord_calls() {
    for hostile in HOSTILE_NAMES {
        let (mut worker, trace) = rename_worker().await;
        worker.desired_names.insert(700, (*hostile).to_owned());
        worker.queue.enqueue(
            GUILD,
            RoomAction::RenameRoom {
                channel_id: 700,
                name: (*hostile).to_owned(),
            },
        );
        let blocked_before = voice_names_outcome("blocked");
        let named_before = voice_names_outcome("name_blocked");
        let global = super::tracing_capture::global();
        let log_before = global.text().len();
        dispatch(&mut worker, 0).await;
        let log_text = global.text()[log_before..].to_owned();
        assert!(
            renames_sent(&trace).is_empty(),
            "{hostile:?}: a blocked rename must send no Discord rename, trace: {:?}",
            trace.lock().unwrap()
        );
        assert!(
            name_blocked_recorded(&worker, &log_text, blocked_before, named_before),
            "{hostile:?}: refusal must be recorded as name_blocked"
        );
        let named_after = voice_names_outcome("name_blocked");
        assert!(
            named_after > named_before,
            "{hostile:?}: refusal must increment two_bot_voice_names_total outcome=name_blocked, before {named_before}, after {named_after}"
        );
    }
}

async fn custom_name_worker() -> (GuildRoomWorker<Store, Http>, Trace) {
    let (live, store, http, trace) = owned_room();
    let worker = GuildRoomWorker::load(live, store, http)
        .await
        .unwrap()
        .with_name_policy(Arc::new(fixture_policy(&["blorp"])));
    (worker, trace)
}

async fn drain_custom(worker: &mut GuildRoomWorker<Store, Http>) {
    for step in 0..8 {
        worker.dispatch_one(step * 1_000_000).await;
    }
}

#[tokio::test]
async fn set_custom_name_dispatch_refuses_hostile_names_with_zero_discord_calls() {
    for hostile in HOSTILE_NAMES {
        let (mut worker, trace) = custom_name_worker().await;
        // Mirror `commit_name`: the override is recorded in the worker
        // before its persistence action is queued. Without this the
        // dispatch guard treats the action as superseded and no-ops.
        worker.custom_names.insert(500, (*hostile).to_owned());
        worker.queue.enqueue(
            GUILD,
            RoomAction::SetCustomName {
                channel_id: 500,
                custom_name: Some((*hostile).to_owned()),
            },
        );
        let blocked_before = voice_names_outcome("blocked");
        let named_before = voice_names_outcome("name_blocked");
        let global = super::tracing_capture::global();
        let log_before = global.text().len();
        drain_custom(&mut worker).await;
        let log_text = global.text()[log_before..].to_owned();
        assert!(
            renames_sent(&trace).is_empty(),
            "{hostile:?}: a blocked custom name must send no Discord rename, trace: {:?}",
            trace.lock().unwrap()
        );
        assert!(
            !worker
                .store
                .custom_names
                .lock()
                .unwrap()
                .values()
                .any(|saved| saved == hostile),
            "{hostile:?}: a blocked custom name must not be persisted"
        );
        assert!(
            name_blocked_recorded(&worker, &log_text, blocked_before, named_before),
            "{hostile:?}: refusal must be recorded as name_blocked"
        );
        let named_after = voice_names_outcome("name_blocked");
        assert!(
            named_after > named_before,
            "{hostile:?}: refusal must increment two_bot_voice_names_total outcome=name_blocked, before {named_before}, after {named_after}"
        );
    }
}

// --- runtime: the member-facing modal submit --------------------------------
