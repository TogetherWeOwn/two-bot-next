//! Who has shared enough voice time to be a Member.
//!
//! Only sessions whose start and end were both seen count, so a restart or a reconnect
//! costs a member that session and never invents one. Nothing here knows about roles,
//! storage or Discord.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{voice_time_zone::offset_minutes, Snowflake};

const ZONE: &str = "America/Chicago";
const DAY: i64 = 86_400;

/// The provisional rule: this many minutes on each of [`REQUIRED_DAYS`] dates.
pub const RULE_MINUTES: i64 = 30;
pub const REQUIRED_DAYS: usize = 3;
/// Ascending, and includes [`RULE_MINUTES`].
pub const COMPARED_MINUTES: [i64; 3] = [10, 30, 60];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceRowKind {
    Start,
    /// The start the row itself claims, in milliseconds. `None` when it was not seen.
    End(Option<i64>),
}

/// One saved voice boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceRow {
    pub id: i64,
    pub member: Snowflake,
    /// `None` when the row does not name a room.
    pub room: Option<Snowflake>,
    pub at_ms: i64,
    pub kind: VoiceRowKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceSession {
    pub member: Snowflake,
    pub room: Snowflake,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Why a boundary did not become part of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Unpaired {
    /// A start with no end after it: still in the room, or the end was never saved.
    Open,
    /// An end whose start the bot did not see, as after a restart or a reconnect.
    UnknownStart,
    /// An end that does not match the row before it, or a row that cannot be read.
    Mismatched,
}

#[derive(Debug, Default)]
pub struct PairedVoice {
    pub sessions: Vec<VoiceSession>,
    pub unpaired: Vec<(Snowflake, Unpaired)>,
}

/// Match each end with the start directly before it. A pair counts only when both rows
/// name the same room and the end names that start.
#[must_use]
pub fn pair_sessions(mut rows: Vec<VoiceRow>) -> PairedVoice {
    // A move saves an end and a start at the same instant, in that order.
    rows.sort_unstable_by_key(|row| {
        let start = row.kind == VoiceRowKind::Start;
        (row.member, row.at_ms, start, row.id)
    });
    let mut paired = PairedVoice::default();
    let mut open: Option<VoiceRow> = None;
    for row in rows {
        if let Some(left) = open.take_if(|start| start.member != row.member) {
            paired.unpaired.push((left.member, Unpaired::Open));
        }
        match row.kind {
            VoiceRowKind::Start => {
                if let Some(left) = open.replace(row) {
                    paired.unpaired.push((left.member, Unpaired::Open));
                }
            }
            VoiceRowKind::End(claimed) => {
                let start = open.take();
                let session = start.and_then(|start| {
                    let room = start.room?;
                    (row.room == Some(room)
                        && claimed == Some(start.at_ms)
                        && row.at_ms > start.at_ms)
                        .then_some(VoiceSession {
                            member: row.member,
                            room,
                            start_ms: start.at_ms,
                            end_ms: row.at_ms,
                        })
                });
                match session {
                    Some(session) => paired.sessions.push(session),
                    None => {
                        if start.is_some() {
                            paired.unpaired.push((row.member, Unpaired::Open));
                        }
                        let reason = match claimed {
                            None => Unpaired::UnknownStart,
                            Some(_) => Unpaired::Mismatched,
                        };
                        paired.unpaired.push((row.member, reason));
                    }
                }
            }
        }
    }
    if let Some(left) = open {
        paired.unpaired.push((left.member, Unpaired::Open));
    }
    paired
}

/// Milliseconds of shared voice per Chicago date, for each member.
pub type SharedDays = HashMap<Snowflake, BTreeMap<i64, i64>>;

/// Time each member spent in a room with at least one other member of `sessions`. Pass
/// only sessions of people who count: everyone here is company for everyone else.
/// Overlapping intervals of one member count once.
#[must_use]
pub fn shared_days(sessions: &[VoiceSession], afk_room: Option<Snowflake>) -> SharedDays {
    let mut edges: Vec<(Snowflake, i64, bool, Snowflake)> = sessions
        .iter()
        .filter(|session| Some(session.room) != afk_room && session.end_ms > session.start_ms)
        .flat_map(|s| {
            [
                (s.room, s.start_ms, true, s.member),
                (s.room, s.end_ms, false, s.member),
            ]
        })
        .collect();
    edges.sort_unstable();

    let mut shared: HashMap<Snowflake, Vec<(i64, i64)>> = HashMap::new();
    // Everyone in the room, with the number of their open sessions.
    let mut present: HashMap<Snowflake, u32> = HashMap::new();
    // Since when each present member has had company.
    let mut since: HashMap<Snowflake, i64> = HashMap::new();
    let mut room = None;
    for (at_room, at, entered, member) in edges {
        if room.replace(at_room) != Some(at_room) {
            present.clear();
            since.clear();
        }
        if entered {
            let open = present.entry(member).or_default();
            *open += 1;
            if *open > 1 {
                continue;
            }
            match present.len() {
                1 => {}
                2 => since.extend(present.keys().map(|member| (*member, at))),
                _ => {
                    since.insert(member, at);
                }
            }
            continue;
        }
        let Some(open) = present.get_mut(&member) else {
            continue;
        };
        *open -= 1;
        if *open > 0 {
            continue;
        }
        present.remove(&member);
        let alone = (present.len() == 1).then(|| present.keys().next().copied());
        for member in [Some(member), alone.flatten()].into_iter().flatten() {
            if let Some(from) = since.remove(&member) {
                shared.entry(member).or_default().push((from, at));
            }
        }
    }

    shared
        .into_iter()
        .map(|(member, intervals)| (member, by_chicago_date(union(intervals))))
        .collect()
}

fn union(mut intervals: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    intervals.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn by_chicago_date(intervals: Vec<(i64, i64)>) -> BTreeMap<i64, i64> {
    let mut days = BTreeMap::new();
    for (mut start, end) in intervals {
        while start < end {
            let day =
                (start.div_euclid(1000) + chicago_offset(start.div_euclid(1000))).div_euclid(DAY);
            let until = end.min(chicago_midnight(day + 1) * 1000);
            *days.entry(day).or_default() += until - start;
            start = until;
        }
    }
    days
}

fn chicago_offset(at: i64) -> i64 {
    i64::from(offset_minutes(ZONE, at).expect("Chicago is a known zone")) * 60
}

/// Unix seconds at which the local date `day` begins. Clocks never change at midnight.
fn chicago_midnight(day: i64) -> i64 {
    let near = day * DAY - chicago_offset(day * DAY);
    day * DAY - chicago_offset(near)
}

/// Whether these dates meet the rule at `minutes` per date.
#[must_use]
pub fn qualifies(days: &BTreeMap<i64, i64>, minutes: i64) -> bool {
    let enough = days.values().filter(|ms| **ms >= minutes * 60_000);
    enough.count() >= REQUIRED_DAYS
}

/// The smallest number of people a published figure may describe.
pub const SMALLEST_GROUP: usize = 5;

/// Whether a figure about these many people may be shown.
#[must_use]
pub fn may_show(people: usize) -> bool {
    people == 0 || people >= SMALLEST_GROUP
}

/// What one threshold would have meant for the people compared.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ThresholdCounts {
    pub minutes: i64,
    pub reached: usize,
    pub not_reached: usize,
    /// The same people split by whether they are a Member now. Absent when that is
    /// unknown, or when the split would describe a group that is too small.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_role: Option<RoleCounts>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RoleCounts {
    pub reached_and_member: usize,
    pub reached_not_member: usize,
    pub member_not_reached: usize,
    pub neither: usize,
}

/// Compare the thresholds without describing a group of fewer than
/// [`SMALLEST_GROUP`] people. `None` when not even a total can be shown.
///
/// Every number is a sum over the same separate groups, and each of those has no one or
/// at least [`SMALLEST_GROUP`] people in it. So no subtraction, within a threshold or
/// between two, leads to a smaller group. A threshold is left out until that holds,
/// [`RULE_MINUTES`] last. The split by role goes before the rule's own threshold does.
#[must_use]
pub fn compare_thresholds(
    candidates: &HashSet<Snowflake>,
    days: &SharedDays,
    members: Option<&HashSet<Snowflake>>,
) -> Option<Vec<ThresholdCounts>> {
    let [low, rule, high] = COMPARED_MINUTES;
    let choices: [&[i64]; 4] = [&[low, rule, high], &[low, rule], &[rule, high], &[rule]];
    let splits = [members, None];
    for members in splits.iter().skip(usize::from(members.is_none())) {
        for thresholds in choices {
            // Index: role, then how many of the ascending thresholds were reached.
            let mut groups = [[0_usize; COMPARED_MINUTES.len() + 1]; 2];
            for candidate in candidates {
                let reached = days.get(candidate).map_or(0, |days| {
                    thresholds
                        .iter()
                        .filter(|minutes| qualifies(days, **minutes))
                        .count()
                });
                let member = members.is_some_and(|members| members.contains(candidate));
                groups[usize::from(member)][reached] += 1;
            }
            if !groups.iter().flatten().all(|people| may_show(*people)) {
                continue;
            }
            let split = |role: usize, at: usize| {
                let below: usize = groups[role][..=at].iter().sum();
                (groups[role][at + 1..].iter().sum::<usize>(), below)
            };
            return Some(
                thresholds
                    .iter()
                    .enumerate()
                    .map(|(at, minutes)| {
                        let (other_reached, neither) = split(0, at);
                        let (member_reached, member_not_reached) = split(1, at);
                        ThresholdCounts {
                            minutes: *minutes,
                            reached: other_reached + member_reached,
                            not_reached: neither + member_not_reached,
                            by_role: members.map(|_| RoleCounts {
                                reached_and_member: member_reached,
                                reached_not_member: other_reached,
                                member_not_reached,
                                neither,
                            }),
                        }
                    })
                    .collect(),
            );
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_iso_millis;

    const MINUTE: i64 = 60_000;

    fn at(stamp: &str) -> i64 {
        parse_iso_millis(stamp).unwrap()
    }

    fn session(member: u64, room: u64, start: &str, minutes: i64) -> VoiceSession {
        let start_ms = at(start);
        VoiceSession {
            member,
            room,
            start_ms,
            end_ms: start_ms + minutes * MINUTE,
        }
    }

    fn minutes(days: &SharedDays, member: u64) -> Vec<i64> {
        days.get(&member)
            .map(|days| days.values().map(|ms| ms / MINUTE).collect())
            .unwrap_or_default()
    }

    fn row(id: i64, member: u64, room: u64, at_ms: i64, kind: VoiceRowKind) -> VoiceRow {
        VoiceRow {
            id,
            member,
            room: Some(room),
            at_ms,
            kind,
        }
    }

    #[test]
    fn only_an_end_that_names_the_start_before_it_makes_a_session() {
        use VoiceRowKind::{End, Start};
        let paired = pair_sessions(vec![
            // A move: the end and the next start share an instant. Given out of order.
            row(3, 1, 8, 200, Start),
            row(2, 1, 7, 200, End(Some(100))),
            row(1, 1, 7, 100, Start),
            row(4, 1, 8, 300, End(Some(200))),
            // After a restart the end no longer knows its start.
            row(5, 2, 7, 100, Start),
            row(6, 2, 7, 200, End(None)),
            // The end of the first visit is missing.
            row(7, 3, 7, 100, Start),
            row(8, 3, 7, 200, Start),
            row(9, 3, 7, 300, End(Some(200))),
            // A different room, a different start, no length, no start at all.
            row(10, 4, 7, 100, Start),
            row(11, 4, 8, 200, End(Some(100))),
            row(12, 5, 7, 100, Start),
            row(13, 5, 7, 200, End(Some(99))),
            row(14, 6, 7, 100, Start),
            row(15, 6, 7, 100, End(Some(100))),
            row(16, 7, 7, 100, End(Some(50))),
            // Still in the room.
            row(17, 8, 7, 100, Start),
        ]);
        let sessions: Vec<_> = paired
            .sessions
            .iter()
            .map(|s| (s.member, s.room, s.start_ms, s.end_ms))
            .collect();
        assert_eq!(
            sessions,
            [(1, 7, 100, 200), (1, 8, 200, 300), (3, 7, 200, 300)]
        );
        use Unpaired::{Mismatched, Open, UnknownStart};
        assert_eq!(
            paired.unpaired,
            [
                (2, Open),
                (2, UnknownStart),
                (3, Open),
                (4, Open),
                (4, Mismatched),
                (5, Open),
                (5, Mismatched),
                (6, Mismatched),
                (6, Open),
                (7, Mismatched),
                (8, Open),
            ]
        );
    }

    #[test]
    fn shared_time_needs_company_in_the_same_room_and_counts_once() {
        let days = shared_days(
            &[
                // 1 is alone for 10 minutes, then with 2, then with 2 and 3, then with 3.
                session(1, 7, "2026-12-01T18:00:00Z", 60),
                session(2, 7, "2026-12-01T18:10:00Z", 20),
                session(3, 7, "2026-12-01T18:20:00Z", 30),
                // Overlapping copies of one visit are not company and are not extra time.
                session(1, 7, "2026-12-01T18:05:00Z", 20),
                session(9, 8, "2026-12-01T18:00:00Z", 60),
                session(9, 8, "2026-12-01T18:10:00Z", 60),
                // The AFK room.
                session(4, 6, "2026-12-01T18:00:00Z", 60),
                session(5, 6, "2026-12-01T18:00:00Z", 60),
                // One leaves as the other arrives.
                session(6, 9, "2026-12-01T18:00:00Z", 30),
                session(7, 9, "2026-12-01T18:30:00Z", 30),
            ],
            Some(6),
        );
        assert_eq!(minutes(&days, 1), [40]);
        assert_eq!(minutes(&days, 2), [20]);
        assert_eq!(minutes(&days, 3), [30]);
        assert_eq!(days.len(), 3, "{days:?}");
    }

    #[test]
    fn a_night_is_split_at_chicago_midnight_on_both_clock_changes() {
        for (start, length, expected) in [
            // 23:30 CST to 00:45 CST.
            ("2026-12-02T05:30:00Z", 75, vec![30, 45]),
            // 23:30 CDT to 00:45 CDT.
            ("2026-07-02T04:30:00Z", 75, vec![30, 45]),
            // 2026-03-08 has 23 hours. From 23:30 the night before to 00:30 the day after.
            ("2026-03-08T05:30:00Z", 24 * 60, vec![30, 23 * 60, 30]),
            // 2026-11-01 has 25.
            ("2026-11-01T04:30:00Z", 26 * 60, vec![30, 25 * 60, 30]),
        ] {
            let days = shared_days(
                &[session(1, 7, start, length), session(2, 7, start, length)],
                None,
            );
            assert_eq!(minutes(&days, 1), expected, "{start}");
        }
    }

    #[test]
    fn the_rule_needs_enough_minutes_on_three_different_dates() {
        let days = |list: &[i64]| -> BTreeMap<i64, i64> {
            (0..).zip(list.iter().map(|m| m * MINUTE)).collect()
        };
        assert!(qualifies(&days(&[30, 30, 30]), RULE_MINUTES));
        assert!(!qualifies(&days(&[300, 300]), RULE_MINUTES));
        assert!(!qualifies(&days(&[30, 30, 29]), RULE_MINUTES));
        assert!(!qualifies(&days(&[30, 30, 30]), 60));
        // Two visits on one date add up.
        let visits = |day: &str| {
            [("18:00:00Z", 15), ("20:00:00Z", 15)].map(|(clock, length)| {
                let start = format!("2026-12-{day}T{clock}");
                [session(1, 7, &start, length), session(2, 7, &start, length)]
            })
        };
        let sessions: Vec<_> = ["01", "05", "20"]
            .into_iter()
            .flat_map(visits)
            .flatten()
            .collect();
        let days = shared_days(&sessions, None);
        assert!(qualifies(&days[&1], RULE_MINUTES));
    }

    /// `groups`: people, minutes on each of three dates, and whether they are a Member.
    fn compared(groups: &[(usize, i64, bool)], known: bool) -> Option<Vec<ThresholdCounts>> {
        let mut candidates = HashSet::new();
        let mut members = HashSet::new();
        let mut days = SharedDays::new();
        for (people, minutes, member) in groups {
            for _ in 0..*people {
                let id = candidates.len() as u64 + 1;
                candidates.insert(id);
                if *member {
                    members.insert(id);
                }
                days.insert(id, (0..3).map(|day| (day, minutes * MINUTE)).collect());
            }
        }
        compare_thresholds(&candidates, &days, known.then_some(&members))
    }

    #[test]
    fn thresholds_are_compared_by_role() {
        let counts = compared(
            &[
                (50, 0, false),
                (6, 15, false),
                (7, 45, false),
                (8, 90, false),
                (9, 90, true),
                (5, 0, true),
            ],
            true,
        )
        .unwrap();
        let shown: Vec<_> = counts
            .iter()
            .map(|c| {
                let r = c.by_role.as_ref().unwrap();
                (
                    (c.minutes, c.reached, c.not_reached),
                    [
                        r.reached_and_member,
                        r.reached_not_member,
                        r.member_not_reached,
                        r.neither,
                    ],
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ((10, 30, 55), [9, 21, 5, 50]),
                ((30, 24, 61), [9, 15, 5, 56]),
                ((60, 17, 68), [9, 8, 5, 63]),
            ]
        );
    }

    #[test]
    fn no_shown_number_or_difference_describes_one_to_four_people() {
        let sizes = [0, 1, 4, 5, 9];
        let mut shown = 0;
        for a in sizes {
            for b in sizes {
                for c in sizes {
                    for d in sizes {
                        for e in sizes {
                            let groups = [
                                (20, 0, false),
                                (a, 15, false),
                                (b, 45, false),
                                (c, 90, false),
                                (d, 0, true),
                                (e, 90, true),
                            ];
                            for known in [false, true] {
                                let Some(counts) = compared(&groups, known) else {
                                    continue;
                                };
                                shown += 1;
                                assert!(counts.iter().any(|c| c.minutes == RULE_MINUTES));
                                let mut columns = vec![Vec::new(); 6];
                                for c in &counts {
                                    columns[0].push(c.reached);
                                    columns[1].push(c.not_reached);
                                    if let Some(r) = &c.by_role {
                                        columns[2].push(r.reached_and_member);
                                        columns[3].push(r.reached_not_member);
                                        columns[4].push(r.member_not_reached);
                                        columns[5].push(r.neither);
                                    }
                                }
                                for column in columns {
                                    for (i, left) in column.iter().enumerate() {
                                        assert!(may_show(*left), "{groups:?} {counts:?}");
                                        for right in &column[i + 1..] {
                                            assert!(
                                                may_show(left.abs_diff(*right)),
                                                "{groups:?} {counts:?}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(shown > 1000, "{shown}");
        assert_eq!(compared(&[(4, 0, false)], true), None);
        assert_eq!(compared(&[(20, 0, false), (3, 90, false)], true), None);
    }
}
