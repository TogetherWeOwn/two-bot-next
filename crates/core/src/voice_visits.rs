//! Finds the start or end of a voice visit that another process stored already.
//!
//! A deploy stops the old bot before it starts the new one. But if somebody starts a second
//! bot by hand, two processes get the same voice frames. A frame has no time and no event ID,
//! so each process stamps it on receipt. The writers of `events` and `community_facts`
//! therefore compare each half with the member's stored halves before they insert it. That
//! compares receipt times. It is not a unique key.
//!
//! What Discord does and does not promise:
//!
//! - A frame can reach a process never, once or many times, whatever another process gets:
//!   <https://docs.discord.com/developers/reference#consistency>.
//! - `GUILD_MEMBER_ADD` can come for someone who was a member already:
//!   <https://docs.discord.com/developers/events/gateway-events#guild-member-add>.
//! - No page says when the `session_id` of a voice state changes, so nothing here uses it.
//! - No page says that a new session gets no frame from before it. This module assumes it.
//!   So the rows that a process reads before it asks for a session are older than
//!   everything that the session gets.
//!
//! A duration is only ever the time between two stamps of one process that saw the member
//! the whole time.
//!
//! Some histories give a process the same input, so one of them gets the wrong rows:
//!
//! - A visit shorter than the delay between two processes looks like a quick return. Both
//!   are kept, so that visit can be stored twice.
//! - Two starts within [`RECEIPT_SKEW_MS`] of each other count as one join, unless the order
//!   of the rows, a frame or a snapshot shows a leave between them.
//! - A leave within [`RECEIPT_SKEW_MS`] of a stored one counts as a copy, if this process
//!   knows only from its snapshot that the member was back.
//! - The first frame before any snapshot can be a mute or a return. An open visit in that
//!   channel goes on, without a duration.
//! - A process that resumes takes the room of a member from their last row. A snapshot of
//!   the process before can have shown another room. Then the end is stored in the wrong
//!   room or not at all, and the Member count says `unclear`.
//!
//! While Discord sends frames to the older process only, that one writes them to `events`. It
//! stops [`RECEIPT_SKEW_MS`] after the first list of the newer one, which gets every frame
//! after that list.

use serde::{Deserialize, Serialize};

/// How far apart two running processes can stamp one frame.
pub const RECEIPT_SKEW_MS: i64 = 5_000;

const SEEN: &str = "seen";

/// What the process of a new half saw before it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    /// Its last complete snapshot of who is in voice. A join has it only if the
    /// member was not in that channel then, or was seen leaving it since.
    pub snapshot_ms: Option<i64>,
    /// The last leave of this member from the same channel.
    pub leave: Option<SeenLeave>,
    /// When a frame last said that the member is in no channel, and the process
    /// did not know which one they left. So it stored no leave.
    pub absent_ms: Option<i64>,
    /// The leave is a move to another channel.
    pub moves: bool,
    /// The start is the first frame of the member since READY or an outage, and no
    /// snapshot came before it. So it can be a mute, or a return that nobody saw.
    pub can_be_mute: bool,
    /// What was stored before it asked for a session. For a start, the one in
    /// which it saw that the member was not in this channel. For an end without
    /// a start, the one in which it last saw the member.
    pub before_session: LastRows,
    /// What was stored before it asked for the session that sent the start. An
    /// end that knows that start has it too.
    pub before_start: LastRows,
    /// Another bot ran next to this one and saved until this one had its snapshot. So it
    /// has stored a leave from shortly before that. The writer of `events` sets it.
    pub other_bot_saved: bool,
}

