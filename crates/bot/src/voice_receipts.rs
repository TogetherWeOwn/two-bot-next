//! Which voice boundaries the gateway delivered, kept apart from the path that saves
//! them, so the two can be compared. Exists only while the Member count is on. Member
//! IDs stay in memory for [`WINDOW_MS`] at most and never leave it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

use twilight_gateway::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;
use two_bot_core::member_evidence::{may_show, VoiceRow, VoiceRowKind, VoiceSession};

const WINDOW_MS: i64 = 86_400_000;
/// Time for a received boundary to be saved.
const SETTLE_MS: i64 = 60_000;
/// Far more than a day of one guild's boundaries.
const MAX_RECEIPTS: usize = 50_000;

type Boundary = (u64, bool, i64);

#[derive(Default)]
struct State {
    /// The room of each person, from the last full snapshot and the frames since.
    rooms: HashMap<u64, u64>,
    snapshot: bool,
    /// Member, whether they entered, and when.
    received: VecDeque<Boundary>,
    since_ms: Option<i64>,
}

impl State {
    fn prune(&mut self, now_ms: i64) {
        while self.received.len() > MAX_RECEIPTS {
            // The tally is no longer complete for this time, so it starts after it.
            let dropped = self.received.pop_front();
            self.since_ms = self.since_ms.max(dropped.map(|(_, _, at)| at + 1));
        }
        let from = self.since_ms.unwrap_or(0).max(now_ms - WINDOW_MS + 1);
        while self.received.front().is_some_and(|(_, _, at)| *at < from) {
            self.received.pop_front();
        }
    }
}

pub struct VoiceReceipts {
    guild: u64,
    state: Mutex<State>,
}

/// The running tally, or `None` while the count is off or this is another guild.
pub fn of(guild: &str) -> Option<&'static VoiceReceipts> {
    static LIVE: OnceLock<Option<VoiceReceipts>> = OnceLock::new();
    let live = LIVE.get_or_init(|| {
        crate::member_count::enabled(guild)
            .then(|| guild.parse().ok().map(VoiceReceipts::new))
            .flatten()
    });
    live.as_ref().filter(|live| live.guild.to_string() == guild)
}

