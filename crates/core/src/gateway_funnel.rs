//! Synchronous funnel and invite seams staging one dispatch's database writes.
//! Effects and processed sequence commit together. Only milestone read models
//! and the current invite baseline survive a flush, not a growing event log.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::analytics_family::AnalyticsCategory;
use crate::{
    parse_iso_millis, place_message, EventType, FunnelEvent, FunnelStore, InviteSnapshotStore,
    InviteState, MemStore, MessageLadder, RecordOutcome, Snowflake, MESSAGE_RUNGS,
};

pub enum SnapshotWrite {
    StoreAll(Snowflake, Vec<InviteState>),
    DeleteMissing(Snowflake, HashSet<String>),
}

/// A successful counter read replaces the guild snapshot. InviteCreate only
/// upserts its one code: it says nothing about other invites still being live.
pub struct InviteSnapshotWrite {
    pub guild_id: Snowflake,
    pub states: Vec<InviteState>,
    pub observed_at: String,
    pub replace_all: bool,
}

/// One timestamp-buffer entry plus the analytics family of the touch that
/// staged it. The commit gate needs the origin: a voice-only touch must not
/// advance `last_active_at` while the guild's voice family is disabled, even
/// though the entry itself carries no event row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityTouch {
    pub guild_id: Snowflake,
    pub member_id: Snowflake,
    pub at: String,
    pub family: AnalyticsCategory,
}

#[derive(Default)]
pub struct FunnelBatch {
    pub events: Vec<FunnelEvent>,
    pub activity: Vec<ActivityTouch>,
    pub bots: Vec<(Snowflake, Snowflake)>,
    pub snapshots: Vec<SnapshotWrite>,
    pub invite_snapshots: Vec<InviteSnapshotWrite>,
    /// Whose join in `events` has the time that Discord gave, and that time.
    pub discord_join: Option<(Snowflake, String)>,
    /// When the stay that a leave ends began, if the bot knows it.
    pub left_stay_ms: Option<i64>,
    /// The dispatch is the list of who is in the server.
    pub is_server_list: bool,
}

#[derive(Clone, Default)]
pub struct GatewayFunnelBuffer {
    milestones: Arc<MemStore>,
    /// The earliest messages this process knows of. The stored ones are the
    /// same or earlier, so a message dropped here has no place there either.
    ladders: Arc<Mutex<HashMap<(Snowflake, Snowflake), MessageLadder>>>,
    pending: Arc<Mutex<FunnelBatch>>,
    keys: Arc<Mutex<HashSet<String>>>,
    snapshots: Arc<Mutex<HashMap<Snowflake, HashMap<String, InviteState>>>>,
}

impl GatewayFunnelBuffer {
    #[expect(
        clippy::expect_used,
        reason = "message ladders critical section performs only infallible map updates"
    )]
    fn lock_ladders(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(Snowflake, Snowflake), MessageLadder>> {
        self.ladders.lock().expect("message ladders")
    }

    #[expect(
        clippy::expect_used,
        reason = "funnel buffer critical section performs only infallible vec/struct updates"
    )]
    fn lock_pending(&self) -> std::sync::MutexGuard<'_, FunnelBatch> {
        self.pending.lock().expect("funnel buffer")
    }

    #[expect(
        clippy::expect_used,
        reason = "buffer keys critical section performs only infallible set updates"
    )]
    fn lock_keys(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.keys.lock().expect("buffer keys")
    }

    #[expect(
        clippy::expect_used,
        reason = "snapshot buffer critical section performs only infallible map updates"
    )]
    fn lock_snapshots(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<Snowflake, HashMap<String, InviteState>>> {
        self.snapshots.lock().expect("snapshot buffer")
    }

    pub fn from_milestones(events: Vec<FunnelEvent>) -> Self {
        let buffer = Self::default();
        for event in events {
            let rung = MESSAGE_RUNGS
                .iter()
                .position(|rung| *rung == event.event_type);
            if let (Some(rung), Some(member)) = (rung, event.member_id) {
                let mut ladders = buffer.lock_ladders();
                let ladder = ladders.entry((event.guild_id, member)).or_default();
                ladder[rung] = Some(event);
            } else {
                buffer.milestones.record(event);
            }
        }
        buffer
    }

    /// Hydrate a durable baseline before dispatch starts, without staging writes.
    pub fn seed_snapshots(&self, guild_id: Snowflake, states: Vec<InviteState>) {
        self.lock_snapshots().insert(
            guild_id,
            states
                .into_iter()
                .map(|state| (state.code.clone(), state))
                .collect(),
        );
    }

    /// Resolve a deletion against the witnessed invite in the same channel.
    pub fn invite_creator(
        &self,
        guild: Snowflake,
        channel: Snowflake,
        code: &str,
    ) -> Option<Snowflake> {
        let snapshots = self.lock_snapshots();
        let invite = snapshots.get(&guild)?.get(code)?;
        if invite.channel_id == Some(channel) {
            invite.inviter_id
        } else {
            None
        }
    }

    /// Called only by the serial dispatch worker, after handling one dispatch.
    pub fn take_batch(&self) -> FunnelBatch {
        self.lock_keys().clear();
        std::mem::take(&mut *self.lock_pending())
    }

    /// Forget one member's cached milestones and any still-buffered milestone
    /// events for `(guild_id, member_id)`. Other members and guilds are untouched.
    pub fn forget_member(&self, guild_id: Snowflake, member_id: Snowflake) {
        self.lock_ladders().remove(&(guild_id, member_id));
        self.milestones.forget_member(guild_id, member_id);
        let removed_keys: Vec<String> = {
            let mut pending = self.lock_pending();
            let mut keys = Vec::new();
            pending.events.retain(|event| {
                let drop = event.guild_id == guild_id
                    && event.member_id == Some(member_id)
                    && (MESSAGE_RUNGS.contains(&event.event_type)
                        || event.event_type == EventType::FirstVoiceSession);
                if drop {
                    keys.push(crate::idempotency_key(event));
                }
                !drop
            });
            keys
        };
        if !removed_keys.is_empty() {
            let mut keys = self.lock_keys();
            for key in removed_keys {
                keys.remove(&key);
            }
        }
    }
}

