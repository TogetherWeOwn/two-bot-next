#![cfg(test)]

use super::*;
use two_bot_core::voice_vote_kick::VOTE_KICK_TTL_MS;

const ROOM: u64 = 500;
const VOTE: u64 = 7_000;
const TARGET: u64 = 303;
const MESSAGE: MessageRef = MessageRef {
    channel_id: 900,
    message_id: 901,
};

type Worker = GuildRoomWorker<Store, Http>;

#[tokio::test]
async fn ballot_delivery_binding_reports_unavailable_or_closed_actor() {
    let runtime = test_runtime(Trace::default());
    assert!(!runtime.kick_message(GUILD, VOTE, MESSAGE));
    let (tx, mut rx) = mpsc::unbounded_channel();
    runtime.actors.lock().unwrap().insert(
        GUILD,
        GuildActor {
            live: LiveGuild::new(GUILD),
            tx,
            backpressure: ActorInboxBackpressure::default(),
        },
    );
    assert!(runtime.kick_message(GUILD, VOTE, MESSAGE));
    assert!(
        matches!(rx.recv().await, Some(ActorCommand::KickMessage { vote_id: VOTE, message }) if message == MESSAGE)
    );
    drop(rx);
    assert!(!runtime.kick_message(GUILD, VOTE, MESSAGE));
}

/// Hold a real actor's receiver without draining it so gate occupancy is
/// synchronous and independent of scheduler timing.
fn held_ballot_actor() -> (
    VoiceRuntime<Store, Http>,
    GuildActor,
    mpsc::UnboundedReceiver<ActorCommand>,
) {
    let runtime = test_runtime(Trace::default());
    let (tx, rx) = mpsc::unbounded_channel();
    runtime.actors.lock().unwrap().insert(
        GUILD,
        GuildActor {
            live: LiveGuild::new(GUILD),
            tx,
            backpressure: ActorInboxBackpressure::default(),
        },
    );
    let actor = runtime.ensure_actor(GUILD).expect("registered actor");
    (runtime, actor, rx)
}

#[tokio::test]
async fn ballot_delivery_under_cap_reaches_worker_without_a_reply_or_callback_token() {
    let (runtime, actor, mut rx) = held_ballot_actor();
    assert!(runtime.kick_message(GUILD, VOTE, MESSAGE));
    assert_eq!(actor.inbox_depth(), 1);
    assert_eq!(actor.inbox_overflow_dropped(), 0);
    let command = rx.recv().await.expect("accepted binding");
    // Exhaustive fields: this state message retains only the public reference,
    // not an interaction, callback token or reply sender.
    let ActorCommand::KickMessage { vote_id, message } = command else {
        panic!("accepted binding must reach the actor as KickMessage")
    };
    assert_eq!(vote_id, VOTE);
    assert_eq!(message, MESSAGE);
    let command = ActorCommand::KickMessage { vote_id, message };
    actor.backpressure.release_for(&command);
    assert_eq!(actor.inbox_depth(), 0);
    let (mut worker, trace) = setup().await;
    apply_command(&mut worker, command, 0, &actor.backpressure);
    worker.kick_refresh(VOTE_KICK_TTL_MS);
    assert!(worker.dispatch_one(VOTE_KICK_TTL_MS + 1).await);
    assert_eq!(
        *trace.lock().unwrap(),
        ["edit_prompt:900:901:Vote expired with too few Yes votes.:1"]
    );
    assert!(!worker.dispatch_one(VOTE_KICK_TTL_MS + 2).await);
    runtime.remove_guild(GUILD);
}

#[tokio::test]
async fn ballot_delivery_under_cap_survives_initialization_backoff_and_failure_purge() {
    // Mutation: classifying this fire-and-forget reference as reply-bearing
    // drops it during initialization, leaving no message to settle later.
    let (runtime, actor, mut rx) = held_ballot_actor();
    assert!(runtime.kick_message(GUILD, VOTE, MESSAGE));
    let command = rx.recv().await.expect("accepted binding");
    actor.backpressure.release_for(&command);
    let mut buffered = VecDeque::new();
    buffer_init_command(&mut buffered, command);
    assert_eq!(buffered.len(), 1, "binding must wait for initialization");
    purge_unanswerable_buffered(&mut buffered);
    assert_eq!(buffered.len(), 1, "binding has no reply sender to purge");
    let (mut worker, trace) = setup().await;
    apply_command(
        &mut worker,
        buffered.pop_front().expect("retained binding"),
        0,
        &actor.backpressure,
    );
    worker.kick_refresh(VOTE_KICK_TTL_MS);
    assert!(worker.dispatch_one(VOTE_KICK_TTL_MS + 1).await);
    assert_eq!(
        *trace.lock().unwrap(),
        ["edit_prompt:900:901:Vote expired with too few Yes votes.:1"]
    );
    assert_eq!(actor.inbox_depth(), 0);
    assert_eq!(actor.inbox_overflow_dropped(), 0);
    runtime.remove_guild(GUILD);
}

