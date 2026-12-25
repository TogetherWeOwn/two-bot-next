//! Open voice sessions + blind-window reconcile (port of two-bot
//! `src/core/voiceSessions.ts`).
//!
//! In memory on purpose: Discord serves no voice history over REST, so the
//! only witness to a session start is the gateway event already seen. A
//! restart loses every open session; the honest end row is then
//! `start_known: false` with a null duration, never a duration measured from
//! boot. The adapter clears all starts on `Ready`, and scoped starts when guild
//! unavailability/removal or channel deletion breaks continuity. A start from
//! before `Resumed` still measures the visit, but it earns no XP.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::voice_visits::{LastRows, Seen, SeenLeave, RECEIPT_SKEW_MS};
use crate::{funnel::parse_iso_millis, Snowflake};

/// One open voice session: the channel the END will be credited to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSession {
    pub channel_id: Snowflake,
    pub started_at: String,
    pub session_key: Option<String>,
    /// The connection was lost and resumed since the start.
    pub resumed: bool,
    /// What was stored before. It holds for the whole visit.
    pub seen: Seen,
}

/// What was stored at the checkpoint that a new process goes on from.
#[derive(Debug, Default)]
pub struct SavedRooms {
    /// `(member, room)` by the last row of each member. The process before can have had a list
    /// that shows them elsewhere, and no row says so.
    pub rooms: Vec<(Snowflake, Snowflake)>,
    /// What was stored with that checkpoint, so before each frame that is to come.
    pub rows: LastRows,
}

#[derive(Debug)]
struct Snapshot {
    /// `None` for [`SavedRooms`], which nobody saw.
    at_ms: Option<i64>,
    channels: HashMap<Snowflake, Snowflake>,
    /// What was stored before the session that sent it.
    before_session: LastRows,
    /// No gap came after it.
    is_current: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct Place {
    channel: Option<Snowflake>,
    before_session: LastRows,
    /// See [`Seen::absent_ms`].
    absent_ms: Option<i64>,
    /// See [`Seen::moves`].
    moves: bool,
    /// No gap came after it.
    is_current: bool,
}

/// Who is in voice right now. One entry per member per guild: Discord allows
/// a member exactly one voice channel, so a move is end(A) then start(B).
#[derive(Debug, Default)]
pub struct VoiceSessionTracker {
    open: HashMap<(Snowflake, Snowflake), OpenSession>,
    /// What was stored before this process asked for its present session.
    before_session: LastRows,
    ready_ms: Option<i64>,
    has_gap: bool,
    /// The last one of each guild. A gap changes nothing about what this process
    /// saw before it, so none clears this, `leaves` or `places`.
    snapshots: HashMap<Snowflake, Snapshot>,
    leaves: HashMap<(Snowflake, Snowflake, Snowflake), SeenLeave>,
    places: HashMap<(Snowflake, Snowflake), Place>,
    /// Members whose visit ended because they left the server, until their next voice frame.
    /// The value is the `voice_generation` of [`Self::left_server`].
    left_server: HashMap<(Snowflake, Snowflake), u64>,
}

impl VoiceSessionTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that a member is now in voice. Replaces any session already open.
    pub fn start(
        &mut self,
        guild_id: Snowflake,
        member_id: Snowflake,
        channel_id: Snowflake,
        started_at: String,
        session_key: Option<String>,
    ) {
        let seen = self.seen_before_join(guild_id, member_id, channel_id);
        self.open.insert(
            (guild_id, member_id),
            OpenSession {
                channel_id,
                started_at,
                session_key,
                resumed: false,
                seen: Seen {
                    leave: seen.leave,
                    before_session: seen.before_session,
                    before_start: seen.before_start,
                    can_be_mute: seen.can_be_mute,
                    ..Seen::default()
                },
            },
        );
    }

    /// Close the open session and return what was known. `None` means the
    /// start was never seen (bot came up mid-session).
    pub fn end(&mut self, guild_id: Snowflake, member_id: Snowflake) -> Option<OpenSession> {
        self.open.remove(&(guild_id, member_id))
    }

    /// Look without closing (TOG-6122: server-leave closes via `on_voice_leave`).
    #[must_use]
    pub fn peek(&self, guild_id: Snowflake, member_id: Snowflake) -> Option<&OpenSession> {
        self.open.get(&(guild_id, member_id))
    }

    /// Drop every start: gateway reconnected and open state is unproven.
    pub fn clear(&mut self) {
        self.open.clear();
    }

    /// A new session, so open state is unproven. [`SavedRooms`] are only for the
    /// session that this process tried to resume.
    pub fn ready(&mut self, at_ms: Option<i64>) {
        self.clear();
        self.left_server.clear();
        self.snapshots.retain(|_, last| last.at_ms.is_some());
        self.lose_sight();
        self.ready_ms = at_ms;
    }

    /// Frames can be missing, so a member can be anywhere until a list or their next
    /// frame. Say this too for a process that resumes without its [`SavedRooms`].
    pub fn lose_sight(&mut self) {
        self.has_gap = true;
        for last in self.snapshots.values_mut() {
            last.is_current = false;
        }
        for place in self.places.values_mut() {
            place.is_current = false;
        }
    }

    /// The gateway resumed the session: it sent every missed frame, in order.
    pub fn resume(&mut self) {
        for session in self.open.values_mut() {
            session.resumed = true;
        }
    }

