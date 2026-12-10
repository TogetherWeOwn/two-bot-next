//! S3 acceptance: mock-discord event replay yields the same funnel rows as
//! two-bot for covered events.
//!
//! Two layers:
//!
//! 1. `handlers_replay_matches_legacy_oracle` — drives the core
//!    [`FunnelHandlers`] directly with the oracle's pinned stamps (the same
//!    inputs the legacy adapter fed its handlers) and asserts all 17 oracle
//!    rows match exactly on `(event_type, member_id, occurred_at, source,
//!    metadata)` — plus idempotency keys.
//! 2. `pipeline_*` — drives twilight `Event`s through [`MemPipeline`] and
//!    asserts the event→input translation (attribution, gate-clear triggers,
//!    voice boundary detection, DM drop, reconnect drop, invite seeding).
//!
//! The oracle (`oracle-tog9808.ts` in the run scratch dir) drives the REAL
//! legacy handlers headlessly and dumps the `events` rows. Regenerate with:
//!   cd <two-bot clone> && TWO_TEST_DATABASE_URL=<scratch pg> \
//!     node --experimental-strip-types oracle-tog9808.ts 2>/dev/null
//! then paste the JSON array into `ORACLE_ROWS` (key order + spacing must be
//! canonical — the test re-canonicalizes both sides before comparing).

#[cfg(feature = "db")]
#[path = "support/deferred_capture_compat.rs"]
mod deferred_capture_compat;

use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use twilight_model::{
    channel::message::{MessageFlags, MessageType},
    channel::Message,
    gateway::{
        event::Event,
        payload::incoming::{MemberRemove, MessageCreate, VoiceStateUpdate},
    },
    guild::{Member, MemberFlags},
    id::Id,
    user::User,
    util::Timestamp,
    voice::VoiceState,
};
use two_bot_core::{
    FactsSink, MemStore, MemberJoinFact, MessageFact, NoopLeveling, RulesAcceptedFact, StoredRow,
    VoiceEndedFact, VoiceStartedFact,
};
use two_bot_discord::{MemPipeline, NoClassification, Pipeline, ScriptedInvites};

const GUILD: u64 = 100_000_000_000_000_001;
const A: u64 = 900_000_000_000_001_111;
const CH_TEXT: u64 = 200_000_000_000_000_001;
const CH_VOICE_A: u64 = 300_000_000_000_000_001;
const CH_VOICE_B: u64 = 300_000_000_000_000_002;
const CH_VOICE_C: u64 = 300_000_000_000_000_003;

fn stamp(s: &str) -> String {
    format!("2026-09-20T{s}.000Z")
}

fn ts(s: &str) -> Timestamp {
    Timestamp::from_str(&format!("2026-09-20T{s}.000+00:00")).expect("fixture stamp")
}

fn user(id: u64, bot: bool) -> User {
    User {
        accent_color: None,
        avatar: None,
        avatar_decoration: None,
        avatar_decoration_data: None,
        banner: None,
        bot,
        discriminator: 0,
        email: None,
        flags: None,
        global_name: None,
        id: Id::new(id),
        locale: None,
        mfa_enabled: None,
        name: "member".to_owned(),
        premium_type: None,
        primary_guild: None,
        public_flags: None,
        system: None,
        verified: None,
    }
}

fn member(user_id: u64, pending: bool, joined: &str) -> Member {
    Member {
        avatar: None,
        avatar_decoration_data: None,
        banner: None,
        communication_disabled_until: None,
        deaf: false,
        flags: MemberFlags::empty(),
        joined_at: Some(ts(joined)),
        mute: false,
        nick: None,
        pending,
        premium_since: None,
        roles: vec![],
        user: user(user_id, false),
    }
}

// --- pipeline translation tests -----------------------------------------------