/// The last row of each table before a process asked Discord for a new session.
/// The default proves nothing. Rows are only added, so the greater one is later.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LastRows {
    pub events: i64,
    pub community_facts: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenLeave {
    /// `None` when the process did not know the start of that visit.
    pub started_ms: Option<i64>,
    pub ended_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceHalf {
    Start,
    /// `started_ms` is the start the end was measured from, `None` when the
    /// process never saw it.
    End {
        started_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHalf {
    /// `None` for a half of the same commit.
    pub id: Option<i64>,
    /// Names the visit in `community_facts`. Empty in `events`.
    pub session_key: String,
    /// The `source` column: `channel:<id>`.
    pub channel: String,
    pub at_ms: i64,
    pub half: VoiceHalf,
}

/// What to do with a half that is about to be stored. `start` and `end` index
/// the history, see [`VoiceHistory::get`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisitMatch {
    /// Nothing stored covers it: insert it as it is.
    New,
    /// The visit already has this half: drop it.
    Repeat,
    /// The first end of a stored visit: insert it, and let it name that start.
    EndOf { start: usize },
    /// The same, but nobody knows whether the member stayed since that start:
    /// insert it without a start.
    LooseEnd,
    /// The visit already has an end, but from a process that never saw the
    /// start: give that stored `end` the start and the duration of this one, and
    /// drop this one. `start` is the stored start, `None` when only this end
    /// knows it.
    Measures {
        end: usize,
        start: Option<usize>,
        started_ms: i64,
    },
    /// The end of a visit whose start was taken for another one: insert a
    /// start at `started_ms`, then this end, which names it.
    Both { started_ms: i64 },
}

#[derive(Debug)]
struct Visit {
    start: usize,
    started_ms: i64,
    end: Option<usize>,
}

/// One member's stored halves, in the order of their row IDs.
#[derive(Debug, Clone, Default)]
pub struct VoiceHistory {
    halves: Vec<StoredHalf>,
    /// How many of them were stored before [`Seen::before_session`] was read.
    older: usize,
    /// The same for [`Seen::before_start`].
    before_start: usize,
    /// [`Seen::leave`], and its row.
    last_leave: Option<(usize, SeenLeave)>,
    /// A frame of this session showed the member in no channel, and no process
    /// stored that leave.
    is_absence_unstored: bool,
    /// The time of the end to place, unless [`Seen::leave`] has it too. A stored end with this
    /// time is the same one, sent again, and not that earlier leave.
    this_end_ms: Option<i64>,
}

impl VoiceHistory {
    #[must_use]
    pub fn new(halves: Vec<StoredHalf>) -> Self {
        Self {
            halves,
            ..Self::default()
        }
    }

    pub fn push(&mut self, half: StoredHalf) {
        self.halves.push(half);
    }

    #[must_use]
    pub fn get(&self, index: usize) -> &StoredHalf {
        &self.halves[index]
    }

    /// `last_row` takes the entry of this table.
    #[must_use]
    pub fn place(
        &mut self,
        channel: &str,
        at_ms: i64,
        half: VoiceHalf,
        seen: Seen,
        last_row: fn(LastRows) -> i64,
    ) -> VisitMatch {
        let stored_before =
            |rows| (self.halves).partition_point(|h| h.id.is_some_and(|id| id <= last_row(rows)));
        (self.older, self.before_start) = (
            stored_before(seen.before_session),
            stored_before(seen.before_start),
        );
        let is_time_of_leave = seen.leave.is_some_and(|leave| leave.ended_ms == at_ms);
        self.this_end_ms = (half != VoiceHalf::Start && !is_time_of_leave).then_some(at_ms);
        let leave = (seen.leave).and_then(|leave| self.stored_leave(channel, leave));
        self.last_leave = leave.zip(seen.leave);
        let absence = seen.absent_ms.and_then(|at_ms| self.stored_absence(at_ms));
        self.is_absence_unstored = seen.absent_ms.is_some()
            && absence.is_none()
            && seen.before_session == seen.before_start;
        let stamp = |row: Option<usize>, own_ms| row.map_or(own_ms, |row| self.get(row).at_ms);
        let absent_ms = seen.absent_ms.map(|own_ms| stamp(absence, own_ms));
        let out_ms = absent_ms.unwrap_or(i64::MIN);
        let snapshot_ms = seen.snapshot_ms.max(absent_ms).unwrap_or(i64::MIN);
        let left_ms = (seen.leave)
            .map(|own| stamp(leave, own.ended_ms))
            .max(absent_ms)
            .unwrap_or(i64::MIN);
        match half {
            VoiceHalf::Start => {
                let last_ms = snapshot_ms.max(left_ms);
                let absent_ms = (last_ms > i64::MIN && !seen.can_be_mute).then_some(last_ms);
                // Without a stored leave, a stored start from before the snapshot is this one.
                let open_since_ms = if seen.other_bot_saved {
                    out_ms
                } else {
                    snapshot_ms
                };
                self.place_start(channel, at_ms, open_since_ms, left_ms, absent_ms)
            }
            VoiceHalf::End {
                started_ms: Some(started_ms),
            } => {
                let found = self.place_visit(channel, started_ms, at_ms);
                let is_own = |start: usize| self.get(start).at_ms == started_ms;
                match found {
                    _ if !seen.can_be_mute => found,
                    VisitMatch::EndOf { start } if !is_own(start) => VisitMatch::LooseEnd,
                    VisitMatch::Measures { start, .. } if !start.is_some_and(is_own) => {
                        VisitMatch::Repeat
                    }
                    _ => found,
                }
            }
            VoiceHalf::End { started_ms: None } => {
                self.place_end_without_start(channel, at_ms, snapshot_ms, left_ms, seen.moves)
            }
        }
    }

    /// `events` keeps the end of [`VisitMatch::Measures`] without a start. This process
    /// measured it, so here it gets that start again.
    fn stored_leave(&mut self, channel: &str, leave: SeenLeave) -> Option<usize> {
        let distance = |(_, at_ms, _): &(usize, i64, _)| (at_ms - leave.ended_ms).abs();
        let known = self.rows_of_leave(channel, leave).min_by_key(distance);
        let known_row = known.map(|(row, ..)| row);
        let Some(own_ms) = leave.started_ms else {
            return known_row;
        };
        let start_ms = (self.halves.iter())
            .filter(|h| h.half == VoiceHalf::Start && h.channel == channel)
            .map(|h| h.at_ms)
            .filter(|at_ms| near(*at_ms, own_ms))
            .min_by_key(|at_ms| (at_ms - own_ms).abs());
        if known.is_some_and(|(.., from_ms)| start_ms.is_none() || from_ms == start_ms) {
            return known_row;
        }
        let started_ms = start_ms.unwrap_or(own_ms);
        let without_a_start = self
            .ends_but_this(channel)
            .filter(|(_, at_ms, from_ms)| from_ms.is_none() && started_ms < *at_ms)
            .filter(|(_, at_ms, _)| near(*at_ms, leave.ended_ms))
            .min_by_key(distance);
        let Some((row, ..)) = without_a_start else {
            return known_row;
        };
        self.halves[row].half = VoiceHalf::End {
            started_ms: Some(started_ms),
        };
        Some(row)
    }

    fn rows_of_leave<'a>(
        &'a self,
        channel: &'a str,
        leave: SeenLeave,
    ) -> impl Iterator<Item = (usize, i64, Option<i64>)> + 'a {
        let same_visit = move |from_ms: Option<i64>| match (leave.started_ms, from_ms) {
            (Some(started_ms), Some(from_ms)) => near(started_ms, from_ms),
            (Some(_), None) => false,
            (None, _) => true,
        };
        self.ends_but_this(channel)
            .filter(move |(_, at_ms, from_ms)| near(*at_ms, leave.ended_ms) && same_visit(*from_ms))
    }

    fn ends_but_this<'a>(
        &'a self,
        channel: &'a str,
    ) -> impl Iterator<Item = (usize, i64, Option<i64>)> + 'a {
        self.ends(channel)
            .filter(|(_, at_ms, _)| Some(*at_ms) != self.this_end_ms)
    }

    /// That frame can be a late copy of a leave from any channel, but not of a move.
    fn stored_absence(&self, absent_ms: i64) -> Option<usize> {
        (0..)
            .zip(&self.halves)
            .skip(self.older)
            .filter(|(_, h)| h.half != VoiceHalf::Start && near(h.at_ms, absent_ms))
            .filter(|(_, h)| !self.is_move(h))
            .min_by_key(|(_, h)| (h.at_ms - absent_ms).abs())
            .map(|(row, _)| row)
    }

    fn is_move(&self, end: &StoredHalf) -> bool {
        self.halves
            .iter()
            .any(|h| h.half == VoiceHalf::Start && h.at_ms == end.at_ms && h.channel != end.channel)
    }

    /// This process saw the member in the channel after `left_ms`.
    fn place_end_without_start(
        &self,
        channel: &str,
        at_ms: i64,
        snapshot_ms: i64,
        left_ms: i64,
        moves: bool,
    ) -> VisitMatch {
        let was_back = |ended_ms: i64| {
            ended_ms < snapshot_ms
                && (self.visits(channel).iter())
                    .any(|visit| ended_ms < visit.started_ms && visit.started_ms <= at_ms)
        };
        if self.ends_of_session(channel).any(|(end, ended_ms, _)| {
            near(ended_ms, at_ms)
                && left_ms < ended_ms
                && !was_back(ended_ms)
                && (moves || !self.is_move(self.get(end)))
        }) {
            VisitMatch::Repeat
        } else {
            VisitMatch::New
        }
    }

    /// `absent_ms` is when this process last saw the member out of the channel, if
    /// no gap came after that.
    fn place_start(
        &self,
        channel: &str,
        at_ms: i64,
        snapshot_ms: i64,
        left_ms: i64,
        absent_ms: Option<i64>,
    ) -> VisitMatch {
        let was_open = |visit: &Visit| {
            let is_last = !self.has_start_after(visit.started_ms, at_ms);
            let Some(index) = visit.end else {
                return is_last && !self.is_absence_unstored;
            };
            let end = self.get(index);
            let is_before_end = at_ms < end.at_ms && index >= self.before_start;
            // An end that knows no start can belong to an earlier visit. The leave decides.
            left_ms < end.at_ms && (is_before_end || (!is_measured(end) && is_last))
        };
        if self
            .visits_that_can_start_at(channel, at_ms)
            .iter()
            .filter(|visit| !self.is_last_visit(visit, at_ms, None))
            .filter(|visit| {
                !absent_ms.is_some_and(|ms| self.is_after_another(visit, channel, ms, at_ms))
            })
            .any(|visit| snapshot_ms <= visit.started_ms && was_open(visit))
        {
            VisitMatch::Repeat
        } else {
            VisitMatch::New
        }
    }

    fn place_visit(&self, channel: &str, started_ms: i64, ended_ms: i64) -> VisitMatch {
        let visits = self.visits_that_can_start_at(channel, started_ms);
        let started_before_the_end: Vec<_> = visits
            .iter()
            .filter(|visit| visit.started_ms < ended_ms || visit.started_ms == started_ms)
            .filter(|visit| visit.end.is_none_or(|end| end >= self.before_start))
            .filter(|visit| !self.is_last_visit(visit, started_ms, Some(ended_ms)))
            .collect();
        for visit in &started_before_the_end {
            let Some(index) = visit.end else {
                if self.has_start_after(visit.started_ms, started_ms) {
                    continue;
                }
                return VisitMatch::EndOf { start: visit.start };
            };
            let end = self.get(index);
            if started_ms <= end.at_ms && near(end.at_ms, ended_ms) {
                return if is_measured(end) {
                    VisitMatch::Repeat
                } else {
                    VisitMatch::Measures {
                        end: index,
                        start: Some(visit.start),
                        started_ms: visit.started_ms,
                    }
                };
            }
        }
        for visit in &started_before_the_end {
            let went_on = visit.end.map(|end| self.get(end)).is_some_and(|end| {
                !is_measured(end) && started_ms <= end.at_ms && near(visit.started_ms, started_ms)
            });
            if went_on {
                return VisitMatch::EndOf { start: visit.start };
            }
        }
        if visits.is_empty() {
            return self.place_end_without_stored_start(channel, started_ms, ended_ms);
        }
        // The key of a start is its member, channel and time, so this one needs
        // a time of its own.
        let free_ms = (0..=started_ms)
            .rev()
            .find(|at_ms| {
                !self
                    .halves
                    .iter()
                    .any(|h| h.half == VoiceHalf::Start && h.at_ms == *at_ms)
            })
            .unwrap_or(started_ms);
        VisitMatch::Both {
            started_ms: free_ms,
        }
    }

    /// The start can be missing on purpose, after an opt-out for example, so
    /// this never brings one back.
    fn place_end_without_stored_start(
        &self,
        channel: &str,
        started_ms: i64,
        ended_ms: i64,
    ) -> VisitMatch {
        for (end, at_ms, measured_from) in self.ends_of_session(channel) {
            if !near(at_ms, ended_ms) || end < self.before_start {
                continue;
            }
            match measured_from {
                Some(from_ms) if near(from_ms, started_ms) => return VisitMatch::Repeat,
                None if at_ms > started_ms => {
                    return VisitMatch::Measures {
                        end,
                        start: None,
                        started_ms,
                    }
                }
                _ => {}
            }
        }
        VisitMatch::New
    }

    /// Whether another process stored the end of one more visit before this one, and did not
    /// know its start. This process saw the member out of the channel at `absent_ms`, long
    /// before that end, so the join at `at_ms` is that start.
    fn is_after_another(&self, visit: &Visit, channel: &str, absent_ms: i64, at_ms: i64) -> bool {
        self.ends_of_session(channel)
            .any(|(end, ended_ms, measured_from)| {
                end < visit.start
                    && measured_from.is_none()
                    && absent_ms + RECEIPT_SKEW_MS < ended_ms
                    && at_ms < ended_ms
            })
    }

    /// Whether a stored visit is the last one that this process saw, and not the new one. It
    /// is, if its end is the only row that can be that leave. An open visit from before that
    /// leave is an old one too, because a process stores in order. With both starts known the
    /// nearer visit counts, because that process can have missed the whole visit.
    fn is_last_visit(&self, visit: &Visit, started_ms: i64, ended_ms: Option<i64>) -> bool {
        let is_before = |row: usize| visit.start < row || visit.end == Some(row);
        let Some((row, last)) = self.last_leave.filter(|(row, _)| is_before(*row)) else {
            return false;
        };
        let channel = &self.get(row).channel;
        if visit.end == Some(row) && self.rows_of_leave(channel, last).count() == 1 {
            return true;
        }
        let end = visit.end.map(|end| self.get(end).at_ms);
        let Some(last_started_ms) = last.started_ms else {
            return end.is_none();
        };
        let gap = |from: i64, to: i64| {
            (visit.started_ms - from).abs() + end.map_or(0, |end| (end - to).abs())
        };
        gap(last_started_ms, last.ended_ms)
            < gap(started_ms, ended_ms.or(end).unwrap_or(started_ms))
    }

    fn visits_that_can_start_at(&self, channel: &str, at_ms: i64) -> Vec<Visit> {
        let mut visits = self.visits(channel);
        visits.retain(|visit| near(visit.started_ms, at_ms));
        visits.sort_by_key(|visit| (visit.started_ms - at_ms).abs());
        visits
    }

    fn visits(&self, channel: &str) -> Vec<Visit> {
        let mut visits: Vec<Visit> = (0..)
            .zip(&self.halves)
            .skip(self.older)
            .filter(|(_, h)| h.half == VoiceHalf::Start && h.channel == channel)
            .map(|(start, h)| Visit {
                start,
                started_ms: h.at_ms,
                end: None,
            })
            .collect();
        for (end, _, measured_from) in self.ends_of_session(channel) {
            if let Some(visit) = visits
                .iter_mut()
                .find(|visit| Some(visit.started_ms) == measured_from)
            {
                visit.end = Some(end);
            }
        }
        // Two halves with one stamp are in the order of their rows.
        for (end, at_ms, measured_from) in self.ends_of_session(channel) {
            if measured_from.is_some() {
                continue;
            }
            let is_before = |start| end < self.before_start && self.before_start <= start;
            let last = visits
                .iter_mut()
                .filter(|visit| (visit.started_ms, visit.start) < (at_ms, end))
                .filter(|visit| !is_before(visit.start))
                .max_by_key(|visit| visit.started_ms);
            if let Some(visit) = last {
                visit.end.get_or_insert(end);
            }
        }
        visits
    }

    /// The index and time of each stored end, and the start it was measured
    /// from.
    fn ends<'a>(
        &'a self,
        channel: &'a str,
    ) -> impl Iterator<Item = (usize, i64, Option<i64>)> + 'a {
        (0..)
            .zip(&self.halves)
            .filter_map(move |(index, h)| match h.half {
                VoiceHalf::End { started_ms } if h.channel == channel => {
                    Some((index, h.at_ms, started_ms))
                }
                _ => None,
            })
    }

    fn ends_of_session<'a>(
        &'a self,
        channel: &'a str,
    ) -> impl Iterator<Item = (usize, i64, Option<i64>)> + 'a {
        self.ends(channel).filter(|(end, ..)| *end >= self.older)
    }

    fn has_start_after(&self, from_ms: i64, to_ms: i64) -> bool {
        self.halves
            .iter()
            .any(|h| h.half == VoiceHalf::Start && from_ms < h.at_ms && h.at_ms <= to_ms)
    }
}

