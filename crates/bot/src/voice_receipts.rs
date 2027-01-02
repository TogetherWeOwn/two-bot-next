//! Which voice boundaries the gateway delivered, kept apart from the path that saves
//! them, so the two can be compared. Exists only while the Member count is on. Member
//! IDs stay in memory for [`WINDOW_MS`] at most and never leave it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

use twilight_gateway::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;
use two_bot_core::member_evidence::{may_show, VoiceRow, VoiceRowKind, VoiceSession};
use two_bot_core::voice::SavedRooms;
use two_bot_core::voice_visits::{LastRows, RECEIPT_SKEW_MS};

const WINDOW_MS: i64 = 86_400_000;
/// Time for a received boundary to be saved.
const SETTLE_MS: i64 = 60_000;
/// Far more than a day of one guild's boundaries.
const MAX_RECEIPTS: usize = 50_000;

/// Member, whether they entered, which room they entered or left, and when. `None` is a
/// room that nobody knows.
type Boundary = (u64, bool, Option<u64>, i64);

/// This is the first frame of a member, and no full snapshot came before it. So this process
/// did not see where they were until then. Another one may have, and no row tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Doubt {
    /// They left, but it can have been another room. Then the row names a wrong one.
    Room,
    /// They are in a room. That can be a mute, so it is not counted. Or they came from
    /// another room, and that leave has no row.
    Mute,
}

#[derive(Default)]
struct State {
    /// The room of each person, from the last full snapshot and the frames since. Until
    /// that snapshot also who left, as `None`.
    rooms: HashMap<u64, Option<u64>>,
    snapshot: bool,
    /// See [`VoiceReceipts::resume`].
    saved_rooms: HashMap<u64, u64>,
    received: VecDeque<(Boundary, Option<Doubt>)>,
    since_ms: Option<i64>,
    /// See [`VoiceReceipts::follow`].
    last_row_before: Option<i64>,
}

impl State {
    fn lose_sight(&mut self) {
        self.rooms.clear();
        self.saved_rooms.clear();
        self.snapshot = false;
    }

    fn prune(&mut self, now_ms: i64) {
        while self.received.len() > MAX_RECEIPTS {
            // The tally is no longer complete for this time, so it starts after it.
            let dropped = self.received.pop_front();
            self.since_ms = self.since_ms.max(dropped.map(|((.., at), _)| at + 1));
        }
        let from = self.since_ms.unwrap_or(0).max(now_ms - WINDOW_MS + 1);
        while (self.received.front()).is_some_and(|((.., at), _)| *at < from) {
            self.received.pop_front();
        }
    }
}