    /// Forget the starts from before a RESUME. A frame since then is missing.
    pub fn invalidate_resumed(&mut self, guild_id: Snowflake) {
        self.open
            .retain(|(guild, _), session| *guild != guild_id || !session.resumed);
    }

    pub fn snapshot(
        &mut self,
        guild_id: Snowflake,
        at_ms: i64,
        channels: HashMap<Snowflake, Snowflake>,
    ) {
        self.invalidate_resumed(guild_id);
        let snapshot = Snapshot {
            at_ms: Some(at_ms),
            channels,
            before_session: self.before_session,
            is_current: true,
        };
        self.snapshots.insert(guild_id, snapshot);
    }

    /// This process goes on from a checkpoint. It gets only the frames after it, so
    /// none is a copy of what was stored with it.
    pub fn restore(&mut self, guild_id: Snowflake, saved: &SavedRooms) {
        self.session_follows(saved.rows);
        let snapshot = Snapshot {
            at_ms: None,
            channels: saved.rooms.iter().copied().collect(),
            before_session: saved.rows,
            is_current: true,
        };
        self.snapshots.insert(guild_id, snapshot);
    }

    /// This process asked for its present session when these rows were stored
    /// already.
    pub fn session_follows(&mut self, rows: LastRows) {
        self.before_session = rows;
    }

    /// A frame shows the member in `channel`. A join needs the place before it, so say this
    /// after [`Self::start`]. See [`Seen::absent_ms`] for `absent_ms`.
    pub fn located(
        &mut self,
        guild_id: Snowflake,
        member_id: Snowflake,
        channel: Option<Snowflake>,
        absent_ms: Option<i64>,
    ) {
        // This soon after a leave that this process saw, it can be a repeat.
        let absent_ms = absent_ms.filter(|at_ms| {
            !self.leaves.iter().any(|((guild, member, _), leave)| {
                (*guild, *member) == (guild_id, member_id)
                    && (at_ms - leave.ended_ms).abs() <= RECEIPT_SKEW_MS
            })
        });
        let place = self.places.entry((guild_id, member_id)).or_default();
        *place = Place {
            channel,
            before_session: self.before_session,
            absent_ms: absent_ms.or(place.absent_ms),
            moves: false,
            is_current: true,
        };
    }

    /// The next leave of the member is a move. Say this before it, and
    /// [`Self::located`] after the join.
    pub fn moves(&mut self, guild_id: Snowflake, member_id: Snowflake) {
        let place = self.places.entry((guild_id, member_id)).or_default();
        place.moves = true;
    }

    /// Discord can send this again for someone who was a member already, or without the time.
    /// Only a join since READY shows that they were in no channel in this session.
    pub fn joined_server(
        &mut self,
        guild_id: Snowflake,
        member_id: Snowflake,
        joined_ms: Option<i64>,
        at_ms: Option<i64>,
    ) {
        let since_ready = self.ready_ms.zip(at_ms).map(|(ready, at)| ready..=at);
        // A time after `at_ms` is from a clock that is ahead of ours.
        if (since_ready.zip(joined_ms)).is_some_and(|(since, joined)| since.contains(&joined)) {
            self.located(guild_id, member_id, None, None);
        }
    }

    /// This ends an open visit. Discord sends the empty channel as well. `voice_generation`
    /// stays the same until a frame is missing.
    pub fn left_server(
        &mut self,
        guild_id: Snowflake,
        member_id: Snowflake,
        voice_generation: u64,
    ) {
        let key = (guild_id, member_id);
        if self.open.contains_key(&key) {
            self.left_server.insert(key, voice_generation);
        }
        self.located(guild_id, member_id, None, None);
    }

    /// Whether the visit before this voice frame has its end already, because the member left
    /// the server. Ask once for each frame.
    pub fn ended_by_server_leave(
        &mut self,
        guild_id: Snowflake,
        member_id: Snowflake,
        voice_generation: u64,
    ) -> bool {
        self.left_server.remove(&(guild_id, member_id)) == Some(voice_generation)
    }

    pub fn left(
        &mut self,
        guild_id: Snowflake,
        member_id: Snowflake,
        channel_id: Snowflake,
        leave: SeenLeave,
    ) {
        // See `history_from_ms`, which needs none that is older.
        self.leaves
            .retain(|_, old| (leave.ended_ms - old.ended_ms).abs() <= 2 * RECEIPT_SKEW_MS);
        self.leaves.insert((guild_id, member_id, channel_id), leave);
    }

    /// What this process saw before a leave from the channel.
    #[must_use]
    pub fn seen(&self, guild_id: Snowflake, member_id: Snowflake, channel_id: Snowflake) -> Seen {
        let last = self.snapshots.get(&guild_id);
        let place = self.places.get(&(guild_id, member_id));
        Seen {
            snapshot_ms: last.and_then(|last| last.at_ms),
            leave: (self.leaves.get(&(guild_id, member_id, channel_id))).copied(),
            absent_ms: place.and_then(|place| place.absent_ms),
            moves: place.is_some_and(|place| place.moves),
            can_be_mute: false,
            before_session: rows_before(last, place),
            before_start: LastRows::default(),
            other_bot_saved: false,
        }
    }