impl FunnelStore for GatewayFunnelBuffer {
    fn stage_invite_snapshot(&self, mut snapshot: InviteSnapshotWrite) {
        for state in &mut snapshot.states {
            state.uses = crate::invites::saturate_invite_uses(state.uses);
        }
        let mut pending = self.lock_pending();
        // The persistent tracker has just staged this same mutation through
        // InviteSnapshotStore. Replace only that matching tail with the receipt-
        // stamped form, not unrelated/directly staged snapshot writes.
        let counterpart = if snapshot.replace_all {
            let live: HashSet<String> = snapshot.states.iter().map(|s| s.code.clone()).collect();
            matches!(pending.snapshots.as_slice(), [..,
                SnapshotWrite::StoreAll(guild, states),
                SnapshotWrite::DeleteMissing(prune_guild, codes)]
                if *guild == snapshot.guild_id && *prune_guild == snapshot.guild_id
                    && states == &snapshot.states && codes == &live)
        } else {
            matches!(pending.snapshots.last(), Some(SnapshotWrite::StoreAll(guild, states))
                if *guild == snapshot.guild_id && states == &snapshot.states)
        };
        if counterpart {
            let retained = pending.snapshots.len() - if snapshot.replace_all { 2 } else { 1 };
            pending.snapshots.truncate(retained);
        }
        pending.invite_snapshots.push(snapshot);
    }

    fn mark_bot(&self, guild_id: Snowflake, member_id: Snowflake) {
        self.lock_pending().bots.push((guild_id, member_id));
    }

    fn record(&self, event: FunnelEvent) -> RecordOutcome {
        if let (true, Some(member)) = (MESSAGE_RUNGS.contains(&event.event_type), event.member_id) {
            let mut ladders = self.lock_ladders();
            let ladder = ladders.entry((event.guild_id, member)).or_default();
            let inserted = place_message(ladder, event.clone());
            if inserted {
                self.lock_pending().events.push(event);
            }
            return RecordOutcome { inserted };
        }
        if !self.lock_keys().insert(crate::idempotency_key(&event)) {
            return RecordOutcome { inserted: false };
        }
        if event.event_type == EventType::FirstVoiceSession
            && !self.milestones.record(event.clone()).inserted
        {
            return RecordOutcome { inserted: false };
        }
        self.lock_pending().events.push(event);
        RecordOutcome { inserted: true }
    }

    fn touch_activity(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
        at: &str,
        family: AnalyticsCategory,
    ) {
        self.lock_pending().activity.push(ActivityTouch {
            guild_id,
            member_id,
            at: at.to_owned(),
            family,
        });
    }