impl VoiceReceipts {
    pub fn new(guild: u64) -> Self {
        Self {
            guild,
            state: Mutex::default(),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        #[expect(
            clippy::expect_used,
            reason = "voice receipt state critical sections perform only infallible collection updates"
        )]
        self.state.lock().expect("voice receipts")
    }

    /// Call once for each received dispatch, before it is handed to the writer.
    pub fn observe(&self, event: &Event, observed_at: &str) {
        let Some(at) = two_bot_core::parse_iso_millis(observed_at) else {
            return;
        };
        let mut state = self.lock_state();
        state.since_ms.get_or_insert(at);
        match event {
            Event::Ready(_) => {
                state.rooms.clear();
                state.snapshot = false;
            }
            Event::GuildCreate(create) => {
                if let GuildCreate::Available(guild) = create.as_ref() {
                    if guild.id.get() == self.guild {
                        state.rooms = guild
                            .voice_states
                            .iter()
                            .filter_map(|v| Some((v.user_id.get(), v.channel_id?.get())))
                            .collect();
                        state.snapshot = true;
                    }
                }
            }
            Event::VoiceStateUpdate(voice)
                if voice.guild_id.is_some_and(|id| id.get() == self.guild)
                    && !voice.member.as_ref().is_some_and(|m| m.user.bot) =>
            {
                let member = voice.user_id.get();
                let room = voice.channel_id.map(|id| id.get());
                let before = match room {
                    Some(room) => state.rooms.insert(member, room),
                    None => state.rooms.remove(&member),
                };
                // Until the first snapshot a frame can be about someone who was already in a
                // room. Leaving is then still certain, but entering is not: it may be a mute.
                let unknown = before.is_none() && !state.snapshot;
                let left = before.is_some() || (unknown && room.is_none());
                let entered = room.is_some() && !unknown;
                if before != room || unknown {
                    if left {
                        state.received.push_back((member, false, at));
                    }
                    if entered {
                        state.received.push_back((member, true, at));
                    }
                }
                state.prune(at);
            }
            _ => {}
        }
    }

    /// Forget what is older than a day, also when no voice event arrives.
    pub fn expire(&self, now_ms: i64) {
        self.lock_state().prune(now_ms);
    }

    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.state.lock().unwrap().received.len()
    }

    /// Compare what arrived with what was saved. `counts` says whether a
    /// member's boundary at a given time counts.
    pub fn compare(
        &self,
        read_at_ms: i64,
        counts: impl Fn(u64, i64) -> bool,
        rows: &[VoiceRow],
        sessions: &[VoiceSession],
    ) -> CaptureReport {
        let (received, since_ms) = {
            let mut state = self.lock_state();
            state.prune(read_at_ms);
            let window = read_at_ms - WINDOW_MS..read_at_ms - SETTLE_MS;
            let received: Vec<Boundary> = state
                .received
                .iter()
                .filter(|(member, _, at)| window.contains(at) && counts(*member, *at))
                .copied()
                .collect();
            (received, state.since_ms.map(|at| at.max(window.start)))
        };
        let saved: HashSet<Boundary> = rows
            .iter()
            .map(|row| (row.member, row.kind == VoiceRowKind::Start, row.at_ms))
            .collect();
        let paired: HashSet<Boundary> = sessions
            .iter()
            .flat_map(|s| [(s.member, true, s.start_ms), (s.member, false, s.end_ms)])
            .collect();

        // Separate groups: missing, saved only, saved and paired.
        let mut groups: [(usize, HashSet<u64>); 3] = Default::default();
        for boundary in &received {
            let group = match (saved.contains(boundary), paired.contains(boundary)) {
                (false, _) => 0,
                (true, false) => 1,
                (true, true) => 2,
            };
            groups[group].0 += 1;
            groups[group].1.insert(boundary.0);
        }
        let [missing, unpaired, paired] = &groups;
        let verdict = if received.is_empty() {
            Verdict::NothingReceived
        } else if missing.0 == 0 {
            Verdict::AllSaved
        } else if missing.0 == received.len() {
            Verdict::NoneSaved
        } else {
            Verdict::SomeMissing
        };
        let everyone: HashSet<u64> = received.iter().map(|(member, _, _)| *member).collect();
        let all_shown = groups.iter().all(|(_, people)| may_show(people.len()));
        CaptureReport {
            since_ms,
            verdict,
            received: may_show(everyone.len()).then_some(received.len()),
            saved: all_shown.then_some(unpaired.0 + paired.0),
            paired: all_shown.then_some(paired.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// No boundary arrived. This says nothing about whether one would have been saved.
    NothingReceived,
    AllSaved,
    SomeMissing,
    NoneSaved,
}

/// Counts of boundaries, not of people. `null` would describe one to four people, or
/// let a reader work out a number that does.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CaptureReport {
    pub since_ms: Option<i64>,
    pub verdict: Verdict,
    pub received: Option<usize>,
    pub saved: Option<usize>,
    pub paired: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;

    fn stamp(minute: i64) -> String {
        two_bot_core::funnel::format_iso_millis(minute * MINUTE)
    }

    fn event(kind: &str, data: serde_json::Value) -> Event {
        let packet = serde_json::json!({"op":0,"s":1,"t":kind,"d":data}).to_string();
        twilight_gateway::parse(packet, twilight_gateway::EventTypeFlags::all())
            .unwrap()
            .unwrap()
            .into()
    }

    fn voice(guild: u64, member: u64, bot: bool, room: Option<u64>) -> Event {
        event(
            "VOICE_STATE_UPDATE",
            serde_json::json!({
                "guild_id":guild.to_string(),"user_id":member.to_string(),
                "channel_id":room.map(|r| r.to_string()),"session_id":"s","deaf":false,
                "mute":false,"self_deaf":false,"self_mute":false,"self_video":false,"suppress":false,
                "member":{"user":{"id":member.to_string(),"username":"u","discriminator":"0","bot":bot},
                    "roles":[],"deaf":false,"mute":false,"joined_at":null,"flags":0}
            }),
        )
    }

    fn snapshot(occupied: &[(u64, u64)]) -> Event {
        let mut guild: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/voice_guild.json")).unwrap();
        guild["voice_states"] = occupied
            .iter()
            .map(|(member, room)| {
                serde_json::json!({"user_id":member.to_string(),"channel_id":room.to_string(),
                    "session_id":"s","deaf":false,"mute":false,"self_deaf":false,
                    "self_mute":false,"self_video":false,"suppress":false})
            })
            .collect();
        event("GUILD_CREATE", guild)
    }

    fn received(receipts: &VoiceReceipts) -> Vec<Boundary> {
        let state = receipts.state.lock().unwrap();
        state.received.iter().copied().collect()
    }

    #[test]
    fn only_human_boundaries_of_this_guild_are_receipts() {
        let receipts = VoiceReceipts::new(100);
        let see = |event: Event, minute: i64| receipts.observe(&event, &stamp(minute));
        // Held back during a restart: a leave is certain, the other two could be a mute.
        see(voice(100, 1, false, None), 1);
        see(voice(100, 2, false, Some(7)), 2);
        see(voice(100, 2, false, Some(8)), 3);
        assert_eq!(
            received(&receipts),
            [
                (1, false, MINUTE),
                (2, false, 3 * MINUTE),
                (2, true, 3 * MINUTE)
            ]
        );
        see(snapshot(&[(3, 7)]), 4);
        see(voice(100, 3, false, Some(7)), 5);
        see(voice(100, 9, true, Some(7)), 5);
        see(voice(200, 4, false, Some(7)), 5);
        see(voice(100, 4, false, Some(7)), 6);
        see(voice(100, 3, false, Some(8)), 7);
        see(voice(100, 4, false, None), 8);
        assert_eq!(
            received(&receipts)[3..],
            [
                (4, true, 6 * MINUTE),
                (3, false, 7 * MINUTE),
                (3, true, 7 * MINUTE),
                (4, false, 8 * MINUTE)
            ]
        );
        // A day later the old ones are gone.
        see(voice(100, 4, false, Some(7)), 1440 + 7);
        assert_eq!(received(&receipts).len(), 2);
    }

    #[test]
    fn a_full_tally_reports_only_the_time_it_still_covers() {
        let receipts = VoiceReceipts::new(100);
        receipts.observe(&snapshot(&[]), &stamp(1));
        // Two boundaries at minute 2, of which one no longer fits.
        receipts.observe(&voice(100, 1, false, Some(7)), &stamp(2));
        receipts.observe(&voice(100, 2, false, Some(7)), &stamp(2));
        for at in 0..MAX_RECEIPTS as i64 - 1 {
            let room = (at % 2 == 0).then_some(7);
            receipts.observe(&voice(100, 3, false, room), &stamp(3));
        }
        let report = receipts.compare(10 * MINUTE, |_, _| true, &[], &[]);
        assert_eq!(receipts.held(), MAX_RECEIPTS - 1);
        assert_eq!(report.since_ms, Some(2 * MINUTE + 1));
    }

    /// `people` enter and leave. The first `missing` are not saved.
    fn capture(people: u64, missing: u64) -> CaptureReport {
        let receipts = VoiceReceipts::new(100);
        receipts.observe(&snapshot(&[]), &stamp(1));
        let mut rows = Vec::new();
        for member in 1..=people {
            receipts.observe(&voice(100, member, false, Some(7)), &stamp(2));
            receipts.observe(&voice(100, member, false, None), &stamp(3));
            if member > missing {
                for (minute, kind) in [
                    (2, VoiceRowKind::Start),
                    (3, VoiceRowKind::End(Some(2 * MINUTE))),
                ] {
                    rows.push(VoiceRow {
                        id: rows.len() as i64,
                        member,
                        room: Some(7),
                        at_ms: minute * MINUTE,
                        kind,
                    });
                }
            }
        }
        // Not yet due to be saved, and not counted.
        receipts.observe(&voice(100, 50, false, Some(7)), &stamp(10));
        receipts.observe(&voice(100, 60, false, Some(7)), &stamp(2));
        let sessions = two_bot_core::member_evidence::pair_sessions(rows.clone());
        receipts.compare(10 * MINUTE, |member, _| member != 60, &rows, &sessions)
    }

    #[test]
    fn silence_is_not_mistaken_for_a_loss_and_small_groups_stay_hidden() {
        for (people, missing, verdict, shown) in [
            (0, 0, Verdict::NothingReceived, [Some(0); 3]),
            (4, 0, Verdict::AllSaved, [None; 3]),
            (6, 0, Verdict::AllSaved, [Some(12); 3]),
            (6, 6, Verdict::NoneSaved, [Some(12), Some(0), Some(0)]),
            (12, 5, Verdict::SomeMissing, [Some(24), Some(14), Some(14)]),
            (12, 1, Verdict::SomeMissing, [Some(24), None, None]),
        ] {
            let report = capture(people, missing);
            assert_eq!(report.verdict, verdict, "{people} {missing}");
            assert_eq!(
                [report.received, report.saved, report.paired],
                shown,
                "{people} {missing}"
            );
            assert_eq!(report.since_ms, Some(MINUTE));
        }
    }
}