fn message_event(member_id: u64, seq: u64, at: &str) -> Event {
    let message = Message {
        activity: None,
        application: None,
        application_id: None,
        attachments: vec![],
        author: user(member_id, false),
        call: None,
        channel_id: Id::new(CH_TEXT),
        components: vec![],
        content: "hello".to_owned(),
        edited_timestamp: None,
        embeds: vec![],
        flags: Some(MessageFlags::empty()),
        guild_id: Some(Id::new(GUILD)),
        id: Id::new(4_000_000_000_000_000_000 + seq),
        // `interaction` is deprecated in favour of `interaction_metadata`
        // but still a required literal field on 0.17.1.
        #[allow(deprecated)]
        interaction: None,
        interaction_metadata: None,
        kind: MessageType::Regular,
        member: None,
        mention_channels: vec![],
        mention_everyone: false,
        mention_roles: vec![],
        mentions: vec![],
        message_snapshots: vec![],
        pinned: false,
        poll: None,
        reactions: vec![],
        reference: None,
        referenced_message: None,
        role_subscription_data: None,
        sticker_items: vec![],
        timestamp: ts(at),
        thread: None,
        tts: false,
        webhook_id: None,
    };
    // Serialize the message alone so the fixture has no event-only channel_type.
    let payload = serde_json::to_value(&message).expect("serialize fixture message");
    let create: MessageCreate = serde_json::from_value(payload).expect("fixture MESSAGE_CREATE");
    assert_eq!(
        &*create, &message,
        "message fixture survives wire round trip"
    );
    Event::MessageCreate(Box::new(create))
}

fn voice_event(member_id: u64, channel: Option<u64>) -> Event {
    Event::VoiceStateUpdate(Box::new(VoiceStateUpdate(VoiceState {
        channel_id: channel.map(Id::new),
        deaf: false,
        guild_id: Some(Id::new(GUILD)),
        member: Some(member(member_id, false, "12:00:00")),
        mute: false,
        self_deaf: false,
        self_mute: false,
        self_stream: false,
        self_video: false,
        session_id: "mock-voice".to_owned(),
        suppress: false,
        user_id: Id::new(member_id),
        request_to_speak_timestamp: None,
    })))
}

#[test]
fn pipeline_voice_move_and_server_leave_share_receipt_boundaries() {
    let pipeline = MemPipeline::for_replay();
    pipeline.handle_at(&voice_event(A, Some(CH_VOICE_A)), &stamp("12:00:00"));
    pipeline.handle_at(&voice_event(A, Some(CH_VOICE_B)), &stamp("12:00:03"));
    pipeline.handle_at(
        &Event::MemberRemove(MemberRemove {
            guild_id: Id::new(GUILD),
            user: user(A, false),
        }),
        &stamp("12:00:05"),
    );
    let rows = pipeline.handlers().store().rows();
    let ends: Vec<_> = rows
        .iter()
        .filter(|row| row.event_type == two_bot_core::EventType::VoiceSessionEnd)
        .collect();
    assert_eq!(ends.len(), 2);
    assert_eq!(ends[0].occurred_at, stamp("12:00:03"));
    assert_eq!(ends[0].metadata.as_ref().unwrap()["durationSeconds"], 3);
    assert_eq!(ends[1].occurred_at, stamp("12:00:05"));
    assert_eq!(ends[1].metadata.as_ref().unwrap()["durationSeconds"], 2);
    assert!(rows.iter().any(|row| {
        row.event_type == two_bot_core::EventType::VoiceSessionStart
            && row.source == format!("channel:{CH_VOICE_B}")
            && row.occurred_at == ends[0].occurred_at
    }));
    assert!(rows.iter().any(|row| {
        row.event_type == two_bot_core::EventType::MemberLeave
            && row.occurred_at == ends[1].occurred_at
    }));
}

/// Messages: guild rows advance the ladder with the frame stamp; DMs drop.
#[test]
fn pipeline_messages_and_dm_drop() {
    let pipeline = MemPipeline::for_replay();
    pipeline.handle(&message_event(A, 1, "12:01:00"));
    pipeline.handle(&message_event(A, 2, "12:02:00"));
    let rows = pipeline.handlers().store().rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].occurred_at, stamp("12:01:00"));
    assert_eq!(rows[0].source, format!("channel:{CH_TEXT}"));

    // DM: no guild_id → dropped.
    let mut dm = message_event(A, 3, "12:03:00");
    if let Event::MessageCreate(ref mut m) = dm {
        m.guild_id = None;
    }
    pipeline.handle(&dm);
    assert_eq!(pipeline.handlers().store().rows().len(), 2);
}