struct CaptureReplies {
    inner: Replies,
    message: Result<Option<MessageRef>, RoomHttpError>,
}

impl InteractionReplies for CaptureReplies {
    async fn defer(&self, interaction: &Interaction) -> Result<(), RoomHttpError> {
        self.inner.defer(interaction).await
    }
    async fn complete(
        &self,
        interaction: &Interaction,
        response: InteractionResponse,
    ) -> Result<(), RoomHttpError> {
        self.inner.complete(interaction, response).await
    }
    async fn respond(
        &self,
        interaction: &Interaction,
        response: InteractionResponse,
    ) -> Result<(), RoomHttpError> {
        self.inner.respond(interaction, response).await
    }
    async fn original_message(&self, _: &Interaction) -> Result<Option<MessageRef>, RoomHttpError> {
        self.inner
            .trace
            .lock()
            .unwrap()
            .push("capture_original".to_owned());
        self.message
    }
}

#[tokio::test(start_paused = true)]
async fn ballot_delivery_failed_reference_read_does_not_repeat_callback_or_post_a_message() {
    let trace = Trace::default();
    let runtime = kick_room_runtime(
        &trace,
        true,
        vec![
            voice_member_in(KICK_VOTER, KICK_ROOM),
            voice_member_in(KICK_TARGET, KICK_ROOM),
        ],
    );
    let replies = CaptureReplies {
        inner: Replies::new(trace.clone()),
        message: Err(RoomHttpError::UnknownOutcome),
    };
    assert!(
        VoiceResponder::start_kick_vote(
            &runtime,
            &replies,
            &kick_sink_interaction(KICK_TARGET, KICK_VOTER)
        )
        .await
    );
    tokio::time::advance(Duration::from_millis(VOTE_KICK_TTL_MS)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let calls = trace.lock().unwrap().clone();
    assert_eq!(calls.iter().filter(|call| *call == "respond").count(), 1);
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "capture_original")
            .count(),
        1
    );
    assert!(
        !calls
            .iter()
            .any(|call| call.starts_with("edit_prompt:") || call.starts_with("prompt:")),
        "{calls:?}"
    );
}

async fn setup() -> (Worker, Trace) {
    let trace = Trace::default();
    let live = LiveGuild::new(GUILD);
    let members = [MEMBER, 301, 302, TARGET, 304]
        .into_iter()
        .map(|member_id| VoiceMember {
            member_id,
            channel_id: ROOM,
            bot: Some(false),
        })
        .collect();
    live.publish(snapshot(&[ROOM], members));
    let store = Store::new(trace.clone());
    store.rooms.lock().unwrap().insert(ROOM, room(ROOM));
    let mut worker = GuildRoomWorker::load(live, store, Http::new(trace.clone()))
        .await
        .unwrap();
    worker.kick_start(VOTE, ROOM, 301, TARGET, 0).unwrap();
    (worker, trace)
}

#[tokio::test]
async fn ballot_delivery_latest_enforcement_outcome_supersedes_timer_pass() {
    let (mut worker, trace) = setup().await;
    worker.bind_kick_message(VOTE, MESSAGE);
    for member in [301, 302] {
        worker.kick_cast(VOTE, member, VoteBallot::Yes, 1).unwrap();
    }
    worker.live.voice_update(MEMBER, None, Some(false));
    worker.live.voice_update(304, None, Some(false));
    assert_eq!(worker.kick_refresh(3)[0].status, VoteKickStatus::Passed);
    worker.rooms.get_mut(&ROOM).unwrap().owner_id = TARGET;
    assert!(worker.dispatch_one(4).await);
    assert!(worker.dispatch_one(5).await);
    assert!(!worker.dispatch_one(6).await);
    let calls = trace.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains("protected"), "{calls:?}");
    assert!(!calls[0].contains("passed"), "{calls:?}");
    assert!(worker.flush_kick_audit(7).await);
    let rows = worker.store.kick_audit.lock().unwrap();
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| row.event == KickAuditEvent::Enforcement)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, "skipped_target_protected");
}

#[tokio::test]
async fn ballot_delivery_terminal_edit_errors_do_not_retry() {
    for error in [
        RoomHttpError::AccessDenied,
        RoomHttpError::Rejected {
            status: 400,
            code: 50035,
        },
        RoomHttpError::InvalidRequest,
        RoomHttpError::NotFound,
        RoomHttpError::Cancelled,
        RoomHttpError::Unauthorized,
    ] {
        let (mut worker, _) = setup().await;
        worker.bind_kick_message(VOTE, MESSAGE);
        worker.kick_refresh(VOTE_KICK_TTL_MS);
        worker
            .http
            .component_edit_errors
            .lock()
            .unwrap()
            .push_back(error);
        assert!(worker.dispatch_one(VOTE_KICK_TTL_MS + 1).await);
        assert!(!worker.dispatch_one(u64::MAX).await);
        assert_eq!(worker.http.component_edits.lock().unwrap().len(), 1);
        assert_eq!(
            worker.halted_by_discord(),
            error == RoomHttpError::Unauthorized
        );
    }
}