    fn next_message_rung(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
        at: &str,
    ) -> Option<EventType> {
        let ladders = self.lock_ladders();
        let Some(ladder) = ladders.get(&(guild_id, member_id)) else {
            return Some(EventType::FirstMessage);
        };
        let sent = parse_iso_millis(at);
        let held = ladder.each_ref().map(|held| {
            held.as_ref()
                .map(|held| parse_iso_millis(&held.occurred_at))
        });
        if held.contains(&Some(sent)) {
            return None;
        }
        let rung = held
            .iter()
            .position(|held| held.is_none_or(|held| sent < held))?;
        Some(MESSAGE_RUNGS[rung])
    }

    fn has_event(&self, guild_id: Snowflake, member_id: Snowflake, event_type: EventType) -> bool {
        match MESSAGE_RUNGS.iter().position(|rung| *rung == event_type) {
            Some(rung) => self
                .lock_ladders()
                .get(&(guild_id, member_id))
                .is_some_and(|ladder| ladder[rung].is_some()),
            None => self.milestones.has_event(guild_id, member_id, event_type),
        }
    }
}

impl InviteSnapshotStore for GatewayFunnelBuffer {
    fn load(&self, guild_id: Snowflake) -> Vec<InviteState> {
        self.lock_snapshots()
            .get(&guild_id)
            .map_or_else(Vec::new, |states| states.values().cloned().collect())
    }

    fn store_all(&self, guild_id: Snowflake, states: &[InviteState]) {
        let mut states = states.to_vec();
        for state in &mut states {
            let uses = crate::invites::saturate_invite_uses(state.uses);
            if uses != state.uses {
                tracing::warn!(
                    guild_id = %guild_id,
                    code = %state.code,
                    "invite uses saturated at i32::MAX",
                );
                state.uses = uses;
            }
        }
        let mut snapshots = self.lock_snapshots();
        let table = snapshots.entry(guild_id).or_default();
        for state in &states {
            table.insert(state.code.clone(), state.clone());
        }
        self.lock_pending()
            .snapshots
            .push(SnapshotWrite::StoreAll(guild_id, states));
    }