fn is_measured(end: &StoredHalf) -> bool {
    end.half != VoiceHalf::End { started_ms: None }
}

fn near(a_ms: i64, b_ms: i64) -> bool {
    (a_ms - b_ms).abs() <= RECEIPT_SKEW_MS
}

/// The key in `community_facts` of an end that knows no start.
pub(crate) fn loose_end_key(guild: &str, member: &str, ended_at: &str, channel: &str) -> String {
    format!("{guild}:{member}:unknown-start:{ended_at}:{channel}")
}

/// The oldest stored half that [`VoiceHistory::place`] can need for this one.
#[must_use]
pub fn history_from_ms(at_ms: i64, half: VoiceHalf, seen: Seen) -> i64 {
    let started_ms = match half {
        VoiceHalf::End { started_ms } => started_ms,
        VoiceHalf::Start => None,
    };
    // An older leave is too far away to be mistaken for a new one, even if two
    // processes stamped them in opposite directions.
    let left_ms = [seen.leave.map(|leave| leave.ended_ms), seen.absent_ms]
        .map(|left_ms| Some(left_ms?.max(at_ms - 2 * RECEIPT_SKEW_MS)));
    let oldest_ms = std::iter::once(started_ms)
        .chain(left_ms)
        .flatten()
        .fold(at_ms, i64::min);
    oldest_ms - RECEIPT_SKEW_MS
}

/// Tell the writers what the process of a new half saw before it. The stored
/// rows have no room for it, so [`take_seen`] takes it off again.
#[must_use]
pub fn mark_seen(metadata: Option<serde_json::Value>, seen: Seen) -> Option<serde_json::Value> {
    if seen == Seen::default() {
        return metadata;
    }
    let mut metadata = metadata.unwrap_or_else(|| serde_json::json!({}));
    metadata[SEEN] = serde_json::json!(seen);
    Some(metadata)
}

pub fn take_seen(metadata: &mut Option<serde_json::Value>) -> Seen {
    let fields = metadata.as_mut().and_then(serde_json::Value::as_object_mut);
    let Some((seen, is_empty)) = fields.and_then(|f| Some((f.remove(SEEN)?, f.is_empty()))) else {
        return Seen::default();
    };
    if is_empty {
        *metadata = None;
    }
    serde_json::from_value(seen).unwrap_or_default()
}

#[must_use]
pub fn voice_end(metadata: Option<&serde_json::Value>) -> VoiceHalf {
    VoiceHalf::End {
        started_ms: measured_start_ms(metadata),
    }
}