/// Voice: join→leave→move through the pipeline; mute-only frames ignored;
/// reconnect drops open sessions.
#[test]
fn pipeline_voice_boundaries_and_reconnect_drop() {
    let pipeline = MemPipeline::for_replay();
    pipeline.handle(&voice_event(A, Some(CH_VOICE_A)));
    assert_eq!(
        pipeline
            .handlers()
            .voice_sessions
            .lock()
            .expect("lock")
            .open_count(),
        1
    );
    // Mute-only frame (same channel): no boundary.
    pipeline.handle(&voice_event(A, Some(CH_VOICE_A)));
    assert_eq!(pipeline.handlers().store().rows().len(), 2); // start + first

    // Move A→B: end(A) then start(B).
    pipeline.handle(&voice_event(A, Some(CH_VOICE_B)));
    let rows = pipeline.handlers().store().rows();
    let ends: Vec<&StoredRow> = rows
        .iter()
        .filter(|r| r.event_type == two_bot_core::EventType::VoiceSessionEnd)
        .collect();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].source, format!("channel:{CH_VOICE_A}"));

    // Reconnect drops the open session: the next leave is startKnown:false.
    pipeline.handle(&Event::Resumed);
    assert_eq!(
        pipeline
            .handlers()
            .voice_sessions
            .lock()
            .expect("lock")
            .open_count(),
        0
    );
    pipeline.handle(&voice_event(A, None));
    let rows = pipeline.handlers().store().rows();
    let last_end = rows
        .iter()
        .rev()
        .find(|r| r.event_type == two_bot_core::EventType::VoiceSessionEnd)
        .expect("unknown end");
    assert!(last_end.metadata.as_ref().is_some_and(|m| {
        m.get("startKnown").and_then(serde_json::Value::as_bool) == Some(false)
    }));
}

/// A fresh session (READY after re-identify, not RESUMED) also drops open
/// voice sessions (legacy 7da2c15): the leave that follows an outage ends
/// unknown-start instead of spanning the gap. A first connect has nothing to
/// drop and writes no rows.
#[test]
fn pipeline_fresh_session_ready_drops_open_voice_sessions() {
    let ready = Event::Ready(
        serde_json::from_value(serde_json::json!({
            "v": 10,
            "user": {"id": "999", "username": "mock-bot", "discriminator": "0", "bot": true, "mfa_enabled": false},
            "session_id": "fresh-session",
            "resume_gateway_url": "wss://gateway.discord.gg",
            "guilds": [{"id": GUILD.to_string(), "unavailable": true}],
            "application": {"id": "1111", "flags": 0}
        }))
        .expect("ready fixture"),
    );
    let open_sessions = |pipeline: &MemPipeline| {
        pipeline
            .handlers()
            .voice_sessions
            .lock()
            .expect("lock")
            .open_count()
    };

    let pipeline = MemPipeline::for_replay();
    pipeline.handle(&ready);
    assert_eq!(open_sessions(&pipeline), 0, "first READY is a no-op");
    assert!(pipeline.handlers().store().rows().is_empty());

    pipeline.handle(&voice_event(A, Some(CH_VOICE_A)));
    assert_eq!(open_sessions(&pipeline), 1);
    pipeline.handle(&ready);
    assert_eq!(open_sessions(&pipeline), 0, "READY drops the open session");

    pipeline.handle(&voice_event(A, None));
    let rows = pipeline.handlers().store().rows();
    let end = rows
        .iter()
        .find(|r| r.event_type == two_bot_core::EventType::VoiceSessionEnd)
        .expect("leave after READY writes an unknown-start end");
    let metadata = end.metadata.as_ref().expect("end metadata");
    assert_eq!(metadata["startKnown"], false);
    assert!(
        metadata["durationSeconds"].is_null(),
        "no duration is invented across the reconnect: {metadata}"
    );
}

/// Server leave closes the open voice session first (TOG-6122).
#[test]
fn pipeline_leave_closes_voice_first() {
    let pipeline = MemPipeline::for_replay();
    pipeline.handle(&voice_event(A, Some(CH_VOICE_A)));
    pipeline.handle(&Event::MemberRemove(MemberRemove {
        guild_id: Id::new(GUILD),
        user: user(A, false),
    }));
    let rows = pipeline.handlers().store().rows();
    assert!(
        rows.iter()
            .any(|r| r.event_type == two_bot_core::EventType::VoiceSessionEnd
                && r.member_id == Some(A)),
        "leave must close the open session"
    );
    assert!(
        rows.iter().any(|r| r.event_type == two_bot_core::EventType::MemberLeave
            && r.member_id == Some(A)),
        "leave row recorded"
    );
}