    fn delete_missing(&self, guild_id: Snowflake, live_codes: &HashSet<String>) {
        if let Some(table) = self.lock_snapshots().get_mut(&guild_id) {
            table.retain(|code, _| live_codes.contains(code));
        }
        self.lock_pending()
            .snapshots
            .push(SnapshotWrite::DeleteMissing(guild_id, live_codes.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_message_that_can_be_among_the_first_three_goes_to_storage() {
        let at = |minute: u32| format!("2026-09-20T12:{minute:02}:00.000Z");
        let stored = |minutes: [u32; 3]| {
            let rows = MESSAGE_RUNGS.into_iter().zip(minutes);
            GatewayFunnelBuffer::from_milestones(
                rows.map(|(event_type, minute)| FunnelEvent {
                    guild_id: 1,
                    member_id: Some(2),
                    event_type,
                    occurred_at: at(minute),
                    source: "gateway".to_owned(),
                    metadata: None,
                    dedupe_token: None,
                })
                .collect(),
            )
        };
        let rung =
            |buffer: &GatewayFunnelBuffer, minute| buffer.next_message_rung(1, 2, &at(minute));

        // Three milestones are stored, but the third message is still missing.
        let buffer = stored([10, 20, 40]);
        assert_eq!(rung(&buffer, 30), Some(EventType::ThirdMessage));
        assert_eq!(rung(&buffer, 5), Some(EventType::FirstMessage));
        for repeated_or_later in [10, 20, 40, 50] {
            assert_eq!(rung(&buffer, repeated_or_later), None);
        }
        assert_eq!(
            buffer.next_message_rung(1, 3, &at(50)),
            Some(EventType::FirstMessage),
            "another member"
        );
    }

    #[test]
    fn forget_member_resets_milestones_without_restart_and_across_restart() {
        use crate::{ChannelClass, FunnelHandlers, MessageInput};

        let at = |minute: u32| format!("2026-09-20T12:{minute:02}:00.000Z");
        let message = |guild_id, member_id, minute| MessageInput {
            guild_id,
            member_id,
            is_bot: false,
            message_id: None,
            webhook_id: None,
            is_staff_automation: false,
            channel_id: u64::from(minute),
            channel_class: ChannelClass::Human,
            capture_only: false,
            occurred_at: Some(at(minute)),
            content_length: None,
            has_embed_or_attachment: false,
        };
        let send = |handlers: &FunnelHandlers<GatewayFunnelBuffer>, guild, member, minute| {
            handlers.on_message(message(guild, member, minute));
            handlers.store().take_batch().events
        };
        let event_types = |events: &[FunnelEvent]| {
            events
                .iter()
                .map(|event| event.event_type)
                .collect::<Vec<_>>()
        };

        let buffer = GatewayFunnelBuffer::default();
        let handlers = FunnelHandlers::new(buffer.clone(), None, None);

        // Five messages before opt-out fill the first three rungs; 4 and 5 emit nothing.
        let mut before = Vec::new();
        for minute in 1..=5 {
            before.extend(send(&handlers, 1, 2, minute));
        }
        assert_eq!(
            event_types(&before),
            vec![
                EventType::FirstMessage,
                EventType::SecondMessage,
                EventType::ThirdMessage,
            ]
        );
        // Another member in the same guild and the same member in another guild.
        assert_eq!(
            event_types(&send(&handlers, 1, 3, 1)),
            vec![EventType::FirstMessage]
        );
        assert_eq!(
            event_types(&send(&handlers, 2, 2, 1)),
            vec![EventType::FirstMessage]
        );

        // Opt-out forgets only (1, 2).
        buffer.forget_member(1, 2);

        // Untouched pairs advance from their existing rungs.
        assert_eq!(
            event_types(&send(&handlers, 1, 3, 2)),
            vec![EventType::SecondMessage]
        );
        assert_eq!(
            event_types(&send(&handlers, 2, 2, 2)),
            vec![EventType::SecondMessage]
        );

        // After opt-in without restart, the next three messages are first, second, third.
        let first = send(&handlers, 1, 2, 10);
        let second = send(&handlers, 1, 2, 11);
        let third = send(&handlers, 1, 2, 12);
        let fourth = send(&handlers, 1, 2, 13);
        assert_eq!(event_types(&first), vec![EventType::FirstMessage]);
        assert_eq!(event_types(&second), vec![EventType::SecondMessage]);
        assert_eq!(event_types(&third), vec![EventType::ThirdMessage]);
        assert!(fourth.is_empty());

        // Restarting after the first two stored messages produces third on the next one.
        let mut stored = first;
        stored.extend(second);
        let restarted = GatewayFunnelBuffer::from_milestones(stored);
        let restarted_handlers = FunnelHandlers::new(restarted, None, None);
        assert_eq!(
            event_types(&send(&restarted_handlers, 1, 2, 12)),
            vec![EventType::ThirdMessage]
        );
        assert!(send(&restarted_handlers, 1, 2, 13).is_empty());
    }

    #[test]
    fn forget_member_clears_pending_milestones_and_voice_milestone_only_for_target() {
        let make = |guild_id, member_id, event_type, minute: u32| FunnelEvent {
            guild_id,
            member_id: Some(member_id),
            event_type,
            occurred_at: format!("2026-09-20T12:{minute:02}:00.000Z"),
            source: "gateway".to_owned(),
            metadata: None,
            dedupe_token: None,
        };
        let buffer = GatewayFunnelBuffer::default();
        assert!(
            buffer
                .record(make(1, 2, EventType::FirstMessage, 1))
                .inserted
        );
        assert!(
            buffer
                .record(make(1, 2, EventType::FirstVoiceSession, 1))
                .inserted
        );
        assert!(buffer.record(make(1, 2, EventType::MemberJoin, 1)).inserted);
        assert!(
            buffer
                .record(make(1, 3, EventType::FirstMessage, 1))
                .inserted
        );
        assert!(
            buffer
                .record(make(1, 3, EventType::FirstVoiceSession, 1))
                .inserted
        );
        assert!(
            buffer
                .record(make(2, 2, EventType::FirstMessage, 1))
                .inserted
        );

        buffer.forget_member(1, 2);

        assert!(!buffer.has_event(1, 2, EventType::FirstMessage));
        assert!(!buffer.has_event(1, 2, EventType::FirstVoiceSession));
        assert!(buffer.has_event(1, 3, EventType::FirstMessage));
        assert!(buffer.has_event(1, 3, EventType::FirstVoiceSession));
        assert!(buffer.has_event(2, 2, EventType::FirstMessage));

        let remaining = buffer.take_batch().events;
        let summary: Vec<_> = remaining
            .iter()
            .map(|e| (e.guild_id, e.member_id, e.event_type))
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, Some(2), EventType::MemberJoin),
                (1, Some(3), EventType::FirstMessage),
                (1, Some(3), EventType::FirstVoiceSession),
                (2, Some(2), EventType::FirstMessage),
            ]
        );
        assert!(
            buffer
                .record(make(1, 2, EventType::FirstVoiceSession, 2))
                .inserted
        );
        assert!(
            !buffer
                .record(make(1, 3, EventType::FirstVoiceSession, 2))
                .inserted
        );
    }
}