/// For each received boundary whether its saved row is paired, or `None` without a row.
/// Each row is the row of one boundary. Both lists are sorted. A boundary that can be a mute
/// takes only the row with its own stamp, because a near one can be of the visit before it.
fn match_rows(
    received: &[(Boundary, Option<Doubt>)],
    saved: &[(Boundary, bool)],
) -> Vec<Option<bool>> {
    let mut found = vec![None; received.len()];
    let (mut left, mut free) = (Vec::new(), Vec::new());
    let mut rows = saved.iter().peekable();
    for (index, (boundary, doubt)) in received.iter().enumerate() {
        free.extend(std::iter::from_fn(|| {
            rows.next_if(|(row, _)| row < boundary)
        }));
        match rows.next_if(|(row, _)| row == boundary) {
            Some((_, paired)) => found[index] = Some(*paired),
            None if *doubt == Some(Doubt::Mute) => {}
            None => left.push(index),
        }
    }
    free.extend(rows);

    // If somebody starts a second bot by hand, that one can have saved a boundary with its own
    // stamp, in any order. A deploy never runs two. Each boundary takes the first row that is
    // near enough. That one is the least use to a later boundary, so as few as possible are
    // left without a row.
    let mut matched = Vec::new();
    let mut next = 0;
    for index in left {
        let (member, entered, room, at) = received[index].0;
        let stamp = |skew| (member, entered, room, at + skew);
        next += free[next..].partition_point(|(row, _)| *row < stamp(-RECEIPT_SKEW_MS));
        if (free.get(next)).is_some_and(|(row, _)| *row <= stamp(RECEIPT_SKEW_MS)) {
            matched.push((index, next));
            next += 1;
        }
    }
    // A later row can be nearer, up to the row of the next boundary.
    let mut is_used = vec![false; free.len()];
    let mut end = free.len();
    for (index, first) in matched.into_iter().rev() {
        let boundary @ (member, entered, room, at) = received[index].0;
        let after = first + free[first..end].partition_point(|(row, _)| *row < boundary);
        let nearest = (after.saturating_sub(1).max(first)..end.min(after + 1))
            .min_by_key(|row| {
                let (of, kind, from, saved_at) = free[*row].0;
                let is_other = (of, kind, from) != (member, entered, room);
                (is_other, (saved_at - at).abs())
            })
            .unwrap_or(first);
        found[index] = Some(free[nearest].1);
        is_used[nearest] = true;
        end = nearest;
    }

    // Nobody knows which room these left, so a leave from any room can be the row. The first
    // leave takes the first row, for the same reason as above.
    let mut unsure: Vec<usize> = (0..received.len())
        .filter(|index| received[*index].1 == Some(Doubt::Room) && found[*index].is_none())
        .collect();
    unsure.sort_by_key(|index| received[*index].0 .3);
    for index in unsure {
        let (member, .., at) = received[index].0;
        let from = free.partition_point(|(row, _)| *row < (member, false, None, i64::MIN));
        let row = (from..free.len())
            .take_while(|row| (free[*row].0 .0, free[*row].0 .1) == (member, false))
            .filter(|row| !is_used[*row] && (free[*row].0 .3 - at).abs() <= RECEIPT_SKEW_MS)
            .min_by_key(|row| free[*row].0 .3);
        if let Some(row) = row {
            found[index] = Some(free[row].1);
            is_used[row] = true;
        }
    }
    found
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

    /// These rows were saved before the first event that this process gets, so none is
    /// the row of a boundary that it receives. Later calls change nothing about that.
    pub fn follow(&self, rows: LastRows) {
        let mut state = self.lock_state();
        if state.since_ms.is_none() {
            state.last_row_before = state.last_row_before.max(Some(rows.events));
        }
    }

    /// The same for a process that goes on from a saved session. It also has the room of
    /// each member's last row. That is no proof. A process before it can have had a list with
    /// them in another room, and stored nothing. See [`Doubt`].
    pub fn resume(&self, saved: &SavedRooms) {
        self.follow(saved.rows);
        let mut state = self.lock_state();
        state.saved_rooms = saved.rooms.iter().copied().collect();
    }

    /// Call once for each received dispatch, before it is handed to the writer.
    pub fn observe(&self, event: &Event, observed_at: &str) {
        let Some(at) = two_bot_core::parse_iso_millis(observed_at) else {
            return;
        };
        let mut state = self.lock_state();
        state.since_ms.get_or_insert(at);
        match event {
            Event::Ready(_) => state.lose_sight(),
            Event::GuildDelete(guild) if guild.id.get() == self.guild => state.lose_sight(),
            Event::GuildCreate(create) => {
                if let GuildCreate::Available(guild) = create.as_ref() {
                    if guild.id.get() == self.guild {
                        state.rooms = guild
                            .voice_states
                            .iter()
                            .filter_map(|v| Some((v.user_id.get(), Some(v.channel_id?.get()))))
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
                let before = if room.is_some() || !state.snapshot {
                    state.rooms.insert(member, room)
                } else {
                    state.rooms.remove(&member)
                };
                // The writer takes the saved room as well. So if that is another one, both halves must
                // have a row, whether or not it is the right room.
                let is_first = before.is_none() && !state.snapshot;
                let saved_room = state.saved_rooms.remove(&member);
                let moved_from = saved_room.filter(|saved| is_first && Some(*saved) != room);
                let before = before.flatten().or(moved_from);
                let can_be_mute = is_first && before.is_none();
                if before != room || can_be_mute {
                    if before.is_some() || room.is_none() {
                        let doubt = is_first.then_some(Doubt::Room);
                        (state.received).push_back(((member, false, before, at), doubt));
                    }
                    if room.is_some() {
                        let doubt = can_be_mute.then_some(Doubt::Mute);
                        (state.received).push_back(((member, true, room, at), doubt));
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
        let window = read_at_ms - WINDOW_MS..read_at_ms - SETTLE_MS;
        let (mut received, since_ms, last_row_before) = {
            let mut state = self.lock_state();
            state.prune(read_at_ms);
            let received: Vec<_> = state.received.iter().copied().collect();
            let since_ms = state.since_ms.map(|at| at.max(window.start));
            (received, since_ms, state.last_row_before)
        };
        let paired: HashSet<Boundary> = sessions
            .iter()
            .flat_map(|s| {
                [(true, s.start_ms), (false, s.end_ms)]
                    .map(|(e, at)| (s.member, e, Some(s.room), at))
            })
            .collect();
        let mut saved: Vec<(Boundary, bool)> = rows
            .iter()
            .filter(|row| Some(row.id) > last_row_before)
            .filter(|row| row.at_ms >= window.start - RECEIPT_SKEW_MS)
            .map(|row| {
                let entered = row.kind == VoiceRowKind::Start;
                let boundary = (row.member, entered, row.room, row.at_ms);
                (boundary, paired.contains(&boundary))
            })
            .collect();
        let last_received: HashMap<_, _> = received.iter().map(|(b, _)| (b.0, *b)).collect();
        let mut last_rows: HashMap<u64, &VoiceRow> = HashMap::new();
        for row in rows {
            let last = last_rows.entry(row.member).or_insert(row);
            if last.id < row.id {
                *last = row;
            }
        }
        received.sort_unstable();
        saved.sort_unstable();
        // The ones that do not count still have their rows, so they are matched too.
        let mut found = match_rows(&received, &saved);
        // The last frame shows them out of voice, and the last row shows them in a room. So the
        // near end was of the visit before.
        for ((boundary @ (member, entered, ..), _), row) in received.iter().zip(&mut found) {
            let is_in_a_room =
                (last_rows.get(member)).is_some_and(|last| last.kind == VoiceRowKind::Start);
            if !entered && is_in_a_room && last_received.get(member) == Some(boundary) {
                *row = None;
            }
        }
        let mut received: Vec<_> = received.into_iter().zip(found).collect();
        received.retain(|(((member, .., at), _), _)| window.contains(at) && counts(*member, *at));
        // Also with a row. That says what the writer stored, not that it was right.
        let is_unclear = received.iter().any(|((_, doubt), _)| doubt.is_some());
        received.retain(|((_, doubt), _)| *doubt != Some(Doubt::Mute));

        // Separate groups: missing, saved only, saved and paired.
        let mut groups: [(usize, HashSet<u64>); 3] = Default::default();
        for (((member, ..), _), is_paired) in &received {
            let group = is_paired.map_or(0, |is_paired| 1 + usize::from(is_paired));
            groups[group].0 += 1;
            groups[group].1.insert(*member);
        }
        let [missing, unpaired, paired] = &groups;
        let verdict = if missing.0 == 0 && is_unclear {
            Verdict::Unclear
        } else if received.is_empty() {
            Verdict::NothingReceived
        } else if missing.0 == 0 {
            Verdict::AllSaved
        } else if missing.0 == received.len() {
            Verdict::NoneSaved
        } else {
            Verdict::SomeMissing
        };
        let everyone: HashSet<u64> = (received.iter())
            .map(|(((member, ..), _), _)| *member)
            .collect();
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
    /// Nothing is missing for sure. But the first frame of someone came before a full
    /// snapshot, so nobody knows where they were until then. See [`Doubt`].
    Unclear,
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
        let counted = (state.received.iter()).filter(|(_, doubt)| *doubt != Some(Doubt::Mute));
        counted.map(|(boundary, _)| *boundary).collect()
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
                (1, false, None, MINUTE),
                (2, false, Some(7), 3 * MINUTE),
                (2, true, Some(8), 3 * MINUTE)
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
                (4, true, Some(7), 6 * MINUTE),
                (3, false, Some(7), 7 * MINUTE),
                (3, true, Some(8), 7 * MINUTE),
                (4, false, Some(7), 8 * MINUTE)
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

    /// `true` is a row that is paired.
    #[test]
    fn each_row_is_the_row_of_one_boundary() {
        type Case = (
            &'static [i64],
            &'static [(i64, bool)],
            &'static [Option<bool>],
        );
        const FAR: i64 = RECEIPT_SKEW_MS;
        const CASES: &[Case] = &[
            (&[0, 3_000], &[(0, true)], &[Some(true), None]),
            (&[0, 3_000], &[(3_000, false)], &[None, Some(false)]),
            (
                &[0, 3_000],
                &[(0, true), (3_000, false)],
                &[Some(true), Some(false)],
            ),
            (&[0, 3_000], &[(300, true)], &[Some(true), None]),
            (
                &[0, 3_000],
                &[(300, true), (3_300, false)],
                &[Some(true), Some(false)],
            ),
            (
                &[0, 3_000],
                &[(-300, true), (2_700, false)],
                &[Some(true), Some(false)],
            ),
            (
                &[0, 3_000],
                &[(FAR, true), (3_000 + FAR, false)],
                &[Some(true), Some(false)],
            ),
            (
                &[0, 3_000],
                &[(-FAR, true), (3_000 - FAR, false)],
                &[Some(true), Some(false)],
            ),
            (&[0], &[(FAR + 1, true)], &[None]),
            (&[0], &[(-FAR - 1, true)], &[None]),
            (
                &[0, 3_000],
                &[(300, true), (3_000, false)],
                &[Some(true), Some(false)],
            ),
            (
                &[0],
                &[(-2_000, true), (-7, false), (400, true)],
                &[Some(false)],
            ),
            (
                &[0, 900],
                &[(-2_000, true), (7, false), (907, true)],
                &[Some(false), Some(true)],
            ),
            (
                &[0, 4_000],
                &[(4_000, true), (8_000, false)],
                &[None, Some(true)],
            ),
            (
                &[0, 0],
                &[(0, false), (0, true)],
                &[Some(false), Some(true)],
            ),
            (&[0, 0], &[(0, true)], &[Some(true), None]),
        ];
        for (received, rows, expected) in CASES {
            let received: Vec<_> = (received.iter())
                .map(|at| ((2, true, Some(7), *at), None))
                .collect();
            let mut saved = vec![
                ((1, true, Some(7), 0), true),
                ((2, false, Some(7), 0), true),
                ((2, true, None, 0), true),
                ((2, true, Some(6), 0), true),
                ((2, true, Some(8), 0), true),
                ((3, true, Some(7), 0), true),
            ];
            let own = |(at, paired): &(i64, bool)| ((2, true, Some(7), *at), *paired);
            saved.extend(rows.iter().map(own));
            saved.sort_unstable();
            let found = match_rows(&received, &saved);
            assert_eq!(found, *expected, "{received:?} {rows:?}");
        }
    }

    #[test]
    fn a_leave_has_the_row_of_its_room() {
        const FAR: i64 = RECEIPT_SKEW_MS;
        let leave = |room, at| (2, false, room, at);
        let unsure = |at| (leave(None, at), Some(Doubt::Room));
        let sure = |at| (leave(Some(7), at), None);
        let inferred = |at| (leave(Some(7), at), Some(Doubt::Room));
        for (received, rows, expected) in [
            (vec![sure(0)], vec![(8, 0)], vec![false]),
            (vec![sure(0)], vec![(8, 0), (7, 300)], vec![true]),
            (vec![inferred(0)], vec![(8, 300)], vec![true]),
            (vec![unsure(0)], vec![(8, 0)], vec![true]),
            (vec![unsure(0)], vec![(8, FAR)], vec![true]),
            (vec![unsure(0)], vec![(8, -FAR)], vec![true]),
            (vec![unsure(0)], vec![(8, FAR + 1)], vec![false]),
            (vec![unsure(0)], vec![(8, -FAR - 1)], vec![false]),
            (vec![unsure(0)], vec![], vec![false]),
            (
                vec![unsure(0), sure(900)],
                vec![(7, 900)],
                vec![false, true],
            ),
            (
                vec![unsure(0), sure(900)],
                vec![(7, 1_200)],
                vec![false, true],
            ),
            (
                vec![unsure(0), sure(900)],
                vec![(7, 300), (7, 1_200)],
                vec![true, true],
            ),
            (
                vec![unsure(0), unsure(900)],
                vec![(8, 300)],
                vec![true, false],
            ),
            (
                vec![unsure(0), unsure(900)],
                vec![(7, 1_500 - FAR), (8, 500 - FAR)],
                vec![true, true],
            ),
            (
                vec![unsure(900), inferred(0)],
                vec![(8, 300), (8, FAR + 500)],
                vec![true, true],
            ),
        ] {
            let mut saved = vec![
                ((1, false, Some(7), 0), true),
                ((3, false, Some(7), 0), true),
            ];
            saved.push(((2, true, Some(7), 0), true));
            saved.extend(
                rows.iter()
                    .map(|(room, at)| (leave(Some(*room), *at), true)),
            );
            saved.sort_unstable();
            let found = match_rows(&received, &saved);
            let found: Vec<_> = found.iter().map(Option::is_some).collect();
            assert_eq!(found, expected, "{received:?} {rows:?}");
        }
    }

    /// Five members go to these rooms. Every boundary is saved `later_ms` after it came.
    fn moves(frames: &[(Option<u64>, i64)], later_ms: i64) -> (VoiceReceipts, Vec<VoiceRow>) {
        let receipts = VoiceReceipts::new(100);
        receipts.observe(&snapshot(&[]), &stamp(1));
        let mut rows = Vec::new();
        for member in 1..=5 {
            let mut before: Option<(u64, i64)> = None;
            for (room, ms) in frames {
                let at = 2 * MINUTE + ms;
                let received = two_bot_core::funnel::format_iso_millis(at);
                receipts.observe(&voice(100, member, false, *room), &received);
                let at_ms = at + later_ms;
                let mut save = |room, kind| {
                    rows.push(VoiceRow {
                        id: rows.len() as i64,
                        member,
                        room: Some(room),
                        at_ms,
                        kind,
                    });
                };
                if let Some((room, since)) = before {
                    save(room, VoiceRowKind::End(Some(since)));
                }
                if let Some(room) = room {
                    save(*room, VoiceRowKind::Start);
                }
                before = room.map(|room| (room, at_ms));
            }
        }
        (receipts, rows)
    }

    fn report(receipts: &VoiceReceipts, rows: &[VoiceRow]) -> (Verdict, [Option<usize>; 3]) {
        let sessions = two_bot_core::member_evidence::pair_sessions(rows.to_vec());
        let report = receipts.compare(10 * MINUTE, |_, _| true, rows, &sessions);
        (
            report.verdict,
            [report.received, report.saved, report.paired],
        )
    }

    #[test]
    fn a_first_frame_before_the_list_is_never_called_saved() {
        const FRAME: i64 = 2 * MINUTE;
        let start = |at_ms| VoiceRow {
            id: at_ms,
            member: 1,
            room: Some(7),
            at_ms,
            kind: VoiceRowKind::Start,
        };
        let end = |at_ms| VoiceRow {
            kind: VoiceRowKind::End(None),
            ..start(at_ms)
        };
        let (left, back) = (FRAME + 1_000, FRAME + 2_000);
        for (frames, rows, verdict) in [
            (0, vec![], Verdict::Unclear),
            (0, vec![start(FRAME - 1_000)], Verdict::Unclear),
            (0, vec![start(FRAME)], Verdict::Unclear),
            (1, vec![end(left)], Verdict::Unclear),
            (1, vec![start(FRAME), end(left)], Verdict::Unclear),
            (1, vec![start(FRAME)], Verdict::NoneSaved),
            (2, vec![start(FRAME), end(left)], Verdict::SomeMissing),
            (2, vec![start(back), end(left)], Verdict::Unclear),
            (2, vec![start(back + 300), end(left)], Verdict::Unclear),
            (
                2,
                vec![start(FRAME), start(back), end(left)],
                Verdict::Unclear,
            ),
        ] {
            let receipts = VoiceReceipts::new(100);
            let frames = &[(Some(7), FRAME), (None, left), (Some(7), back)][..=frames];
            for (room, at) in frames {
                let at = two_bot_core::funnel::format_iso_millis(*at);
                receipts.observe(&voice(100, 1, false, *room), &at);
            }
            let compare = |counts| {
                receipts
                    .compare(10 * MINUTE, |_, _| counts, &rows, &[])
                    .verdict
            };
            assert_eq!(compare(true), verdict, "{frames:?} {rows:?}");
            assert_eq!(compare(false), Verdict::NothingReceived);
        }
    }

    fn ready() -> Event {
        let user =
            serde_json::json!({"id":"9","username":"b","discriminator":"0","mfa_enabled":false});
        let ready = serde_json::json!({"v":10,"user":user,"session_id":"s","guilds":[],
            "resume_gateway_url":"wss://gateway.discord.gg","application":{"id":"1","flags":0}});
        event("READY", ready)
    }

    #[test]
    fn only_a_gap_makes_a_room_unclear() {
        let gone = |guild: u64| {
            let gone = serde_json::json!({"id":guild.to_string(),"unavailable":true});
            Some(event("GUILD_DELETE", gone))
        };
        for (gap, same_room, other_room) in [
            (None, Verdict::NothingReceived, Verdict::NoneSaved),
            (gone(200), Verdict::NothingReceived, Verdict::NoneSaved),
            (gone(100), Verdict::Unclear, Verdict::Unclear),
            (Some(ready()), Verdict::Unclear, Verdict::Unclear),
        ] {
            for (room, verdict) in [(7, same_room), (8, other_room)] {
                let receipts = VoiceReceipts::new(100);
                receipts.observe(&snapshot(&[(1, 7)]), &stamp(1));
                if let Some(gap) = &gap {
                    receipts.observe(gap, &stamp(2));
                }
                receipts.observe(&voice(100, 1, false, Some(room)), &stamp(3));
                let report = receipts.compare(10 * MINUTE, |_, _| true, &[], &[]);
                assert_eq!(report.verdict, verdict, "{gap:?}, room {room}");
            }
        }
    }

    #[test]
    fn a_resumed_process_only_infers_the_saved_rooms() {
        let row = |room, kind| VoiceRow {
            id: 1,
            member: 1,
            room: Some(room),
            at_ms: MINUTE,
            kind,
        };
        let (left, start) = (row(7, VoiceRowKind::End(None)), row(8, VoiceRowKind::Start));
        for (saved, room, counted, rows) in [
            (vec![], Some(8), 0, vec![start]),
            (vec![], None, 1, vec![left]),
            (vec![(1, 7)], Some(8), 2, vec![left, start]),
            (vec![(1, 7)], None, 1, vec![left]),
            (vec![(1, 7)], Some(7), 0, vec![]),
        ] {
            let receipts = VoiceReceipts::new(100);
            receipts.resume(&SavedRooms {
                rooms: saved.clone(),
                rows: LastRows::default(),
            });
            receipts.observe(&voice(100, 1, false, room), &stamp(1));
            assert_eq!(received(&receipts).len(), counted, "{saved:?}, {room:?}");
            let compare = |at, rows: &[VoiceRow]| {
                receipts
                    .compare(at * MINUTE, |_, _| true, rows, &[])
                    .verdict
            };
            let without = [Verdict::Unclear, Verdict::NoneSaved][usize::from(counted > 0)];
            assert_eq!(compare(10, &[]), without, "{saved:?}, {room:?}");
            assert_eq!(compare(10, &rows), Verdict::Unclear, "{saved:?}, {room:?}");
            assert_eq!(compare(1_441, &rows), Verdict::NothingReceived);
        }
        let receipts = VoiceReceipts::new(100);
        receipts.resume(&SavedRooms {
            rooms: vec![(1, 7)],
            rows: LastRows::default(),
        });
        receipts.observe(&ready(), &stamp(1));
        receipts.observe(&voice(100, 1, false, Some(8)), &stamp(2));
        assert!(received(&receipts).is_empty());
    }

    #[test]
    fn after_a_list_a_row_with_another_room_is_a_loss() {
        for (left, entered, verdict) in [
            (Some(7), Some(8), Verdict::AllSaved),
            (Some(9), Some(8), Verdict::SomeMissing),
            (Some(7), Some(9), Verdict::SomeMissing),
            (None, Some(8), Verdict::SomeMissing),
            (Some(9), Some(9), Verdict::NoneSaved),
        ] {
            let receipts = VoiceReceipts::new(100);
            receipts.resume(&SavedRooms {
                rooms: vec![(1, 9)],
                rows: LastRows::default(),
            });
            receipts.observe(&snapshot(&[(1, 7)]), &stamp(1));
            receipts.observe(&voice(100, 1, false, Some(8)), &stamp(2));
            let halves = [
                (left, VoiceRowKind::End(None)),
                (entered, VoiceRowKind::Start),
            ];
            let rows = halves.map(|(room, kind)| VoiceRow {
                id: 1,
                member: 1,
                room,
                at_ms: 2 * MINUTE,
                kind,
            });
            let found = receipts
                .compare(10 * MINUTE, |_, _| true, &rows, &[])
                .verdict;
            assert_eq!(found, verdict, "{left:?}, {entered:?}");
        }
    }

    #[test]
    fn a_leave_has_a_row_only_if_no_visit_is_open_after_it() {
        let row = |id, at_ms, kind| VoiceRow {
            id,
            member: 1,
            room: Some(7),
            at_ms,
            kind,
        };
        const LEFT: i64 = 2 * MINUTE;
        let rows = [
            row(1, LEFT - 3_750, VoiceRowKind::End(None)),
            row(2, LEFT + 1_050, VoiceRowKind::Start),
            row(3, LEFT + 1_100, VoiceRowKind::End(None)),
        ];
        for (rows, came_back, verdict) in [
            (&rows[..1], false, Verdict::AllSaved),
            (&rows[..2], false, Verdict::NoneSaved),
            (&rows[..2], true, Verdict::AllSaved),
            (&rows[..], false, Verdict::AllSaved),
        ] {
            let receipts = VoiceReceipts::new(100);
            receipts.observe(&snapshot(&[(1, 7)]), &stamp(1));
            let frames = [(None, LEFT), (Some(7), LEFT + 4_800)];
            for (room, at) in &frames[..=usize::from(came_back)] {
                let at = two_bot_core::funnel::format_iso_millis(*at);
                receipts.observe(&voice(100, 1, false, *room), &at);
            }
            let rows: Vec<_> = rows.iter().rev().cloned().collect();
            let report = receipts.compare(10 * MINUTE, |_, _| true, &rows, &[]);
            assert_eq!(report.verdict, verdict, "{rows:?}, {came_back}");
        }
    }

    #[test]
    fn a_lost_move_shows_between_others() {
        let frames = [
            (Some(7), 0),
            (Some(8), 900),
            (Some(9), 1_800),
            (None, 1_900),
        ];
        let (receipts, mut rows) = moves(&frames, 700);
        let all = [Some(30), Some(30), Some(30)];
        assert_eq!(report(&receipts, &rows), (Verdict::AllSaved, all));
        rows.retain(|row| (row.room, row.kind) != (Some(8), VoiceRowKind::Start));
        let lost = [Some(30), Some(25), Some(20)];
        assert_eq!(report(&receipts, &rows), (Verdict::SomeMissing, lost));
    }

    #[test]
    fn a_pair_in_one_room_says_nothing_about_another() {
        let (receipts, rows) = moves(&[(Some(7), 0), (Some(8), 0), (None, 1_900)], 0);
        let numbers = [Some(20), Some(20), Some(10)];
        assert_eq!(report(&receipts, &rows), (Verdict::AllSaved, numbers));
    }

    #[test]
    fn a_row_of_an_uncounted_boundary_hides_no_loss() {
        let receipts = VoiceReceipts::new(100);
        receipts.observe(&snapshot(&[]), &stamp(1));
        let due = 10 * MINUTE - SETTLE_MS;
        let mut rows = Vec::new();
        for member in 1..=5 {
            for (at_ms, room) in [(due - 200, Some(7)), (due - 100, None), (due, Some(7))] {
                let at = two_bot_core::funnel::format_iso_millis(at_ms);
                receipts.observe(&voice(100, member, false, room), &at);
                if at_ms > due - 200 {
                    rows.push(VoiceRow {
                        id: at_ms,
                        member,
                        room: Some(7),
                        at_ms,
                        kind: room.map_or(VoiceRowKind::End(None), |_| VoiceRowKind::Start),
                    });
                }
            }
        }
        let report = receipts.compare(10 * MINUTE, |_, _| true, &rows, &[]);
        let numbers = [report.received, report.saved, report.paired];
        assert_eq!(report.verdict, Verdict::SomeMissing);
        assert_eq!(numbers, [Some(10), Some(5), Some(0)]);
        let report = receipts.compare(11 * MINUTE, |_, at| at < due, &rows, &[]);
        assert_eq!(report.verdict, Verdict::SomeMissing);
        assert_eq!(report.saved, Some(5));
    }

    #[test]
    fn a_row_from_before_the_first_event_hides_no_loss() {
        let leaves = |id: i64, seconds: i64| {
            (1..=5).map(move |member| VoiceRow {
                id: id + member as i64,
                member,
                room: Some(7),
                at_ms: 2 * MINUTE + seconds * 1_000,
                kind: VoiceRowKind::End(None),
            })
        };
        let last_row = |events| LastRows {
            events,
            community_facts: 0,
        };
        for (known, saved, verdict) in [
            (Some(5), false, Verdict::NoneSaved),
            (Some(5), true, Verdict::AllSaved),
            (None, false, Verdict::AllSaved),
        ] {
            let receipts = VoiceReceipts::new(100);
            // It can read more than once before the first event. A read that failed says 0.
            for events in known.into_iter().flat_map(|last| [1, last, 0]) {
                receipts.follow(last_row(events));
            }
            let back: Vec<_> = (1..=5).map(|member| (member, 7)).collect();
            receipts.observe(&snapshot(&back), &stamp(2));
            for member in 1..=5 {
                let at = two_bot_core::funnel::format_iso_millis(2 * MINUTE + 2_000);
                receipts.observe(&voice(100, member, false, None), &at);
            }
            receipts.follow(last_row(100));
            let mut rows: Vec<_> = leaves(0, 0).collect();
            if saved {
                rows.extend(leaves(5, 2));
            }
            let report = receipts.compare(10 * MINUTE, |_, _| true, &rows, &[]);
            assert_eq!(report.verdict, verdict, "{known:?}, {saved}");
            assert_eq!(report.received, Some(5));
        }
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