    /// The member in that channel is no sign that an earlier visit was over, unless a leave
    /// came after it.
    #[must_use]
    pub fn seen_before_join(
        &self,
        guild_id: Snowflake,
        member_id: Snowflake,
        channel_id: Snowflake,
    ) -> Seen {
        let seen = self.seen(guild_id, member_id, channel_id);
        let last = self.snapshots.get(&guild_id);
        let place = self.places.get(&(guild_id, member_id));
        let is_known =
            last.is_some_and(|last| last.is_current) || place.is_some_and(|place| place.is_current);
        let last = last.filter(|last| {
            last.channels.get(&member_id) != Some(&channel_id)
                || (seen.leave).is_some_and(|leave| last.at_ms <= Some(leave.ended_ms))
        });
        let absent = place.filter(|place| place.channel.is_none());
        let place = place.filter(|place| place.channel != Some(channel_id));
        Seen {
            snapshot_ms: last.and_then(|last| last.at_ms),
            absent_ms: absent.and_then(|place| place.absent_ms),
            moves: false,
            can_be_mute: self.has_gap && !is_known,
            before_session: rows_before(last, place),
            before_start: self.before_session,
            ..seen
        }
    }

    /// Forget a guild's measured starts when observation continuity is lost.
    /// This is not a leave: no end or duration can be inferred from the gap.
    pub fn invalidate_guild(&mut self, guild_id: Snowflake) {
        self.open.retain(|(guild, _), _| *guild != guild_id);
        self.left_server.retain(|(guild, _), _| *guild != guild_id);
        self.has_gap = true;
        if let Some(last) = self.snapshots.get_mut(&guild_id) {
            last.is_current = false;
        }
        for ((guild, _), place) in &mut self.places {
            place.is_current &= *guild != guild_id;
        }
    }

    /// Forget measured starts in a deleted channel, returning their members
    /// so the adapter can retire the associated serial chains as well.
    pub fn invalidate_channel(
        &mut self,
        guild_id: Snowflake,
        channel_id: Snowflake,
    ) -> Vec<Snowflake> {
        let mut members = Vec::new();
        self.open.retain(|(guild, member), session| {
            let affected = *guild == guild_id && session.channel_id == channel_id;
            if affected {
                members.push(*member);
            }
            !affected
        });
        members
    }

    /// How many sessions that can earn XP are held open. Diagnostics and tests.
    #[must_use]
    pub fn open_count(&self) -> usize {
        self.open
            .values()
            .filter(|session| !session.resumed)
            .count()
    }
}

fn rows_before(last: Option<&Snapshot>, place: Option<&Place>) -> LastRows {
    let rows = [
        last.map(|last| last.before_session),
        place.map(|place| place.before_session),
    ];
    rows.into_iter().flatten().max().unwrap_or_default()
}

/// Resolved end-of-session measurement (port of `FunnelHandlers.onVoiceLeave`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceEnd {
    /// Channel credited: the session's channel, falling back to the
    /// leave frame's channel when the start was never seen.
    pub channel_id: Snowflake,
    /// Stamped time: the leave time, or processing time when the leave
    /// timestamp was unparseable (TOG-7512 — never store garbage in the row).
    pub end_at: String,
    pub start_known: bool,
    pub started_at: Option<String>,
    /// Whole seconds, clamped at zero; `None` when unmeasurable.
    pub duration_seconds: Option<i64>,
}

/// Resolve a voice leave against the tracker. `at` is the leave frame's
/// timestamp; `now` is processing time for the TOG-7512 fallback.
#[must_use]
pub fn resolve_voice_end(
    open: Option<OpenSession>,
    leave_channel_id: Snowflake,
    at: &str,
    now: &str,
) -> VoiceEnd {
    let leave_ms = parse_iso_millis(at);
    let start_ms = open.as_ref().and_then(|o| parse_iso_millis(&o.started_at));
    let start_known = open.is_some() && leave_ms.is_some() && start_ms.is_some();
    let (started_at, duration_seconds) = if start_known {
        let (leave, start) = (leave_ms.unwrap_or(0), start_ms.unwrap_or(0));
        (
            open.as_ref().map(|o| o.started_at.clone()),
            Some((leave - start).div_euclid(1000).max(0)),
        )
    } else {
        (None, None)
    };
    VoiceEnd {
        channel_id: open.as_ref().map_or(leave_channel_id, |o| o.channel_id),
        end_at: if leave_ms.is_some() {
            at.to_owned()
        } else {
            now.to_owned()
        },
        start_known,
        started_at,
        duration_seconds,
    }
}

/// One interval in which the bot was not looking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlindWindow {
    pub start: String,
    pub end: String,
    pub gap_ms: i64,
}

/// A blind window plus the unknown-start ends attributed to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlindWindowCount {
    pub window: BlindWindow,
    /// `voice_session_end` rows with `start_known: false`. A count, never a mean.
    pub unknown_starts: usize,
}

/// Write-series cadence breach declaring a blind window (default suits an
/// approximately hourly series: twice the cadence tolerates one missed tick).
pub const DEFAULT_BLIND_WINDOW_MAX_GAP_MS: i64 = 2 * 60 * 60 * 1000;

/// Every gap between consecutive heartbeats wider than `max_gap_ms`,
/// oldest first. Dedupes, skips unparseable stamps, sorts.
#[must_use]
pub fn find_blind_windows(heartbeats: &[&str], max_gap_ms: i64) -> Vec<BlindWindow> {
    let mut times: Vec<(i64, &str)> = {
        let mut seen = std::collections::HashSet::new();
        heartbeats
            .iter()
            .filter(|s| seen.insert((*s).to_owned()))
            .filter_map(|s| parse_iso_millis(s).map(|t| (t, *s)))
            .collect()
    };
    times.sort();
    times
        .windows(2)
        .filter_map(|w| {
            let gap = w[1].0 - w[0].0;
            (gap > max_gap_ms).then(|| BlindWindow {
                start: w[0].1.to_owned(),
                end: w[1].1.to_owned(),
                gap_ms: gap,
            })
        })
        .collect()
}