/// The start an end row was measured from. A row that says the start is
/// unknown, or that has no readable start, gives `None`.
fn measured_start_ms(metadata: Option<&serde_json::Value>) -> Option<i64> {
    let metadata = metadata?;
    if metadata.get("startKnown")?.as_bool()? {
        crate::parse_iso_millis(metadata.get("startedAt")?.as_str()?)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "channel:10";
    const B: &str = "channel:11";
    const LONG: i64 = 2 * RECEIPT_SKEW_MS;

    /// The first row ID is 1.
    struct Table(VoiceHistory);

    impl Table {
        /// `(start, end)` of visits in channel A.
        fn new(visits: &[(i64, Option<i64>)]) -> Self {
            let mut table = Self(VoiceHistory::new(Vec::new()));
            for (started_ms, ended_ms) in visits {
                table.push(A, *started_ms, VoiceHalf::Start);
                if let Some(ended_ms) = ended_ms {
                    table.push(A, *ended_ms, measured_from(*started_ms));
                }
            }
            table
        }

        fn push(&mut self, channel: &str, at_ms: i64, half: VoiceHalf) {
            let id = 1 + i64::try_from(self.0.halves.len()).unwrap();
            self.0.push(StoredHalf {
                id: Some(id),
                session_key: String::new(),
                channel: channel.to_owned(),
                at_ms,
                half,
            });
        }

        fn store(&mut self, channel: &str, at_ms: i64, half: VoiceHalf) -> VisitMatch {
            self.store_after(Seen::default(), channel, at_ms, half)
        }

        fn store_after(
            &mut self,
            seen: Seen,
            channel: &str,
            at_ms: i64,
            half: VoiceHalf,
        ) -> VisitMatch {
            let found = (self.0).place(channel, at_ms, half, seen, |rows| rows.events);
            match found {
                VisitMatch::New => self.push(channel, at_ms, half),
                VisitMatch::Repeat => {}
                VisitMatch::LooseEnd => self.push(channel, at_ms, UNKNOWN),
                VisitMatch::EndOf { start } => {
                    self.push(channel, at_ms, measured_from(self.0.get(start).at_ms));
                }
                VisitMatch::Measures {
                    end, started_ms, ..
                } => self.0.halves[end].half = measured_from(started_ms),
                VisitMatch::Both { started_ms } => {
                    self.push(channel, started_ms, VoiceHalf::Start);
                    self.push(channel, at_ms, measured_from(started_ms));
                }
            }
            found
        }

        /// `(start, end)` of each stored visit, and the ends without a start.
        fn visits(&self) -> (Vec<(i64, Option<i64>)>, Vec<i64>) {
            let all = VoiceHistory::new(self.0.halves.clone());
            let mut ends: Vec<_> = [A, B].iter().flat_map(|c| all.ends(c)).collect();
            let starts = all.halves.iter().filter(|h| h.half == VoiceHalf::Start);
            let visits = starts
                .map(|start| {
                    let end = ends.iter().position(|end| end.2 == Some(start.at_ms));
                    (start.at_ms, end.map(|index| ends.remove(index).1))
                })
                .collect();
            (visits, ends.into_iter().map(|end| end.1).collect())
        }
    }

    fn measured_from(started_ms: i64) -> VoiceHalf {
        VoiceHalf::End {
            started_ms: Some(started_ms),
        }
    }

    const UNKNOWN: VoiceHalf = VoiceHalf::End { started_ms: None };

    fn snapshot(at_ms: impl Into<Option<i64>>) -> Seen {
        Seen {
            snapshot_ms: at_ms.into(),
            ..Seen::default()
        }
    }

    fn leave(started_ms: impl Into<Option<i64>>, ended_ms: i64) -> Seen {
        let started_ms = started_ms.into();
        Seen {
            leave: Some(SeenLeave {
                started_ms,
                ended_ms,
            }),
            ..Seen::default()
        }
    }

    #[test]
    fn a_visit_that_no_other_process_stored_is_kept() {
        let mut table = Table::new(&[(300, Some(400))]);
        let join = table.store(A, 500, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::New);
        let leave = table.store(A, 61_500, measured_from(500));
        assert_eq!(leave, VisitMatch::EndOf { start: 2 });
    }

    #[test]
    fn a_later_start_ends_a_visit_with_an_end_that_knows_no_start() {
        for (between, found) in [
            (None, VisitMatch::Repeat),
            (Some(A), VisitMatch::New),
            (Some(B), VisitMatch::New),
        ] {
            let mut table = Table::new(&[(0, None)]);
            table.push(A, 1_500, UNKNOWN);
            if let Some(channel) = between {
                table.push(channel, 1_550, VoiceHalf::Start);
                table.push(channel, 1_950, measured_from(1_550));
            }
            assert_eq!(table.store(A, 3_450, VoiceHalf::Start), found);
        }
    }

    #[test]
    fn a_leave_tells_what_a_join_cannot() {
        for (ended_ms, found, stored) in [
            (405, VisitMatch::Repeat, vec![(300, Some(400))]),
            (
                61_350,
                VisitMatch::Both { started_ms: 350 },
                vec![(300, Some(400)), (350, Some(61_350))],
            ),
        ] {
            let mut table = Table::new(&[(300, None)]);
            let join = table.store(A, 350, VoiceHalf::Start);
            assert_eq!(join, VisitMatch::Repeat);
            table.store(A, 400, measured_from(300));
            let leave = table.store(A, ended_ms, measured_from(350));
            assert_eq!(leave, found);
            assert_eq!(table.visits(), (stored, vec![]));
        }
    }

    #[test]
    fn a_short_return_is_kept_when_the_leave_is_stored_after_its_join() {
        let mut table = Table::new(&[(300, None)]);
        let join = table.store(A, 500, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::Repeat);
        table.store(A, 400, measured_from(300));
        let leave = table.store(A, 600, measured_from(500));
        assert_eq!(leave, VisitMatch::Both { started_ms: 500 });
        let stored = vec![(300, Some(400)), (500, Some(600))];
        assert_eq!(table.visits(), (stored, vec![]));
    }

    /// Two rows cannot share one start, so the return gets one next to it.
    #[test]
    fn a_return_keeps_its_time_when_its_start_is_taken() {
        let mut table = Table::new(&[(200, None)]);
        assert_eq!(table.store(A, 300, VoiceHalf::Start), VisitMatch::Repeat);
        let leave = table.store(A, 400, measured_from(300));
        assert_eq!(leave, VisitMatch::EndOf { start: 0 });
        let leave = table.store(A, 61_200, measured_from(200));
        assert_eq!(leave, VisitMatch::Both { started_ms: 199 });
        let stored = vec![(200, Some(400)), (199, Some(61_200))];
        assert_eq!(table.visits(), (stored, vec![]));
    }

    #[test]
    fn a_visit_that_is_stored_after_the_return_keeps_both_halves() {
        let mut table = Table::new(&[(200, None)]);
        assert_eq!(table.store(A, 0, VoiceHalf::Start), VisitMatch::Repeat);
        let leave = table.store(A, 100, measured_from(0));
        assert_eq!(leave, VisitMatch::Both { started_ms: 0 });
        let leave = table.store(A, 61_200, measured_from(200));
        assert_eq!(leave, VisitMatch::EndOf { start: 0 });
        let stored = vec![(200, Some(61_200)), (0, Some(100))];
        assert_eq!(table.visits(), (stored, vec![]));
    }

    /// The join at 300 and the leave at 400 are late copies, or a second visit. Both histories
    /// give the same input, so the first one gets one short visit too many.
    #[test]
    fn a_late_copy_of_a_short_visit_looks_like_a_quick_return() {
        let mut table = Table::new(&[(0, Some(100))]);
        assert_eq!(table.store(A, 300, VoiceHalf::Start), VisitMatch::New);
        table.store(A, 400, measured_from(300));
        let stored = vec![(0, Some(100)), (300, Some(400))];
        assert_eq!(table.visits(), (stored, vec![]));
    }

    /// Two histories give the same input. In one both processes see two visits, the second
    /// process 300 ms late. In the other there is a third visit from 400 to 500, and each
    /// process misses some frames. So the first history gets one short visit too many.
    #[test]
    fn a_late_copy_of_a_quick_return_looks_like_a_third_visit() {
        let mut table = Table::new(&[(0, Some(100)), (200, None)]);
        for (at_ms, half) in [
            (300, VoiceHalf::Start),
            (400, measured_from(300)),
            (500, VoiceHalf::Start),
            (61_300, measured_from(200)),
            (61_600, measured_from(500)),
        ] {
            table.store(A, at_ms, half);
        }
        let stored = vec![(0, Some(100)), (200, Some(400)), (500, Some(61_300))];
        assert_eq!(table.visits(), (stored, vec![]));
    }

    #[test]
    fn a_start_is_a_repeat_within_the_skew_only() {
        for (at_ms, found) in [
            (-RECEIPT_SKEW_MS - 1, VisitMatch::New),
            (-RECEIPT_SKEW_MS, VisitMatch::Repeat),
            (RECEIPT_SKEW_MS, VisitMatch::Repeat),
            (RECEIPT_SKEW_MS + 1, VisitMatch::New),
        ] {
            let open = Table::new(&[(0, None)]).store(A, at_ms, VoiceHalf::Start);
            assert_eq!(open, found, "{at_ms}");
            let long = &[(0, Some(60_000))];
            let closed = Table::new(long).store(A, at_ms, VoiceHalf::Start);
            assert_eq!(closed, found, "{at_ms}");
        }
        let elsewhere = Table::new(&[(0, None)]).store(B, 5, VoiceHalf::Start);
        assert_eq!(elsewhere, VisitMatch::New);
    }

    #[test]
    fn a_join_after_a_snapshot_without_the_member_is_a_return() {
        for back_ms in [2, 3_000, RECEIPT_SKEW_MS, RECEIPT_SKEW_MS + 1] {
            for (snapshot_ms, found) in [
                (None, VisitMatch::Repeat),
                (Some(-1), VisitMatch::Repeat),
                (Some(0), VisitMatch::Repeat),
                (Some(1), VisitMatch::New),
            ] {
                let is_near = back_ms <= RECEIPT_SKEW_MS;
                let found = if is_near { found } else { VisitMatch::New };
                let mut table = Table::new(&[(0, None)]);
                let join = table.store_after(snapshot(snapshot_ms), A, back_ms, VoiceHalf::Start);
                assert_eq!(join, found, "{back_ms}, {snapshot_ms:?}");
                if found == VisitMatch::Repeat {
                    continue;
                }
                let copy =
                    table.store_after(snapshot(snapshot_ms), A, back_ms + 7, VoiceHalf::Start);
                assert_eq!(copy, VisitMatch::Repeat);
                table.store(A, 61_000, measured_from(back_ms));
                let copy = table.store(A, 61_007, measured_from(back_ms + 7));
                assert_eq!(copy, VisitMatch::Repeat);
                let stored = vec![(0, None), (back_ms, Some(61_000))];
                assert_eq!(table.visits(), (stored, vec![]));
            }
        }
    }

    /// The other history has one join, at 1,100. The snapshot is older than it, and the frame
    /// came 300 ms late. It gets one visit too many.
    #[test]
    fn a_join_that_a_snapshot_overtook_looks_like_a_return() {
        let mut table = Table::new(&[(1_100, None)]);
        let join = table.store_after(snapshot(1_300), A, 1_400, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::New);
    }

    #[test]
    fn a_return_in_the_same_millisecond_is_open() {
        for same_ms in [0, 1] {
            let mut table = Table::new(&[]);
            table.push(A, 600_000, UNKNOWN);
            table.push(A, 600_000 + same_ms, VoiceHalf::Start);
            let leave = table.store(A, 603_000, measured_from(600_000 + same_ms));
            assert_eq!(leave, VisitMatch::EndOf { start: 1 });
            let mut table = Table::new(&[(600_000, None)]);
            table.push(A, 600_000 + same_ms, UNKNOWN);
            let leave = table.store(A, 603_000, measured_from(600_000));
            assert!(matches!(leave, VisitMatch::Measures { end: 1, .. }));
        }
    }

    #[test]
    fn a_start_from_before_a_seen_leave_belongs_to_the_nearer_visit() {
        for (stored_ms, joined_ms, left_ms, back_ms, found) in [
            (1_500, Some(0), 900, 3_900, VisitMatch::New),
            (1_500, None, 900, 1_100, VisitMatch::New),
            (3_900, Some(0), 900, 3_907, VisitMatch::Repeat),
            (1_950, Some(0), 900, 3_900, VisitMatch::Repeat),
        ] {
            let mut table = Table::new(&[(stored_ms, None)]);
            let started_ms = joined_ms;
            if let Some(joined_ms) = joined_ms {
                table.push(A, joined_ms, VoiceHalf::Start);
            }
            table.push(A, left_ms, VoiceHalf::End { started_ms });
            let back = table.store_after(leave(joined_ms, left_ms), A, back_ms, VoiceHalf::Start);
            assert_eq!(back, found, "{stored_ms}, back at {back_ms}");
            // It can also be a late start of the visit before, if that was shorter than the delay.
            let mut table = Table::new(&[]);
            if let Some(joined_ms) = joined_ms {
                table.push(A, joined_ms, VoiceHalf::Start);
            }
            table.push(A, left_ms, VoiceHalf::End { started_ms });
            table.push(A, stored_ms, VoiceHalf::Start);
            let back = table.store_after(leave(joined_ms, left_ms), A, back_ms, VoiceHalf::Start);
            assert_eq!(back, VisitMatch::Repeat, "{stored_ms}, back at {back_ms}");
        }
    }

    #[test]
    fn a_seen_leave_is_the_nearest_stored_one() {
        for (own_leave_ms, found) in [(9_960, VisitMatch::New), (9_310, VisitMatch::Repeat)] {
            let mut table = Table::new(&[(0, Some(9_300)), (10_200, None)]);
            table.push(A, 9_960, UNKNOWN);
            let seen = Seen {
                leave: Some(SeenLeave {
                    started_ms: None,
                    ended_ms: own_leave_ms,
                }),
                ..stored_before(2)
            };
            let back = table.store_after(seen, A, 10_410, VoiceHalf::Start);
            assert_eq!(back, found, "{own_leave_ms}");
        }
    }

    #[test]
    fn a_whole_visit_from_before_a_seen_leave_is_no_copy_of_the_next_one() {
        for (left_ms, found) in [
            (5_700, VisitMatch::Both { started_ms: 900 }),
            (2_000, VisitMatch::Repeat),
        ] {
            let mut table = Table::new(&[(1_500, Some(1_950)), (0, Some(450))]);
            let seen = leave(0, 450);
            let join = table.store_after(seen, A, 900, VoiceHalf::Start);
            assert_eq!(join, VisitMatch::Repeat);
            let leave = table.store_after(seen, A, left_ms, measured_from(900));
            assert_eq!(leave, found);
        }
    }

    /// With both ends stored, the nearest one can be the wrong one, so then it proves nothing.
    #[test]
    fn a_row_of_a_seen_leave_is_no_copy_of_the_next_one() {
        let both = VisitMatch::Both { started_ms: 3_200 };
        for (joined_ms, second_end_ms, found) in [
            (Some(0), None, both),
            (None, None, both),
            (Some(0), Some(4_760), VisitMatch::Repeat),
            (None, Some(4_760), VisitMatch::Repeat),
        ] {
            let mut table = Table::new(&[(1_500, Some(4_500)), (4_700, second_end_ms)]);
            let seen = leave(joined_ms, 3_000);
            let join = table.store_after(seen, A, 3_200, VoiceHalf::Start);
            assert_eq!(join, VisitMatch::Repeat);
            let leave = table.store_after(seen, A, 3_260, measured_from(3_200));
            assert_eq!(leave, found, "{joined_ms:?} {second_end_ms:?}");
        }
        // Nobody knows which of these ends is the leave, so a join just after it is kept.
        let mut table = Table::new(&[(0, Some(1_800)), (2_000, Some(3_800))]);
        let join = table.store_after(leave(None, 3_300), A, 3_500, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::New);
        // The leave is a copy, although the nearest end of the first leave is the one of this
        // return.
        let stored = [
            (0, Some(1_800)),
            (2_000, Some(3_800)),
            (4_000, Some(13_000)),
        ];
        let mut table = Table::new(&stored);
        let seen = leave(None, 3_300);
        let join = table.store_after(seen, A, 3_500, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::Repeat);
        let leave = table.store_after(seen, A, 5_300, measured_from(3_500));
        assert_eq!(leave, VisitMatch::Repeat);
    }

    #[test]
    fn a_start_from_before_an_absence_is_over() {
        let absent = |before_start| Seen {
            absent_ms: Some(60),
            before_start,
            ..Seen::default()
        };
        let session = LastRows::default();
        let later = stored_before(1).before_session;
        for (stored_end_ms, before_start, found) in [
            (None, session, VisitMatch::New),
            (Some(1_560), session, VisitMatch::New),
            (None, later, VisitMatch::Repeat),
        ] {
            let mut table = Table::new(&[(1_500, stored_end_ms)]);
            let seen = absent(before_start);
            let join = table.store_after(seen, A, 1_860, VoiceHalf::Start);
            assert_eq!(join, found, "{stored_end_ms:?}, {before_start:?}");
        }
        let mut table = Table::new(&[]);
        table.push(A, 40, UNKNOWN);
        table.push(A, 1_500, VoiceHalf::Start);
        let join = table.store_after(absent(session), A, 1_860, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::Repeat);
    }

    #[test]
    fn a_leave_to_no_channel_is_no_copy_of_a_move() {
        for (moved, moves, found) in [
            (true, true, VisitMatch::Repeat),
            (true, false, VisitMatch::New),
            // The other process is about to store the start of that move.
            (false, true, VisitMatch::Repeat),
            (false, false, VisitMatch::Repeat),
        ] {
            let mut table = Table::new(&[(0, Some(1_700))]);
            if moved {
                table.push(B, 1_700, VoiceHalf::Start);
            }
            let seen = Seen {
                moves,
                ..Seen::default()
            };
            let leave = table.store_after(seen, A, 5_950, UNKNOWN);
            assert_eq!(leave, found, "{moved}, {moves}");
        }
    }

    #[test]
    fn an_end_without_a_start_measures_no_open_visit() {
        for snapshot_ms in [None, Some(-1), Some(60_000)] {
            let mut table = Table::new(&[(0, None)]);
            let leave = table.store_after(snapshot(snapshot_ms), A, 61_000, UNKNOWN);
            assert_eq!(leave, VisitMatch::New);
            let copy = table.store_after(snapshot(snapshot_ms), A, 61_007, UNKNOWN);
            assert_eq!(copy, VisitMatch::Repeat);
            assert_eq!(table.visits(), (vec![(0, None)], vec![61_000]));
            let leave = table.store(A, 61_014, measured_from(0));
            assert!(matches!(leave, VisitMatch::Measures { end: 1, .. }));
            assert_eq!(table.visits(), (vec![(0, Some(61_000))], vec![]));
        }
    }

    #[test]
    fn a_visit_goes_on_after_the_late_end_of_the_one_before() {
        let mut table = Table::new(&[(0, None)]);
        assert_eq!(table.store(A, 1_000, UNKNOWN), VisitMatch::New);
        let leave = table.store(A, 60_000, measured_from(0));
        assert_eq!(leave, VisitMatch::EndOf { start: 0 });
        assert_eq!(table.visits(), (vec![(0, Some(60_000))], vec![1_000]));
    }

    #[test]
    fn a_return_from_another_channel_keeps_its_own_start() {
        let mut table = Table::new(&[(0, None)]);
        table.store(B, 2_000, VoiceHalf::Start);
        let copy = table.store(A, 1_000, VoiceHalf::Start);
        assert_eq!(copy, VisitMatch::Repeat);
        let back = table.store(A, 4_000, VoiceHalf::Start);
        assert_eq!(back, VisitMatch::New);

        let mut table = Table::new(&[(0, None)]);
        let back = table.store(A, 4_000, VoiceHalf::Start);
        assert_eq!(back, VisitMatch::Repeat);
        table.store(B, 2_000, VoiceHalf::Start);
        let leave = table.store(A, 60_000, measured_from(4_000));
        assert_eq!(leave, VisitMatch::Both { started_ms: 4_000 });
    }

    #[test]
    fn a_return_after_an_unseen_leave_keeps_its_own_start() {
        for back_ms in [RECEIPT_SKEW_MS + 1, 62_000, 299_000] {
            let mut table = Table::new(&[(0, None)]);
            let join = table.store(A, back_ms, VoiceHalf::Start);
            assert_eq!(join, VisitMatch::New);
            let leave = table.store(A, back_ms + 61_000, measured_from(back_ms));
            assert_eq!(leave, VisitMatch::EndOf { start: 1 });
            let stored = vec![(0, None), (back_ms, Some(back_ms + 61_000))];
            assert_eq!(table.visits(), (stored, vec![]));
        }
    }

    #[test]
    fn an_end_matches_a_stored_end_within_the_skew_only() {
        for (late_ms, found) in [
            (-RECEIPT_SKEW_MS - 1, VisitMatch::Both { started_ms: 7 }),
            (-RECEIPT_SKEW_MS, VisitMatch::Repeat),
            (RECEIPT_SKEW_MS, VisitMatch::Repeat),
            (RECEIPT_SKEW_MS + 1, VisitMatch::Both { started_ms: 7 }),
        ] {
            let mut table = Table::new(&[(0, Some(60_000))]);
            let leave = table.store(A, 60_000 + late_ms, measured_from(7));
            assert_eq!(leave, found, "{late_ms}");
        }
    }

    #[test]
    fn an_end_belongs_to_the_nearest_start() {
        let mut table = Table::new(&[(300, Some(350)), (200, None)]);
        let leave = table.store(A, 405, measured_from(200));
        assert_eq!(leave, VisitMatch::EndOf { start: 2 });
        let stored = vec![(300, Some(350)), (200, Some(405))];
        assert_eq!(table.visits(), (stored, vec![]));
    }

    #[test]
    fn a_write_that_is_tried_again_adds_nothing() {
        for (visits, unknown_end, at_ms, half) in [
            (&[][..], None, 0, VoiceHalf::Start),
            (&[(0, None)], None, 90_000, measured_from(0)),
            (&[(0, None)], None, 90_000, measured_from(7)),
            (&[(0, Some(60_000))], None, 90_000, measured_from(0)),
            (&[(0, Some(60_000))], None, 90_000, measured_from(7)),
            (&[(0, None)], Some(90_007), 90_000, measured_from(0)),
            (&[], Some(90_007), 90_000, measured_from(0)),
            (&[], None, 90_000, measured_from(0)),
            (&[], None, 90_000, UNKNOWN),
            (&[(0, None)], None, 90_000, UNKNOWN),
        ] {
            let mut table = Table::new(visits);
            if let Some(at_ms) = unknown_end {
                table.push(A, at_ms, UNKNOWN);
            }
            let first = table.store(A, at_ms, half);
            assert_ne!(first, VisitMatch::Repeat);
            let again = table.store(A, at_ms, half);
            assert_eq!(again, VisitMatch::Repeat, "after {first:?}");
        }
    }

    /// The leave before it has no start, so only the row of this one fits it by its start.
    #[test]
    fn a_leave_that_is_sent_again_is_not_the_leave_before_it() {
        let seen = Seen {
            before_start: stored_before(1).before_session,
            ..leave(3_000, 3_500)
        };
        let mut table = Table::new(&[(0, None)]);
        table.push(A, 3_500, UNKNOWN);
        table.push(A, 4_000, VoiceHalf::Start);
        let mut again = Table(table.0.clone());
        again.push(A, 7_000, measured_from(4_000));
        for (mut table, found) in [
            (table, VisitMatch::EndOf { start: 2 }),
            (again, VisitMatch::Repeat),
        ] {
            let leave = table.store_after(seen, A, 7_000, measured_from(4_000));
            assert_eq!(leave, found);
        }
    }

    /// Two visits end in the same millisecond, and the second start shares the key of the first in
    /// `community_facts` so only the first visit is stored when the second leave arrives. The
    /// second case is an unmeasured leave in the same millisecond after an earlier leave within
    /// the skew. Both first sends must keep the second leave.
    #[test]
    fn a_second_leave_in_the_same_millisecond_is_kept() {
        let mut table = Table::new(&[(1_000, Some(1_000))]);
        let found = table.store_after(leave(1_000, 1_000), A, 1_000, measured_from(1_000));
        let stored = vec![(1_000, Some(1_000)), (999, Some(1_000))];
        assert_eq!(
            (found, table.visits()),
            (VisitMatch::Both { started_ms: 999 }, (stored, vec![]))
        );

        let mut table = Table::new(&[(0, Some(1_000)), (1_500, None)]);
        table.push(A, 2_000, UNKNOWN);
        let seen = Seen {
            snapshot_ms: Some(2_000),
            ..leave(None, 2_000)
        };
        let found = table.store_after(seen, A, 2_000, UNKNOWN);
        let stored = vec![(0, Some(1_000)), (1_500, None)];
        assert_eq!(
            (found, table.visits()),
            (VisitMatch::New, (stored, vec![2_000, 2_000]))
        );
    }

    #[test]
    fn an_end_without_a_start_is_measured_later() {
        let mut table = Table::new(&[(0, None)]);
        assert_eq!(table.store(A, 60_007, UNKNOWN), VisitMatch::New);
        table.store(A, 60_000, measured_from(0));
        assert_eq!(table.visits(), (vec![(0, Some(60_007))], vec![]));

        let mut table = Table::new(&[]);
        table.store(A, 60_007, UNKNOWN);
        assert_eq!(
            table.store(A, 60_000, measured_from(2)),
            VisitMatch::Measures {
                end: 0,
                start: None,
                started_ms: 2
            }
        );
    }

    #[test]
    fn an_end_without_a_start_repeats_a_stored_end() {
        for snapshot_ms in [None, Some(50), Some(100)] {
            let mut table = Table::new(&[(0, Some(100)), (200, None)]);
            let leave = table.store_after(snapshot(snapshot_ms), A, 400, UNKNOWN);
            assert_eq!(leave, VisitMatch::Repeat);
            table.store(A, 207, VoiceHalf::Start);
            let leave = table.store(A, 60_007, measured_from(207));
            assert_eq!(leave, VisitMatch::EndOf { start: 2 });
            let leave = table.store(A, 60_000, measured_from(200));
            assert_eq!(leave, VisitMatch::Repeat);
            let stored = vec![(0, Some(100)), (200, Some(60_007))];
            assert_eq!(table.visits(), (stored, vec![]));
        }
    }

    #[test]
    fn a_visit_that_was_over_before_the_snapshot_is_another_one() {
        let mut table = Table::new(&[(0, Some(3_000)), (3_400, None)]);
        let leave = table.store_after(snapshot(3_450), A, 3_507, UNKNOWN);
        assert_eq!(leave, VisitMatch::New);
        let mut table = Table::new(&[(0, Some(3_000))]);
        table.push(B, 3_400, VoiceHalf::Start);
        let leave = table.store_after(snapshot(3_450), A, 3_507, UNKNOWN);
        assert_eq!(leave, VisitMatch::Repeat);
    }

    #[test]
    fn a_leave_after_a_seen_leave_is_another_one() {
        for gap_ms in [1, 3_000, RECEIPT_SKEW_MS, RECEIPT_SKEW_MS + 1] {
            for started_ms in [Some(0), None] {
                let again_ms = 60_000 + gap_ms;
                let mut table = Table::new(&[(0, None)]);
                table.store(A, 60_000, VoiceHalf::End { started_ms });
                let left = leave(started_ms, 60_000);
                let again = table.store_after(left, A, again_ms, UNKNOWN);
                assert_eq!(again, VisitMatch::New, "{gap_ms}");
                let retry = table.store_after(left, A, again_ms, UNKNOWN);
                assert_eq!(retry, VisitMatch::Repeat, "{gap_ms}");
                let mut table = Table::new(&[(0, Some(60_000))]);
                let copy = table.store(A, again_ms, UNKNOWN);
                assert_eq!(copy == VisitMatch::Repeat, near(60_000, again_ms));
            }
        }
    }

    #[test]
    fn both_leaves_of_two_processes_are_stored_once() {
        for late_ms in [-4_000, -300, 7, 300, 4_000] {
            let mut table = Table::new(&[(0, Some(60_000))]);
            let left = table.store_after(leave(0, 60_000), A, 63_000, UNKNOWN);
            assert_eq!(left, VisitMatch::New);
            let first = table.store(A, 60_000 + late_ms, measured_from(late_ms));
            assert_eq!(first, VisitMatch::Repeat);
            let seen = leave(late_ms, 60_000 + late_ms);
            let second = table.store_after(seen, A, 63_000 + late_ms, UNKNOWN);
            assert_eq!(second, VisitMatch::Repeat, "{late_ms}");
        }
    }

    #[test]
    fn a_seen_leave_is_no_leave_of_the_visit_before() {
        let mut table = Table::new(&[(0, Some(59_000)), (64_000, Some(66_000))]);
        let second = table.store_after(leave(60_000, 62_000), A, 64_500, UNKNOWN);
        assert_eq!(second, VisitMatch::New);
    }

    #[test]
    fn a_late_copy_after_an_older_leave_is_stored_once() {
        let mut table = Table::new(&[(0, Some(57_000)), (58_000, Some(60_000))]);
        let copy = table.store_after(leave(0, 57_007), A, 60_007, UNKNOWN);
        assert_eq!(copy, VisitMatch::Repeat);
    }

    #[test]
    fn a_join_after_a_seen_leave_is_a_return() {
        for back_ms in [2_001, 3_000, RECEIPT_SKEW_MS] {
            let mut table = Table::new(&[(0, None)]);
            assert_eq!(table.store(A, 2_000, UNKNOWN), VisitMatch::New);
            assert_eq!(table.store(A, 2_007, UNKNOWN), VisitMatch::Repeat);
            let back = table.store_after(leave(None, 2_000), A, back_ms, VoiceHalf::Start);
            assert_eq!(back, VisitMatch::New, "{back_ms}");
            let copy = table.store_after(leave(None, 2_007), A, back_ms + 7, VoiceHalf::Start);
            assert_eq!(copy, VisitMatch::Repeat, "{back_ms}");
        }
    }

    #[test]
    fn a_quick_return_after_an_end_without_a_start_is_kept() {
        let mut table = Table::new(&[(0, None)]);
        assert_eq!(table.store(A, 107, UNKNOWN), VisitMatch::New);
        let join = table.store(A, 507, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::Repeat);
        let leave = table.store(A, 61_507, measured_from(507));
        assert_eq!(leave, VisitMatch::Both { started_ms: 507 });
        let stored = vec![(0, None), (507, Some(61_507))];
        assert_eq!(table.visits(), (stored, vec![107]));
    }

    #[test]
    fn a_return_is_kept_after_an_end_that_another_process_stored() {
        for end in [UNKNOWN, measured_from(0)] {
            for (start_of_return, join, leave_again) in [
                (None, VisitMatch::New, VisitMatch::EndOf { start: 2 }),
                (
                    Some(3_200),
                    VisitMatch::Repeat,
                    VisitMatch::Both { started_ms: 1_700 },
                ),
            ] {
                let mut table = Table::new(&[]);
                table.push(A, 3_000, end);
                if let Some(at_ms) = start_of_return {
                    table.push(A, at_ms, VoiceHalf::Start);
                }
                table.push(A, 0, VoiceHalf::Start);
                let seen = leave(0, 1_500);
                let found = [
                    table.store_after(seen, A, 1_700, VoiceHalf::Start),
                    table.store_after(seen, A, 2_100, measured_from(1_700)),
                ];
                assert_eq!(found, [join, leave_again], "{end:?}, {start_of_return:?}");
            }
        }
    }

    /// Two processes, each late in its own way, connecting and stopping at any
    /// time and missing visits or single frames. The second one starts with a
    /// snapshot. Every long visit that one of them saw from join to leave has
    /// its own row pair, and nothing else is measured as long. Short ones are
    /// kept too, unless their stamps overlap with another visit.
    #[test]
    fn every_long_visit_is_stored_once_and_no_short_one_is_lost() {
        let histories: &[&[(i64, i64)]] = &[
            &[(0, 100), (500, 600)],
            &[(0, 3_000), (3_400, 3_500), (4_000, 64_000)],
            &[(0, 100), (500, 61_500)],
            &[(0, 100), (200, 61_200), (61_300, 61_350)],
            &[(0, 61_000), (61_100, 61_200), (61_300, 122_000)],
            &[(0, 90_000), (90_200, 180_200), (184_000, 274_000)],
            &[(0, 20_000), (400_000, 500_000)],
        ];
        let mut decided = 0;
        for real in histories {
            let frames = 2 * real.len();
            let both_halves = |visit: usize| 0b11_usize << (2 * visit);
            let mut missed: Vec<usize> = (0..1_usize << frames)
                .map(|visits| {
                    (0..frames)
                        .filter(move |v| visits >> v & 1 == 1)
                        .map(both_halves)
                })
                .map(Iterator::sum)
                .collect();
            missed.extend((0..2 * frames).map(|frame| 1 << frame));
            let mut times: Vec<Option<i64>> = vec![None];
            times.extend(real.iter().flat_map(|v| [Some(v.0 + 50), Some(v.1 + 50)]));
            for late in [[0, 7], [7, 0], [0, 300], [300, 0], [0, 4_000], [4_000, 0]] {
                for connects in &times {
                    for stops in &times {
                        for missed in &missed {
                            for behind in [None, Some(0), Some(1)] {
                                let run = Run {
                                    late,
                                    connects: *connects,
                                    stops: *stops,
                                    missed: *missed,
                                    behind,
                                };
                                decided += usize::from(run.check(real));
                            }
                        }
                    }
                }
            }
        }
        assert!(decided > 200_000, "{decided}");
    }

    #[derive(Debug)]
    struct Run {
        late: [i64; 2],
        /// When the second process connects and gets a snapshot. `None` is
        /// before the first visit.
        connects: Option<i64>,
        stops: Option<i64>,
        /// One bit per frame and process.
        missed: usize,
        /// The process that stores everything after the other one.
        behind: Option<usize>,
    }

    impl Run {
        /// `(stamp, process, visit, is a join)`, in the order they are stored.
        fn frames(&self, real: &[(i64, i64)]) -> Vec<(i64, usize, usize, bool)> {
            let mut frames = Vec::new();
            for process in 0..2 {
                for (visit, (from, to)) in real.iter().enumerate() {
                    for (at_ms, is_join) in [(*from, true), (*to, false)] {
                        let bit = 2 * (process * real.len() + visit) + usize::from(is_join);
                        let stamp = at_ms + self.late[process];
                        let runs = if process == 0 {
                            self.stops.is_none_or(|stops| stamp < stops)
                        } else {
                            self.connects.is_none_or(|connects| at_ms >= connects)
                        };
                        if runs && self.missed >> bit & 1 == 0 {
                            frames.push((stamp, process, visit, is_join));
                        }
                    }
                }
            }
            frames.sort_unstable();
            frames.sort_by_key(|frame| Some(frame.1) == self.behind);
            frames
        }

        /// False if two histories give this input, so nobody can decide it.
        fn check(&self, real: &[(i64, i64)]) -> bool {
            let frames = self.frames(real);
            let mut table = Table::new(&[]);
            let listed = self.connects.and_then(|connects| {
                let here = |visit: &(i64, i64)| visit.0 < connects && connects <= visit.1;
                real.iter().position(here)
            });
            let snapshot_ms = [None, self.connects.map(|at_ms| at_ms + self.late[1])];
            let mut seen = snapshot_ms.map(snapshot);
            let overtaken = |frame: &(i64, usize, usize, bool)| {
                let copy = |other: &(i64, usize, usize, bool)| {
                    other.1 == 1 && (other.2, other.3) == (frame.2, frame.3)
                };
                frame.1 == 0 && Some(frame.0) < snapshot_ms[1] && frames.iter().any(copy)
            };
            if frames.iter().any(overtaken) {
                return false;
            }
            let mut present = [None, listed.map(|visit| (visit, None))];
            let (mut joined, mut left) = (vec![false; real.len()], vec![false; real.len()]);
            let mut whole = vec![false; real.len()];
            for (at_ms, process, visit, is_join) in &frames {
                let half = match (is_join, present[*process]) {
                    (true, None) => {
                        present[*process] = Some((*visit, Some(*at_ms)));
                        joined[*visit] = true;
                        VoiceHalf::Start
                    }
                    (false, Some((believed, started_ms))) if believed == *visit => {
                        present[*process] = None;
                        left[*visit] = true;
                        whole[*visit] |= started_ms.is_some();
                        VoiceHalf::End { started_ms }
                    }
                    (false, None) => continue,
                    // It missed the leave before this, so this looks like a mute.
                    (true, Some(_)) | (false, Some(_)) => return false,
                };
                table.store_after(seen[*process], A, *at_ms, half);
                if let VoiceHalf::End { started_ms } = half {
                    seen[*process].leave = leave(started_ms, *at_ms).leave;
                }
            }
            for visit in (0..real.len()).filter(|visit| joined[*visit] && !left[*visit]) {
                // Nobody stored that leave. A join within the skew looks like the same visit.
                let from_ms = real[visit].0;
                let merges =
                    |next: usize| joined[next] && real[next].0 - from_ms <= RECEIPT_SKEW_MS + 4_000;
                if (visit + 1..real.len()).any(merges) {
                    return false;
                }
            }
            self.check_short(real, &frames, &whole, &table.visits().0);
            let is_long = |from: i64, to: i64| to - from > LONG;
            let mut expected: Vec<_> = (0..real.len())
                .filter(|visit| whole[*visit])
                .map(|visit| real[visit])
                .filter(|(from, to)| is_long(*from, *to))
                .collect();
            let (stored, _) = table.visits();
            let mut stored: Vec<_> = (stored.iter())
                .filter_map(|(from, to)| Some((*from, (*to)?)))
                .filter(|(from, to)| is_long(*from, *to))
                .collect();
            expected.sort_unstable();
            stored.sort_unstable();
            let same = expected.len() == stored.len()
                && (expected.iter().zip(&stored))
                    .all(|(real, stored)| near(real.0, stored.0) && near(real.1, stored.1));
            assert!(
                same,
                "{self:?}: real {expected:?}, stored {stored:?}, received {frames:?}"
            );
            true
        }

        /// Short visits are kept too while the stamps of two visits do not
        /// overlap. An end without a start that is stored too early can hide one,
        /// and so can a late start whose leave got lost.
        fn check_short(
            &self,
            real: &[(i64, i64)],
            frames: &[(i64, usize, usize, bool)],
            whole: &[bool],
            pairs: &[(i64, Option<i64>)],
        ) {
            let stamps = |visit: usize| {
                let of_visit = frames.iter().filter(move |frame| frame.2 == visit);
                of_visit.fold((i64::MAX, i64::MIN), |(from, to), frame| {
                    (from.min(frame.0), to.max(frame.0))
                })
            };
            let ranges: Vec<_> = (0..real.len()).map(stamps).filter(|r| r.0 <= r.1).collect();
            let overlap = ranges.windows(2).any(|pair| pair[0].1 >= pair[1].0);
            let half_missed = (self.missed ^ self.missed >> 1) & 0x5555 != 0;
            if overlap || half_missed || self.behind.is_some() {
                return;
            }
            for visit in (0..real.len()).filter(|visit| whole[*visit]) {
                let (from, to) = stamps(visit);
                let kept = pairs.iter().any(|pair| {
                    let ended = pair.1.is_some_and(|end| end <= to + RECEIPT_SKEW_MS);
                    from <= pair.0 && pair.0 <= to && ended
                });
                assert!(
                    kept,
                    "{self:?}: visit {visit} is lost, stored {pairs:?}, received {frames:?}"
                );
            }
        }
    }

    fn stored_before(events: i64) -> Seen {
        let before_session = LastRows {
            events,
            community_facts: 0,
        };
        Seen {
            before_session,
            ..Seen::default()
        }
    }

    #[test]
    fn a_frame_that_can_be_a_mute_measures_no_older_visit() {
        let both = |can_be_mute| Seen {
            can_be_mute,
            ..Seen::default()
        };
        for (rows, own_ms, sure, can_be_mute) in [
            (
                vec![(0, VoiceHalf::Start)],
                3_000,
                VisitMatch::EndOf { start: 0 },
                VisitMatch::LooseEnd,
            ),
            (
                vec![(0, VoiceHalf::Start), (59_900, UNKNOWN)],
                3_000,
                VisitMatch::Measures {
                    end: 1,
                    start: Some(0),
                    started_ms: 0,
                },
                VisitMatch::Repeat,
            ),
            (
                vec![(59_900, UNKNOWN)],
                3_000,
                VisitMatch::Measures {
                    end: 0,
                    start: None,
                    started_ms: 3_000,
                },
                VisitMatch::Repeat,
            ),
            (
                vec![(3_000, VoiceHalf::Start)],
                3_000,
                VisitMatch::EndOf { start: 0 },
                VisitMatch::EndOf { start: 0 },
            ),
            (
                vec![(3_000, VoiceHalf::Start), (59_900, UNKNOWN)],
                3_000,
                VisitMatch::Measures {
                    end: 1,
                    start: Some(0),
                    started_ms: 3_000,
                },
                VisitMatch::Measures {
                    end: 1,
                    start: Some(0),
                    started_ms: 3_000,
                },
            ),
        ] {
            for (seen, found) in [(both(false), sure), (both(true), can_be_mute)] {
                let mut table = Table::new(&[]);
                for (at_ms, half) in &rows {
                    table.push(A, *at_ms, *half);
                }
                let leave = table.store_after(seen, A, 60_000, measured_from(own_ms));
                assert_eq!(leave, found, "{rows:?}, {seen:?}");
                let again = table.store_after(seen, A, 60_000, measured_from(own_ms));
                assert_eq!(again, VisitMatch::Repeat, "{rows:?}, {seen:?}");
            }
        }
    }

    #[test]
    fn a_join_belongs_to_the_leave_that_knows_no_start() {
        const LIST: i64 = 900 - RECEIPT_SKEW_MS;
        let list = snapshot(LIST - 1);
        let own_leave = Seen {
            leave: leave(None, 880).leave,
            ..list
        };
        let can_be_mute = Seen {
            can_be_mute: true,
            ..list
        };
        for (seen, joined_ms, before, found) in [
            (list, 0, None, VisitMatch::New),
            (list, 899, None, VisitMatch::New),
            (list, 900, None, VisitMatch::Repeat),
            (leave(None, LIST - 1), 0, None, VisitMatch::New),
            (snapshot(LIST), 0, None, VisitMatch::Repeat),
            (Seen::default(), 0, None, VisitMatch::Repeat),
            (own_leave, 890, None, VisitMatch::Repeat),
            (can_be_mute, 0, None, VisitMatch::Repeat),
            (list, 0, Some(-7), VisitMatch::Repeat),
            (list, 0, Some(-60_000), VisitMatch::New),
        ] {
            let mut table = Table::new(&[]);
            if let Some(started_ms) = before {
                table.push(A, started_ms, VoiceHalf::Start);
            }
            table.push(A, 900, UNKNOWN);
            table.push(A, 1_350, VoiceHalf::Start);
            table.push(A, 1_800, measured_from(1_350));
            let join = table.store_after(seen, A, joined_ms, VoiceHalf::Start);
            assert_eq!(join, found, "{seen:?}, {joined_ms}, {before:?}");
        }
        let mut table = Table::new(&[]);
        table.push(A, 900, measured_from(-60_000));
        table.push(A, 1_350, VoiceHalf::Start);
        table.push(A, 1_800, measured_from(1_350));
        let join = table.store_after(list, A, 0, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::Repeat);
    }

    #[test]
    fn nothing_is_a_copy_of_what_was_stored_before_its_session() {
        for (last_row, join, leave) in [
            (0, VisitMatch::Repeat, VisitMatch::Repeat),
            (1, VisitMatch::New, VisitMatch::Repeat),
            (2, VisitMatch::New, VisitMatch::New),
        ] {
            let place = |at_ms, half| {
                let mut table = Table::new(&[(0, Some(4_000))]);
                table.store_after(stored_before(last_row), A, at_ms, half)
            };
            assert_eq!(place(3_000, VoiceHalf::Start), join, "{last_row}");
            assert_eq!(place(5_000, UNKNOWN), leave, "{last_row}");
        }
    }

    #[test]
    fn an_absence_is_no_copy_of_an_older_leave() {
        for (last_row, join) in [(0, VisitMatch::Repeat), (1, VisitMatch::New)] {
            let mut table = Table::new(&[]);
            table.push(A, 500, UNKNOWN);
            table.push(A, 1_000, VoiceHalf::Start);
            let seen = Seen {
                absent_ms: Some(2_000),
                ..stored_before(last_row)
            };
            let found = table.store_after(seen, A, 3_000, VoiceHalf::Start);
            assert_eq!(found, join, "{last_row}");
        }
    }

    #[test]
    fn an_own_leave_can_be_stored_before_the_session() {
        let mut table = Table::new(&[(0, Some(57_000)), (58_000, Some(60_000))]);
        let seen = Seen {
            before_session: stored_before(2).before_session,
            ..leave(None, 57_500)
        };
        let copy = table.store_after(seen, A, 61_000, UNKNOWN);
        assert_eq!(copy, VisitMatch::Repeat);
    }

    #[test]
    fn an_end_from_before_the_session_ends_no_visit_in_it() {
        let mut table = Table::new(&[]);
        table.push(A, 64_000, UNKNOWN);
        let seen = stored_before(1);
        let join = table.store_after(seen, A, 62_500, VoiceHalf::Start);
        assert_eq!(join, VisitMatch::New);
        let leave = table.store_after(seen, A, 65_000, measured_from(62_500));
        assert_eq!(leave, VisitMatch::EndOf { start: 1 });
        assert_eq!(table.visits(), (vec![(62_500, Some(65_000))], vec![64_000]));
    }

    #[test]
    fn a_visit_that_ended_before_the_session_is_over() {
        let start = (A, 1_000, VoiceHalf::Start);
        let end = (A, 3_000, measured_from(1_000));
        let loose = (A, 3_000, UNKNOWN);
        let moved = (B, 1_500, VoiceHalf::Start);
        let measures = |end, start, started_ms| VisitMatch::Measures {
            end,
            start,
            started_ms,
        };
        let both = |started_ms| VisitMatch::Both { started_ms };
        let (new, repeat) = (VisitMatch::New, VisitMatch::Repeat);
        for (rows, last_row, join, leave) in [
            (vec![start, end], 1, repeat, repeat),
            (vec![start, end], 2, new, VisitMatch::EndOf { start: 2 }),
            (vec![loose], 0, new, measures(0, Some(1), 2_000)),
            (vec![loose], 1, new, VisitMatch::EndOf { start: 1 }),
            (vec![start, loose], 1, repeat, measures(1, Some(0), 1_000)),
            (vec![start, loose], 2, repeat, both(2_000)),
            (
                vec![start, loose, moved],
                1,
                repeat,
                measures(1, Some(0), 1_000),
            ),
            (
                vec![start, loose, moved],
                3,
                new,
                VisitMatch::EndOf { start: 3 },
            ),
        ] {
            let mut table = Table::new(&[]);
            for (channel, at_ms, half) in &rows {
                table.push(channel, *at_ms, *half);
            }
            let seen = Seen {
                before_start: stored_before(last_row).before_session,
                ..Seen::default()
            };
            let joined = table.store_after(seen, A, 2_000, VoiceHalf::Start);
            let left = table.store_after(seen, A, 6_100, measured_from(2_000));
            assert_eq!((joined, left), (join, leave), "{rows:?}, {last_row}");
        }
    }

    /// An opt-out can take the start of a visit away, and leave its end.
    #[test]
    fn an_end_from_before_the_session_is_no_copy_without_its_start_either() {
        for (last_row, found) in [(0, VisitMatch::Repeat), (1, VisitMatch::New)] {
            let mut table = Table::new(&[]);
            table.push(A, 3_000, measured_from(1_000));
            let seen = Seen {
                before_start: stored_before(last_row).before_session,
                ..Seen::default()
            };
            let leave = table.store_after(seen, A, 6_100, measured_from(2_000));
            assert_eq!(leave, found, "{last_row}");
        }
    }

    #[test]
    fn metadata_without_a_known_start_measures_nothing() {
        let known =
            serde_json::json!({"startKnown": true, "startedAt": "1970-01-01T00:00:01.500Z"});
        assert_eq!(measured_start_ms(Some(&known)), Some(1_500));
        for unknown in [
            serde_json::json!({"startKnown": false, "startedAt": "1970-01-01T00:00:01.500Z"}),
            serde_json::json!({"startKnown": true, "startedAt": null}),
            serde_json::json!({"startKnown": true, "startedAt": "soon"}),
            serde_json::json!({}),
            serde_json::json!([]),
        ] {
            assert_eq!(measured_start_ms(Some(&unknown)), None, "{unknown}");
        }
        assert_eq!(measured_start_ms(None), None);
        assert_eq!(voice_end(None), UNKNOWN);
    }

    #[test]
    fn what_a_process_saw_is_never_stored() {
        for metadata in [None, Some(serde_json::json!({"startKnown": false}))] {
            for seen in [snapshot(7), leave(None, 7), leave(1, 7), stored_before(7)] {
                let mut marked = mark_seen(metadata.clone(), seen);
                assert_ne!(marked, metadata);
                assert_eq!(take_seen(&mut marked), seen);
                assert_eq!(marked, metadata);
                assert_eq!(take_seen(&mut marked), Seen::default());
            }
            let nothing = mark_seen(metadata.clone(), Seen::default());
            assert_eq!(nothing, metadata);
        }
    }

    #[test]
    fn the_history_reaches_back_to_all_that_a_half_is_compared_with() {
        for (half, seen, from_ms) in [
            (VoiceHalf::Start, snapshot(1), 60_000),
            (measured_from(20_000), Seen::default(), 20_000),
            (measured_from(70_000), Seen::default(), 60_000),
            (UNKNOWN, leave(1, 57_000), 57_000),
            (VoiceHalf::Start, leave(None, 57_000), 57_000),
            (UNKNOWN, leave(1, 7), 50_000),
        ] {
            let found = history_from_ms(60_000, half, seen);
            assert_eq!(found, from_ms - RECEIPT_SKEW_MS, "{half:?}, {seen:?}");
        }
    }
}