/// Voice community-facts capture (TOG-19605): a recording sink proves the
/// handler seam every production writer uses — join/leave/move frames record
/// start/end facts, mute-only frames write nothing, and an end without a seen
/// start stays honestly unknown. The per-member serial chain (TOG-5981) holds
/// the move's end(A)→start(B) pair atomic: both halves run inside one chain
/// lock in `pipeline.rs`, so the concurrent case is covered by
/// `pipeline_serializes_same_member_voice_frames` for the funnel rows and the
/// facts share that same critical section.
/// (member_id, channel_id, occurred_at, session_key).
type RecordedVoiceStart = (u64, u64, String, String);
/// (member_id, channel_id, occurred_at, started_at, duration_seconds,
/// session_key).
type RecordedVoiceEnd = (u64, u64, String, Option<String>, Option<i64>, String);

#[derive(Debug, Default)]
struct RecordingVoiceFacts {
    starts: Mutex<Vec<RecordedVoiceStart>>,
    ends: Mutex<Vec<RecordedVoiceEnd>>,
}

impl FactsSink for &RecordingVoiceFacts {
    fn record_member_join(&self, _: MemberJoinFact<'_>) {}
    fn record_rules_accepted(&self, _: RulesAcceptedFact<'_>) {}
    fn record_message(&self, _: MessageFact<'_>) {}
    fn record_voice_started(&self, fact: VoiceStartedFact<'_>) -> Option<String> {
        let key = format!(
            "{}:{}:{}:{}",
            fact.guild_id, fact.member_id, fact.occurred_at, fact.channel_id
        );
        self.starts.lock().expect("starts lock").push((
            fact.member_id,
            fact.channel_id,
            fact.occurred_at.to_owned(),
            key.clone(),
        ));
        Some(key)
    }
    fn record_voice_ended(&self, fact: VoiceEndedFact<'_>) {
        self.ends.lock().expect("ends lock").push((
            fact.member_id,
            fact.channel_id,
            fact.occurred_at.to_owned(),
            fact.started_at.map(str::to_owned),
            fact.duration_seconds,
            fact.session_key.clone(),
        ));
    }
}

/// Voice boundary rows (start/end only) in insert order.
fn voice_boundaries(pipeline: &MemPipeline) -> Vec<StoredRow> {
    pipeline
        .handlers()
        .store()
        .rows()
        .into_iter()
        .filter(|r| {
            matches!(
                r.event_type,
                two_bot_core::EventType::VoiceSessionStart
                    | two_bot_core::EventType::VoiceSessionEnd
            )
        })
        .collect()
}

/// Legacy `59965d0`, same-tick burst: three frames for one member that all
/// carry ONE processing stamp. Every end resolves against the start the
/// previous frame just wrote (`startKnown:true`, zero seconds), and the
/// channel-scoped keys keep each boundary a row of its own instead of letting
/// the same-instant end(A)/end(B) pair collapse.
#[test]
fn pipeline_same_instant_voice_burst_keeps_every_boundary_as_its_own_row() {
    let pipeline = MemPipeline::for_replay();
    let at = stamp("12:00:00");
    for channel in [CH_VOICE_A, CH_VOICE_B, CH_VOICE_C] {
        pipeline.handle_at(&voice_event(A, Some(channel)), &at);
    }

    let rows = voice_boundaries(&pipeline);
    let boundaries: Vec<_> = rows
        .iter()
        .map(|r| (r.event_type, r.source.as_str()))
        .collect();
    let (start, end) = (
        two_bot_core::EventType::VoiceSessionStart,
        two_bot_core::EventType::VoiceSessionEnd,
    );
    assert_eq!(
        boundaries,
        [
            (start, format!("channel:{CH_VOICE_A}").as_str()),
            (end, format!("channel:{CH_VOICE_A}").as_str()),
            (start, format!("channel:{CH_VOICE_B}").as_str()),
            (end, format!("channel:{CH_VOICE_B}").as_str()),
            (start, format!("channel:{CH_VOICE_C}").as_str()),
        ]
    );
    let keys: std::collections::HashSet<_> = rows.iter().map(|r| &r.idempotency_key).collect();
    assert_eq!(keys.len(), rows.len(), "no two boundaries share a key");
    for row in &rows {
        assert_eq!(row.occurred_at, at, "the whole burst is one instant");
        if row.event_type == end {
            assert_eq!(
                row.metadata,
                Some(serde_json::json!({
                    "startKnown": true,
                    "startedAt": at,
                    "durationSeconds": 0,
                })),
                "end on {} is measured, not unknown-start",
                row.source
            );
        }
    }
    let sessions = pipeline.handlers().voice_sessions.lock().expect("lock");
    assert_eq!(sessions.open_count(), 1);
    assert_eq!(
        sessions.peek(GUILD, A).map(|s| s.channel_id),
        Some(CH_VOICE_C)
    );
}

/// Same burst, but the member comes back to the channel they started in:
/// join A, move to B, move back to A at ONE instant. Both ends are measured
/// and land as separate rows (their keys differ by channel). The return
/// start(A) shares its key with the opening start(A) (same member, instant and
/// channel; the key has no session component, as in legacy), so the store
/// keeps the first row and the tracker still opens the new session.
#[test]
fn pipeline_same_instant_voice_return_to_origin_dedupes_only_the_repeat_start() {
    let pipeline = MemPipeline::for_replay();
    let at = stamp("12:00:00");
    for channel in [CH_VOICE_A, CH_VOICE_B, CH_VOICE_A] {
        pipeline.handle_at(&voice_event(A, Some(channel)), &at);
    }

    let rows = voice_boundaries(&pipeline);
    let (start, end) = (
        two_bot_core::EventType::VoiceSessionStart,
        two_bot_core::EventType::VoiceSessionEnd,
    );
    let ends: Vec<_> = rows.iter().filter(|r| r.event_type == end).collect();
    assert_eq!(ends.len(), 2, "end(A) and end(B) both land");
    assert_ne!(ends[0].idempotency_key, ends[1].idempotency_key);
    assert_eq!(
        ends.iter().map(|r| r.source.as_str()).collect::<Vec<_>>(),
        [
            format!("channel:{CH_VOICE_A}").as_str(),
            format!("channel:{CH_VOICE_B}").as_str()
        ]
    );
    for row in ends {
        assert_eq!(
            row.metadata,
            Some(serde_json::json!({
                "startKnown": true,
                "startedAt": at,
                "durationSeconds": 0,
            }))
        );
    }
    let starts: Vec<_> = rows
        .iter()
        .filter(|r| r.event_type == start)
        .map(|r| r.source.as_str())
        .collect();
    assert_eq!(
        starts,
        [
            format!("channel:{CH_VOICE_A}").as_str(),
            format!("channel:{CH_VOICE_B}").as_str()
        ],
        "the return start(A) repeats the opening start(A) key"
    );
    let sessions = pipeline.handlers().voice_sessions.lock().expect("lock");
    assert_eq!(
        sessions.peek(GUILD, A).map(|s| s.channel_id),
        Some(CH_VOICE_A),
        "the member is tracked in A again"
    );
}

/// Facts double that freezes the first voice end mid-move (the tracker has
/// closed A, start(B) has not run) until another frame reaches the same hook
/// or `GRACE` lapses. Rendezvous waits are bounded and cancelled when either
/// frame exits, including a panic before the hook.
struct MoveGate {
    ends: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    state: Mutex<MoveGateState>,
    changed: Condvar,
}

#[derive(Default)]
struct MoveGateState {
    arrivals: usize,
    cancelled: bool,
    overlap: bool,
}

struct CancelMoveOnExit<'a>(&'a MoveGate);

impl Drop for CancelMoveOnExit<'_> {
    fn drop(&mut self) {
        // Cleanup must also wake the peer when a panic poisoned the mutex.
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.cancelled = true;
        self.0.changed.notify_all();
    }
}

impl MoveGate {
    const RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(5);
    /// Long enough for a runnable thread to reach the hook; the lock-held path
    /// waits it out in full. This is not a timing-free mutation proof.
    const GRACE: Duration = Duration::from_millis(400);