/// Attribute each `start_known: false` end to the latest window that started
/// at or before it. Known-start ends, malformed stamps, and ends older than
/// every window are skipped (left unattributed, never guessed).
#[must_use]
pub fn count_unknown_starts_per_window(
    windows: &[BlindWindow],
    ends: &[(String, bool)],
) -> Vec<BlindWindowCount> {
    let starts: Vec<Option<i64>> = windows.iter().map(|w| parse_iso_millis(&w.start)).collect();
    let mut out: Vec<BlindWindowCount> = windows
        .iter()
        .cloned()
        .map(|window| BlindWindowCount {
            window,
            unknown_starts: 0,
        })
        .collect();
    for (at, start_known) in ends {
        if *start_known {
            continue;
        }
        let Some(t) = parse_iso_millis(at) else {
            continue;
        };
        let mut best: Option<usize> = None;
        for (i, s) in starts.iter().enumerate() {
            match s {
                Some(st) if *st <= t => best = Some(i),
                _ => break,
            }
        }
        if let Some(i) = best {
            out[i].unknown_starts += 1;
        }
    }
    out
}

/// The only two fields any duration average may read from an end row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceDurationRow {
    pub start_known: bool,
    pub duration_seconds: Option<f64>,
}

/// Parse one `voice_session_end` metadata blob. Accept finite numbers and
/// decimal numeric strings (including whitespace and exponents), not JavaScript
/// coercions of empty strings, booleans or containers into measured zeroes.
/// Unparseable metadata defaults to `start_known: true` with no duration:
/// never claim the start is unknown when the row itself is unreadable.
#[must_use]
pub fn parse_voice_end_metadata(metadata: Option<&serde_json::Value>) -> VoiceDurationRow {
    let Some(m) = metadata.and_then(serde_json::Value::as_object) else {
        return VoiceDurationRow {
            start_known: true,
            duration_seconds: None,
        };
    };
    let start_known = m.get("startKnown").and_then(serde_json::Value::as_bool) != Some(false);
    let duration_seconds = match m.get("durationSeconds") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => n.as_f64(),
        Some(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(_) => None,
    }
    .filter(|d| d.is_finite());
    VoiceDurationRow {
        start_known,
        duration_seconds,
    }
}

/// Durations that may enter a mean: known-start ends with a finite,
/// non-negative duration. Everything else is dropped, never zero-filled.
#[must_use]
pub fn known_voice_durations(rows: &[VoiceDurationRow]) -> Vec<f64> {
    rows.iter()
        .filter(|r| r.start_known)
        .filter_map(|r| r.duration_seconds)
        .filter(|d| d.is_finite() && *d >= 0.0)
        .collect()
}

/// Mean over known-start sessions only; `None` when none measured.
#[must_use]
pub fn average_known_voice_duration(rows: &[VoiceDurationRow]) -> Option<f64> {
    let known = known_voice_durations(rows);
    if known.is_empty() {
        return None;
    }
    Some(known.iter().sum::<f64>() / known.len() as f64)
}

/// Mean plus the two counts proving it honest.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceDurationSummary {
    pub average_seconds: Option<f64>,
    /// Known-start sessions with a usable duration that entered the mean.
    pub measured: usize,
    /// `start_known: false` ends excluded before averaging.
    pub excluded_unknown_starts: usize,
}