    fn new() -> Self {
        Self {
            ends: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            state: Mutex::new(MoveGateState::default()),
            changed: Condvar::new(),
        }
    }

    fn cancel_on_exit(&self) -> CancelMoveOnExit<'_> {
        CancelMoveOnExit(self)
    }

    fn rendezvous(&self, timeout: Duration) -> Result<(), &'static str> {
        let mut state = self.state.lock().expect("move gate");
        if state.cancelled {
            return Err("voice move rendezvous cancelled");
        }
        state.arrivals += 1;
        self.changed.notify_all();
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |s| s.arrivals < 2 && !s.cancelled)
            .expect("move gate");
        if state.arrivals == 2 {
            // Once both arrived, a later frame exit does not undo the handshake.
            Ok(())
        } else if state.cancelled {
            Err("voice move rendezvous cancelled")
        } else {
            state.cancelled = true;
            self.changed.notify_all();
            Err("voice move rendezvous timed out")
        }
    }
}

impl FactsSink for &MoveGate {
    fn record_member_join(&self, _: MemberJoinFact<'_>) {}
    fn record_rules_accepted(&self, _: RulesAcceptedFact<'_>) {}
    fn record_message(&self, _: MessageFact<'_>) {}
    fn record_voice_started(&self, _: VoiceStartedFact<'_>) -> Option<String> {
        None
    }
    fn record_voice_ended(&self, _: VoiceEndedFact<'_>) {
        let nth = self.ends.fetch_add(1, Ordering::SeqCst);
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        if nth == 0 {
            // Mid-move: release the competing frame, then hold the window open.
            self.rendezvous(MoveGate::RENDEZVOUS_TIMEOUT)
                .expect("first move rendezvous");
            let state = self.state.lock().expect("move gate");
            drop(
                self.changed
                    .wait_timeout_while(state, MoveGate::GRACE, |s| !s.overlap && !s.cancelled)
                    .expect("move gate"),
            );
        } else {
            let mut state = self.state.lock().expect("move gate");
            state.overlap = true;
            self.changed.notify_all();
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Legacy `59965d0`, the per-member serial chain (`VoiceChains`). Frame 1
/// (A to B) is frozen between its end(A) and start(B); only then does a second
/// frame for the SAME member (B to C) start. With the chain, frame 2 waits for
/// frame 1 to finish, so its end(B) finds the start frame 1 wrote. Without it,
/// frame 2 runs inside frame 1's window, finds the tracker empty and writes an
/// unknown-start end (and the two frames overlap in the hook).
#[test]
fn pipeline_serializes_same_member_voice_frames() {
    let gate = MoveGate::new();
    let pipeline = Pipeline::new(
        MemStore::new(),
        Some(NoopLeveling),
        Some(&gate),
        ScriptedInvites::new(),
        NoClassification,
    );
    pipeline.handle_at(&voice_event(A, Some(CH_VOICE_A)), &stamp("12:00:00"));

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let _cancel = gate.cancel_on_exit();
            pipeline.handle_at(&voice_event(A, Some(CH_VOICE_B)), &stamp("12:00:10"));
        });
        scope.spawn(|| {
            let _cancel = gate.cancel_on_exit();
            // Released from inside frame 1's hook: frame 1 is provably mid-move.
            gate.rendezvous(MoveGate::RENDEZVOUS_TIMEOUT)
                .expect("competing frame rendezvous");
            pipeline.handle_at(&voice_event(A, Some(CH_VOICE_C)), &stamp("12:00:20"));
        });
    });

    assert_eq!(
        gate.max_in_flight.load(Ordering::SeqCst),
        1,
        "two frames for one member were inside the voice critical section at once"
    );
    let rows = pipeline.handlers().store().rows();
    let boundaries: Vec<_> = rows
        .iter()
        .filter(|r| {
            matches!(
                r.event_type,
                two_bot_core::EventType::VoiceSessionStart
                    | two_bot_core::EventType::VoiceSessionEnd
            )
        })
        .map(|r| (r.event_type, r.source.clone(), r.occurred_at.clone()))
        .collect();
    let (start, end) = (
        two_bot_core::EventType::VoiceSessionStart,
        two_bot_core::EventType::VoiceSessionEnd,
    );
    assert_eq!(
        boundaries,
        [
            (start, format!("channel:{CH_VOICE_A}"), stamp("12:00:00")),
            (end, format!("channel:{CH_VOICE_A}"), stamp("12:00:10")),
            (start, format!("channel:{CH_VOICE_B}"), stamp("12:00:10")),
            (end, format!("channel:{CH_VOICE_B}"), stamp("12:00:20")),
            (start, format!("channel:{CH_VOICE_C}"), stamp("12:00:20")),
        ],
        "frames apply whole and in order"
    );
    for row in rows.iter().filter(|r| r.event_type == end) {
        assert_eq!(
            row.metadata
                .as_ref()
                .and_then(|m| m.get("startKnown"))
                .and_then(serde_json::Value::as_bool),
            Some(true),
            "end on {} lost its start to an interleaved frame",
            row.source
        );
        assert_eq!(
            row.metadata
                .as_ref()
                .and_then(|m| m.get("durationSeconds"))
                .and_then(serde_json::Value::as_i64),
            Some(10)
        );
    }
}

#[allow(dead_code)]
fn _classifier_check(_: &NoClassification) {}