#[must_use]
pub fn summarize_voice_durations(rows: &[VoiceDurationRow]) -> VoiceDurationSummary {
    VoiceDurationSummary {
        average_seconds: average_known_voice_duration(rows),
        measured: known_voice_durations(rows).len(),
        excluded_unknown_starts: rows.iter().filter(|r| !r.start_known).count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_replace_and_close() {
        let mut t = VoiceSessionTracker::new();
        t.start(1, 2, 10, "2026-09-20T12:00:00.000Z".to_owned(), None);
        t.start(1, 2, 11, "2026-09-20T12:01:00.000Z".to_owned(), None);
        assert_eq!(t.open_count(), 1);
        let open = t.end(1, 2).expect("open");
        assert_eq!(open.channel_id, 11);
        assert!(t.end(1, 2).is_none());
    }

    #[test]
    fn a_resumed_start_lasts_until_a_frame_can_be_missing() {
        let at = "2026-09-20T12:00:00.000Z".to_owned();
        let mut t = VoiceSessionTracker::new();
        t.start(1, 2, 10, at.clone(), None);
        t.snapshot(1, 7, HashMap::new());
        assert_eq!(t.open_count(), 1);
        t.resume();
        t.start(1, 3, 10, at.clone(), None);
        t.start(4, 2, 10, at, None);
        t.resume();
        assert_eq!(t.open_count(), 0);
        assert!(t.end(1, 2).expect("resumed").resumed);
        t.snapshot(1, 8, HashMap::new());
        assert!(t.peek(1, 3).is_none());
        assert!(t.peek(4, 2).is_some());
    }

    #[test]
    fn a_snapshot_counts_after_a_gap_and_for_members_who_were_not_there() {
        let mut t = VoiceSessionTracker::new();
        assert_eq!(t.seen_before_join(1, 2, 10), Seen::default());
        t.snapshot(1, 7, HashMap::from([(2, 10)]));
        t.invalidate_guild(1);
        t.clear();
        let snapshot_ms = |member, channel| {
            let join = t.seen_before_join(1, member, channel).snapshot_ms;
            (join, t.seen(1, member, channel).snapshot_ms)
        };
        assert_eq!(snapshot_ms(2, 10), (None, Some(7)));
        assert_eq!(snapshot_ms(2, 11), (Some(7), Some(7)));
        assert_eq!(snapshot_ms(3, 10), (Some(7), Some(7)));
        assert_eq!(t.seen(4, 2, 10).snapshot_ms, None);
        for (ended_ms, snapshot_ms) in [(6, None), (8, Some(7))] {
            let started_ms = None;
            t.left(
                1,
                2,
                10,
                SeenLeave {
                    started_ms,
                    ended_ms,
                },
            );
            assert_eq!(t.seen_before_join(1, 2, 10).snapshot_ms, snapshot_ms);
        }
    }

    #[test]
    fn a_snapshot_says_what_was_stored_before_its_session() {
        let mut t = VoiceSessionTracker::new();
        t.session_follows(ROWS);
        assert_eq!(t.seen(1, 2, 10), Seen::default());
        t.snapshot(1, 7, HashMap::from([(2, 11)]));
        t.session_follows(LastRows::default());
        t.invalidate_guild(1);
        t.clear();
        assert_eq!(t.seen(1, 2, 10).before_session, ROWS);
        assert_eq!(t.seen_before_join(1, 2, 10).before_session, ROWS);
        assert_eq!(t.seen(1, 2, 11).before_session, ROWS);
        assert_eq!(t.seen_before_join(1, 2, 11), first_frame());
        assert_eq!(t.seen(4, 2, 10).before_session, LastRows::default());
        t.snapshot(1, 8, HashMap::new());
        assert_eq!(t.seen(1, 2, 10).before_session, LastRows::default());
    }

    const ROWS: LastRows = LastRows {
        events: 5,
        community_facts: 6,
    };

    fn first_frame() -> Seen {
        Seen {
            can_be_mute: true,
            ..Seen::default()
        }
    }

    #[test]
    fn only_the_first_frame_after_a_gap_can_be_a_mute() {
        type Change = fn(&mut VoiceSessionTracker);
        let changes: [(&str, Change, bool); 11] = [
            ("no gap yet", |_| {}, false),
            ("no saved rooms", VoiceSessionTracker::lose_sight, true),
            ("a list", |t| t.snapshot(1, 7, HashMap::new()), false),
            ("READY", |t| t.ready(Some(8)), true),
            ("someone else", |t| t.located(1, 3, None, None), true),
            ("a frame", |t| t.located(1, 2, None, None), false),
            ("RESUMED", VoiceSessionTracker::resume, false),
            ("another server was away", |t| t.invalidate_guild(4), false),
            ("the server was away", |t| t.invalidate_guild(1), true),
            ("a list", |t| t.snapshot(1, 9, HashMap::new()), false),
            ("the server was away", |t| t.invalidate_guild(1), true),
        ];
        let mut t = VoiceSessionTracker::new();
        for (name, change, expected) in changes {
            change(&mut t);
            let found = t.seen_before_join(1, 2, 10).can_be_mute;
            assert_eq!(found, expected, "{name}");
        }
        t.start(1, 2, 10, String::new(), None);
        t.located(1, 2, Some(10), None);
        assert!(t.end(1, 2).unwrap().seen.can_be_mute, "until its end");
        let changes: [(Change, bool); 3] = [
            (|_| {}, false),
            (|t| t.ready(None), true),
            (|t| t.invalidate_guild(1), true),
        ];
        for (change, expected) in changes {
            let mut t = VoiceSessionTracker::new();
            t.restore(1, &SavedRooms::default());
            change(&mut t);
            assert_eq!(t.seen_before_join(1, 2, 10).can_be_mute, expected);
        }
    }

    #[test]
    fn a_frame_shows_that_a_member_was_elsewhere_in_that_session() {
        let at = "2026-09-20T12:00:00.000Z".to_owned();
        let mut t = VoiceSessionTracker::new();
        t.ready(None);
        t.session_follows(ROWS);
        let first = Seen {
            before_start: ROWS,
            ..first_frame()
        };
        t.start(1, 2, 10, at.clone(), None);
        t.located(1, 2, Some(10), None);
        let known = Seen {
            can_be_mute: false,
            ..first
        };
        assert_eq!(t.seen_before_join(1, 2, 10), known);
        assert_eq!(t.seen_before_join(1, 2, 11).before_session, ROWS);
        assert_eq!(t.seen_before_join(1, 3, 11), first);
        assert_eq!(t.seen_before_join(4, 2, 11), first);
        assert_eq!(t.end(1, 2).unwrap().seen, first);

        let later = LastRows { events: 9, ..ROWS };
        t.session_follows(later);
        assert_eq!(t.seen_before_join(1, 2, 11).before_session, ROWS);
        assert_eq!(t.seen(1, 2, 10).before_session, ROWS);
        t.located(1, 2, Some(10), None);
        assert_eq!(t.seen_before_join(1, 2, 11).before_session, later);
        assert_eq!(
            t.seen_before_join(1, 2, 10).before_session,
            LastRows::default()
        );
        assert_eq!(t.seen(1, 2, 10).before_session, later);
        t.located(1, 2, None, Some(7));
        let seen = t.seen_before_join(1, 2, 10);
        assert_eq!((seen.absent_ms, seen.before_session), (Some(7), later));
        t.located(1, 2, Some(11), None);
        assert_eq!(t.seen_before_join(1, 2, 10).absent_ms, None);
        assert_eq!(t.seen(1, 2, 11).absent_ms, Some(7));
        t.start(1, 2, 10, at, None);
        t.session_follows(LastRows::default());
        let seen = Seen {
            before_session: later,
            before_start: later,
            ..Seen::default()
        };
        assert_eq!(t.end(1, 2).unwrap().seen, seen);
    }

    #[test]
    fn a_restart_goes_on_from_the_rows_of_its_checkpoint() {
        let mut t = VoiceSessionTracker::new();
        let saved = SavedRooms {
            rooms: vec![(2, 10)],
            rows: ROWS,
        };
        t.restore(1, &saved);
        let after = Seen {
            before_session: ROWS,
            ..Seen::default()
        };
        assert_eq!(t.seen(1, 2, 10), after);
        let join = Seen {
            before_start: ROWS,
            ..after
        };
        assert_eq!(t.seen_before_join(1, 2, 11), join);
        assert_eq!(t.seen_before_join(1, 3, 10), join);
        let here = t.seen_before_join(1, 2, 10);
        assert_eq!(here.before_session, LastRows::default());
        t.ready(None);
        assert_eq!(t.seen(1, 2, 10), Seen::default());
    }

    #[test]
    fn only_the_leave_of_a_move_is_one() {
        let mut t = VoiceSessionTracker::new();
        assert!(!t.seen(1, 2, 10).moves);
        t.moves(1, 2);
        assert!(t.seen(1, 2, 10).moves);
        assert!(!t.seen_before_join(1, 2, 11).moves);
        t.located(1, 2, Some(11), None);
        assert!(!t.seen(1, 2, 11).moves);
    }

    #[test]
    fn a_visit_keeps_the_leave_before_it() {
        let mut t = VoiceSessionTracker::new();
        let leave = SeenLeave {
            started_ms: Some(0),
            ended_ms: 450,
        };
        t.left(1, 2, 10, leave);
        t.start(1, 2, 10, "x".into(), None);
        assert_eq!(t.end(1, 2).unwrap().seen.leave, Some(leave));
    }

    #[test]
    fn a_server_leave_ends_a_visit_once() {
        const AT: &str = "2026-09-20T12:00:00.000Z";
        type Gap = fn(&mut VoiceSessionTracker);
        let mut t = VoiceSessionTracker::new();
        t.left_server(1, 2, 0);
        assert!(!t.ended_by_server_leave(1, 2, 0), "not in voice");
        let gaps: [(&str, Gap, u64, bool); 5] = [
            ("none", |_| {}, 0, true),
            ("RESUMED", VoiceSessionTracker::resume, 0, true),
            ("a missing frame", |_| {}, 1, false),
            ("READY", |t| t.ready(None), 0, false),
            ("the server was away", |t| t.invalidate_guild(1), 0, false),
        ];
        for (name, gap, generation, expected) in gaps {
            for member in [2, 3] {
                t.start(1, member, 10, AT.to_owned(), None);
                t.left_server(1, member, 0);
                t.end(1, member);
            }
            gap(&mut t);
            assert!(!t.ended_by_server_leave(1, 4, generation), "{name}");
            for member in [2, 3] {
                let found = t.ended_by_server_leave(1, member, generation);
                assert_eq!(found, expected, "{name}");
                assert!(!t.ended_by_server_leave(1, member, generation), "{name}");
            }
        }
    }

    #[test]
    fn only_a_server_join_since_ready_shows_that_a_member_was_in_no_channel() {
        let mut t = VoiceSessionTracker::new();
        t.session_follows(ROWS);
        let mut member = 0;
        let mut shows = |t: &mut VoiceSessionTracker, joined_ms, at_ms| {
            member += 1;
            t.joined_server(1, member, joined_ms, at_ms);
            t.seen_before_join(1, member, 10).before_session == ROWS
        };
        assert!(!shows(&mut t, Some(100), Some(100)), "before READY");
        t.ready(Some(100));
        for (joined_ms, at_ms, expected) in [
            (None, Some(200), false),
            (Some(99), Some(200), false),
            (Some(100), Some(200), true),
            (Some(200), Some(200), true),
            (Some(201), Some(200), false),
            (Some(100), None, false),
        ] {
            let found = shows(&mut t, joined_ms, at_ms);
            assert_eq!(found, expected, "{joined_ms:?} {at_ms:?}");
        }
        t.ready(Some(300));
        assert!(!shows(&mut t, Some(200), Some(400)), "the session before");
        t.located(1, 50, None, Some(7));
        t.joined_server(1, 50, Some(1), Some(400));
        let seen = t.seen_before_join(1, 50, 10);
        assert_eq!((seen.absent_ms, seen.before_session), (Some(7), ROWS));
    }

    #[test]
    fn a_repeated_leave_has_no_time_of_its_own() {
        let leave = SeenLeave {
            started_ms: None,
            ended_ms: 100,
        };
        let mut t = VoiceSessionTracker::new();
        t.left(1, 2, 10, leave);
        for (member, at_ms, absent_ms) in [
            (2, 100 + RECEIPT_SKEW_MS, None),
            (2, 101 + RECEIPT_SKEW_MS, Some(101 + RECEIPT_SKEW_MS)),
            (3, 100, Some(100)),
        ] {
            t.located(1, member, None, Some(at_ms));
            assert_eq!(t.seen_before_join(1, member, 11).absent_ms, absent_ms);
        }
        t.located(1, 3, None, None);
        assert_eq!(t.seen_before_join(1, 3, 11).absent_ms, Some(100));
    }

    #[test]
    fn a_seen_leave_outlasts_a_gap_and_is_dropped_after_some_seconds() {
        let leave = |ended_ms| SeenLeave {
            started_ms: None,
            ended_ms,
        };
        let mut t = VoiceSessionTracker::new();
        t.left(1, 2, 10, leave(1_000));
        t.left(1, 2, 10, leave(2_000));
        t.invalidate_guild(1);
        t.clear();
        assert_eq!(t.seen(1, 2, 10).leave, Some(leave(2_000)));
        for other in [(1, 2, 11), (1, 3, 10), (4, 2, 10)] {
            assert_eq!(t.seen(other.0, other.1, other.2).leave, None);
        }
        t.left(1, 3, 10, leave(12_000));
        assert_eq!(t.seen(1, 2, 10).leave, Some(leave(2_000)));
        t.left(1, 3, 10, leave(12_001));
        assert_eq!(t.seen(1, 2, 10).leave, None);
    }

    #[test]
    fn resolve_measured_and_unknown() {
        let open = OpenSession {
            channel_id: 10,
            started_at: "2026-09-20T12:00:00.000Z".to_owned(),
            session_key: None,
            resumed: false,
            seen: Seen::default(),
        };
        let end = resolve_voice_end(
            Some(open),
            99,
            "2026-09-20T12:05:30.000Z",
            "2026-09-20T12:05:31.000Z",
        );
        assert_eq!(
            end,
            VoiceEnd {
                channel_id: 10,
                end_at: "2026-09-20T12:05:30.000Z".to_owned(),
                start_known: true,
                started_at: Some("2026-09-20T12:00:00.000Z".to_owned()),
                duration_seconds: Some(330),
            }
        );
        let end = resolve_voice_end(None, 99, "2026-09-20T12:05:30.000Z", "now");
        assert!(!end.start_known && end.duration_seconds.is_none() && end.channel_id == 99);
        let end = resolve_voice_end(None, 99, "garbage", "2026-09-20T12:05:31.000Z");
        assert_eq!(end.end_at, "2026-09-20T12:05:31.000Z");
        assert!(!end.start_known);
        let open = OpenSession {
            channel_id: 10,
            started_at: "2026-09-20T12:06:00.000Z".to_owned(),
            session_key: None,
            resumed: false,
            seen: Seen::default(),
        };
        let end = resolve_voice_end(Some(open), 10, "2026-09-20T12:05:00.000Z", "now");
        assert_eq!(end.duration_seconds, Some(0));
    }

    /// Legacy `3c3e7e8` (#265): a leave stamp that does not parse must not
    /// fabricate a duration even when the session start WAS seen. The row is
    /// stamped with processing time and carries no start or duration.
    #[test]
    fn malformed_leave_with_open_session_is_unknown_start() {
        let open = OpenSession {
            channel_id: 10,
            started_at: "2026-09-20T12:00:00.000Z".to_owned(),
            session_key: Some("session-a".to_owned()),
            resumed: false,
            seen: Seen::default(),
        };
        let end = resolve_voice_end(Some(open), 99, "garbage", "2026-09-20T12:05:31.000Z");
        assert_eq!(
            end,
            VoiceEnd {
                channel_id: 10,
                end_at: "2026-09-20T12:05:31.000Z".to_owned(),
                start_known: false,
                started_at: None,
                duration_seconds: None,
            }
        );
    }

    /// The mirror case: a valid leave against a session whose recorded start
    /// is unreadable is also unmeasurable. The leave stamp is kept as is.
    #[test]
    fn malformed_open_start_with_valid_leave_is_unknown_start() {
        let open = OpenSession {
            channel_id: 10,
            started_at: "garbage".to_owned(),
            session_key: None,
            resumed: false,
            seen: Seen::default(),
        };
        let end = resolve_voice_end(
            Some(open),
            99,
            "2026-09-20T12:05:30.000Z",
            "2026-09-20T12:05:31.000Z",
        );
        assert_eq!(
            end,
            VoiceEnd {
                channel_id: 10,
                end_at: "2026-09-20T12:05:30.000Z".to_owned(),
                start_known: false,
                started_at: None,
                duration_seconds: None,
            }
        );
    }

    #[test]
    fn blind_windows_and_counts() {
        let hb = [
            "2026-09-20T10:00:00.000Z",
            "2026-09-20T11:00:00.000Z",
            "2026-09-20T14:30:00.000Z",
        ];
        let w = find_blind_windows(&hb, DEFAULT_BLIND_WINDOW_MAX_GAP_MS);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].gap_ms, 3 * 3600 * 1000 + 30 * 60 * 1000);
        let ends = vec![
            ("2026-09-20T15:00:00.000Z".to_owned(), false),
            ("2026-09-20T15:01:00.000Z".to_owned(), true),
            ("2026-09-19T09:00:00.000Z".to_owned(), false),
        ];
        let c = count_unknown_starts_per_window(&w, &ends);
        assert_eq!(c[0].unknown_starts, 1);
    }

    #[test]
    fn averages_filter_on_flag_not_null() {
        let rows = vec![
            VoiceDurationRow {
                start_known: true,
                duration_seconds: Some(60.0),
            },
            VoiceDurationRow {
                start_known: false,
                duration_seconds: Some(600.0),
            },
            VoiceDurationRow {
                start_known: true,
                duration_seconds: None,
            },
            VoiceDurationRow {
                start_known: true,
                duration_seconds: Some(-5.0),
            },
        ];
        assert_eq!(average_known_voice_duration(&rows), Some(60.0));
        assert_eq!(known_voice_durations(&rows), vec![60.0]);
        assert_eq!(
            summarize_voice_durations(&rows),
            VoiceDurationSummary {
                average_seconds: Some(60.0),
                measured: 1,
                excluded_unknown_starts: 1,
            }
        );
        let r = parse_voice_end_metadata(None);
        assert!(r.start_known && r.duration_seconds.is_none());
    }

    #[test]
    fn metadata_numbers_and_numeric_strings_enter_known_average() {
        for raw in ["600", r#""600""#, r#"" 600 ""#, r#""6e2""#] {
            let metadata: serde_json::Value =
                serde_json::from_str(&format!(r#"{{"durationSeconds":{raw}}}"#)).unwrap();
            let row = parse_voice_end_metadata(Some(&metadata));
            assert_eq!(
                row,
                VoiceDurationRow {
                    start_known: true,
                    duration_seconds: Some(600.0),
                },
                "{raw}"
            );
            assert_eq!(
                summarize_voice_durations(&[row]),
                VoiceDurationSummary {
                    average_seconds: Some(600.0),
                    measured: 1,
                    excluded_unknown_starts: 0,
                },
                "{raw}"
            );
        }
        for (duration, expected) in [
            (serde_json::json!(0), 0.0),
            (serde_json::json!("0"), 0.0),
            (serde_json::json!(60.5), 60.5),
            (serde_json::json!("60.5"), 60.5),
        ] {
            let metadata = serde_json::json!({"startKnown": true, "durationSeconds": duration});
            let row = parse_voice_end_metadata(Some(&metadata));
            assert_eq!(row.duration_seconds, Some(expected));
            assert_eq!(summarize_voice_durations(&[row]).measured, 1);
            assert_eq!(average_known_voice_duration(&[row]), Some(expected));
        }
    }

    #[test]
    fn metadata_average_excludes_unknown_numbers_and_numeric_strings() {
        let metadata = serde_json::json!([
            {"startKnown": true, "durationSeconds": 60},
            {"startKnown": true, "durationSeconds": "60"},
            {"startKnown": false, "durationSeconds": 600},
            {"startKnown": false, "durationSeconds": "600"},
            {"startKnown": false, "durationSeconds": null},
            {"startKnown": false},
            {"startKnown": true, "durationSeconds": null},
            {"startKnown": true},
            {"startKnown": true, "durationSeconds": -5},
            {"startKnown": true, "durationSeconds": "-5"},
            {"startKnown": true, "durationSeconds": "malformed"}
        ]);
        let rows: Vec<_> = metadata
            .as_array()
            .unwrap()
            .iter()
            .map(|m| parse_voice_end_metadata(Some(m)))
            .collect();
        assert_eq!(rows[2].duration_seconds, Some(600.0));
        assert_eq!(rows[3].duration_seconds, Some(600.0));
        assert_eq!(known_voice_durations(&rows), vec![60.0, 60.0]);
        assert_eq!(
            summarize_voice_durations(&rows),
            VoiceDurationSummary {
                average_seconds: Some(60.0),
                measured: 2,
                excluded_unknown_starts: 4,
            }
        );
        assert_eq!(
            summarize_voice_durations(&rows[2..]),
            VoiceDurationSummary {
                average_seconds: None,
                measured: 0,
                excluded_unknown_starts: 4,
            }
        );
    }

    #[test]
    fn metadata_invalid_durations_never_become_measured_zeroes() {
        for raw in [
            r#"{"durationSeconds":null}"#,
            "{}",
            r#"{"durationSeconds":-5}"#,
            r#"{"durationSeconds":"-5"}"#,
            r#"{"durationSeconds":"NaN"}"#,
            r#"{"durationSeconds":"Infinity"}"#,
            r#"{"durationSeconds":"1e999"}"#,
            r#"{"durationSeconds":"600s"}"#,
            r#"{"durationSeconds":""}"#,
            r#"{"durationSeconds":"   "}"#,
            r#"{"durationSeconds":"0x258"}"#,
            r#"{"durationSeconds":"0o1130"}"#,
            r#"{"durationSeconds":"0b1001011000"}"#,
            r#"{"durationSeconds":true}"#,
            r#"{"durationSeconds":false}"#,
            r#"{"durationSeconds":[]}"#,
            r#"{"durationSeconds":[600]}"#,
            r#"{"durationSeconds":{}}"#,
            "null",
            "[]",
            "600",
            r#""malformed""#,
            "not json",
            r#"{"durationSeconds":600"#,
        ] {
            let metadata = serde_json::from_str(raw).ok();
            let row = parse_voice_end_metadata(metadata.as_ref());
            assert!(row.start_known, "{raw}");
            assert_eq!(
                summarize_voice_durations(&[row]),
                VoiceDurationSummary {
                    average_seconds: None,
                    measured: 0,
                    excluded_unknown_starts: 0,
                },
                "{raw}"
            );
        }
    }
}
