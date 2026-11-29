//! Pure policy for lobby starter credit and Rooms Sparked.

use std::ops::Range;

use crate::{leveling::season_id_for_ms, self_roles::DISCORD_EPOCH_MS, voice_config::ChannelKind};

pub const SOLO_VOICE_XP_PER_MINUTE: u64 = 2;
pub const SOLO_VOICE_MIN_BLOCK_SECONDS: u64 = 300;
pub const SOLO_VOICE_DAILY_CAP_MINUTES: u64 = 60;
pub const SOLO_VOICE_DAILY_CAP_XP: u64 = SOLO_VOICE_DAILY_CAP_MINUTES * SOLO_VOICE_XP_PER_MINUTE;
pub const SOLO_STREAK_MIN_MINUTES: u64 = 15;
pub const SPARK_MIN_SOLO_LEAD_SECONDS: u64 = 120;
pub const SPARK_MIN_OVERLAP_SECONDS: u64 = 300;
pub const SPARK_ROOM_REARM_SECONDS: u64 = 900;
pub const SPARK_STARTER_XP: u64 = 75;
pub const SPARK_JOINER_XP: u64 = 50;
pub const SPARK_SESSION_BOOST_SECONDS: u64 = 1800;
pub const SPARK_BOOST_DAILY_CAP_XP: u64 = 60;
pub const SPARK_PAIR_COOLDOWN_SECONDS: u64 = 14_400;
pub const SPARK_MEMBER_DAILY_CAP: u64 = 3;
pub const SPARK_MIN_ACCOUNT_AGE_DAYS: u64 = 7;

pub const P0_KEY: &str = "TWO_VOICE_LOBBY_BEACON_P0";

/// Gate P0 requires explicit activation and live retention.
pub fn activation_enabled(p0: Option<&str>, retention: Option<&str>) -> bool {
    p0 == Some("1") && retention == Some("execute")
}

const DAY_MS: u64 = 86_400_000;
const BLOCK_MS: u64 = SOLO_VOICE_MIN_BLOCK_SECONDS * 1000;
const REARM_MS: u64 = SPARK_ROOM_REARM_SECONDS * 1000;

#[derive(Clone, Copy, Debug, Default)]
pub struct Room {
    pub kind: Option<ChannelKind>,
    pub is_afk: bool,
    pub is_creator: bool,
    pub private: bool,
    pub user_limit: Option<u64>,
    /// An explicit View Channel or Connect denial for everyone or the default member role.
    pub entry_denied: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Member {
    pub id: u64,
    pub is_bot: bool,
    pub pending: bool,
    pub suppress: bool,
    pub self_deaf: bool,
    pub deaf: bool,
}

impl Room {
    pub fn is_open(self) -> bool {
        matches!(self.kind, Some(ChannelKind::Voice | ChannelKind::Stage))
            && !(self.is_afk || self.is_creator || self.private || self.entry_denied)
            && self.user_limit != Some(1)
    }

    /// Manual status, missing presence and self-mute leave eligibility unchanged.
    pub fn eligible(self, member: Member) -> bool {
        self.is_open()
            && !(member.is_bot || member.pending || member.self_deaf || member.deaf)
            && (self.kind != Some(ChannelKind::Stage) || !member.suppress)
    }
}

/// XP and the audit decision tag.
pub type XpAward = (u64, &'static str);

#[derive(Debug, PartialEq, Eq)]
pub struct SoloDay {
    pub utc_day: u64,
    pub eligible_solo_seconds: u64,
    pub blocks: u64,
}

impl SoloDay {
    /// Aggregate this day's blocks into one award or cap audit for the flush.
    pub fn award(&self, cap_minutes: u64, awarded_xp: u64) -> Option<XpAward> {
        let cap = cap_minutes.clamp(SOLO_VOICE_DAILY_CAP_MINUTES, 90) * SOLO_VOICE_XP_PER_MINUTE;
        let block_xp = SOLO_VOICE_MIN_BLOCK_SECONDS / 60 * SOLO_VOICE_XP_PER_MINUTE;
        let requested = self.blocks.saturating_mul(block_xp);
        match (self.blocks, requested.min(cap.saturating_sub(awarded_xp))) {
            (0, _) => None,
            (_, 0) => Some((0, "solo_daily_cap")),
            (_, xp) => Some((xp, "solo_block")),
        }
    }
}

/// Split eligible seconds at midnight. Credit a block's XP on the UTC day
/// containing its last millisecond.
pub fn solo_days(interval: Range<u64>) -> impl Iterator<Item = SoloDay> {
    let Range { start, end } = interval;
    (start / DAY_MS..end.div_ceil(DAY_MS))
        .take_while(move |_| start < end)
        .map(move |utc_day| {
            let from = utc_day * DAY_MS;
            let to = end.min(from.saturating_add(DAY_MS));
            SoloDay {
                utc_day,
                eligible_solo_seconds: to / 1000 - start.max(from) / 1000,
                blocks: (to - start) / BLOCK_MS - from.saturating_sub(start) / BLOCK_MS,
            }
        })
}

/// A member ID and the timestamp range of their newly completed blocks.
pub type SoloFlush = (u64, Range<u64>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparkCandidate {
    pub starter_id: u64,
    pub joiner_id: u64,
    pub solo_eligible_since_ms: u64,
    pub overlap_since_ms: u64,
}

impl SparkCandidate {
    pub fn pair(self) -> (u64, u64) {
        let mut pair = [self.starter_id, self.joiner_id];
        pair.sort_unstable();
        (pair[0], pair[1])
    }

    pub fn matured_at_ms(self) -> u64 {
        let overlap_ms = SPARK_MIN_OVERLAP_SECONDS * 1000;
        self.overlap_since_ms.saturating_add(overlap_ms)
    }

    /// Read the latest pair award and both combined UTC-day role counts in the
    /// award transaction. Serialize that transaction by pair and both members.
    pub fn awards(self, last_pair_at: Option<u64>, daily_counts: [u64; 2]) -> Option<[XpAward; 2]> {
        let now = self.matured_at_ms();
        let pair_allowed = last_pair_at.is_none_or(|last| {
            now / DAY_MS != last / DAY_MS
                && now.saturating_sub(last) >= SPARK_PAIR_COOLDOWN_SECONDS * 1000
        });
        let (first, last) = self.pair();
        let oldest_allowed = now.saturating_sub(SPARK_MIN_ACCOUNT_AGE_DAYS * DAY_MS);
        let [starter_count, joiner_count] = daily_counts;
        (pair_allowed
            && starter_count.max(joiner_count) < SPARK_MEMBER_DAILY_CAP
            && first != 0
            && first != last
            && (last >> 22) + DISCORD_EPOCH_MS <= oldest_allowed)
            .then_some([
                (SPARK_STARTER_XP, "spark_starter"),
                (SPARK_JOINER_XP, "spark_joiner"),
            ])
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SparkState {
    #[default]
    Empty,
    /// Starter ID and start of eligible solo time.
    SoloSeeding(u64, u64),
    PendingSpark(SparkCandidate),
    /// Maturation time and optional solo rearm deadline. Empty rooms rearm immediately.
    Sparked(u64, Option<u64>),
}

#[derive(Debug, Default)]
pub struct ChannelState {
    spark: SparkState,
    // Member and cursor for completed solo blocks.
    solo: Option<(u64, u64)>,
    last_ms: u64,
    humans: usize,
}

impl ChannelState {
    /// Drop unflushed continuity on Ready or Resumed. Drop the channel
    /// state entirely on GuildDelete or ChannelDelete.
    pub fn discard_unflushed(&mut self) {
        self.solo = None;
        self.spark = match self.spark {
            SparkState::Sparked(at, _) => SparkState::Sparked(at, None),
            _ => SparkState::Empty,
        };
    }

    /// Supply complete snapshots on a nondecreasing clock. Set entrant only for a join.
    pub fn observe(
        &mut self,
        now_ms: u64,
        room: Room,
        members: &[Member],
        entrant: Option<u64>,
    ) -> (Option<SoloFlush>, Option<SparkCandidate>) {
        use SparkState::{Empty, PendingSpark, SoloSeeding, Sparked};
        if now_ms < self.last_ms {
            return (None, None);
        }
        self.last_ms = now_ms;
        let humans = members.iter().filter(|m| !m.is_bot).count();
        let mut eligible = members.iter().copied().filter(|&m| room.eligible(m));
        let solo = match (eligible.next(), eligible.next()) {
            (Some(m), None) => Some(m.id),
            _ => None,
        };
        let has = |id| members.iter().any(|&m| m.id == id && room.eligible(m));
        let prior_solo = self.solo.map(|(id, _)| id);
        let fresh = solo.map_or(Empty, |id| SoloSeeding(id, now_ms));
        let candidate = match self.spark {
            PendingSpark(p) if now_ms - p.overlap_since_ms >= SPARK_MIN_OVERLAP_SECONDS * 1000 => {
                self.spark = Sparked(p.matured_at_ms(), None);
                Some(p)
            }
            _ => None,
        };
        if let (Sparked(_, Some(at)), Some(id)) = (self.spark, prior_solo) {
            if now_ms >= at {
                self.spark = SoloSeeding(id, at - REARM_MS);
            }
        }
        let joined = entrant.filter(|&id| self.humans == 1 && humans == 2 && has(id));
        self.humans = humans;
        self.spark = match (self.spark, joined) {
            (SoloSeeding(starter_id, since), Some(joiner_id))
                if joiner_id != starter_id
                    && has(starter_id)
                    && now_ms - since >= SPARK_MIN_SOLO_LEAD_SECONDS * 1000 =>
            {
                PendingSpark(SparkCandidate {
                    starter_id,
                    joiner_id,
                    solo_eligible_since_ms: since,
                    overlap_since_ms: now_ms,
                })
            }
            (SoloSeeding(id, _), _) if solo == Some(id) => self.spark,
            (PendingSpark(p), _) if has(p.starter_id) && has(p.joiner_id) => self.spark,
            (PendingSpark(p), _) if solo == Some(p.starter_id) => {
                SoloSeeding(p.starter_id, p.solo_eligible_since_ms)
            }
            (Sparked(at, rearm), _) if humans != 0 => {
                let rearm = rearm.filter(|_| solo == prior_solo);
                let deadline = rearm.unwrap_or(now_ms.saturating_add(REARM_MS));
                Sparked(at, solo.map(|_| deadline))
            }
            _ => fresh,
        };
        let flush = self.solo.and_then(|(id, start)| {
            let end = now_ms - (now_ms - start) % BLOCK_MS;
            self.solo = Some((id, end));
            (start < end).then_some((id, start..end))
        });
        if solo != prior_solo {
            self.solo = solo.map(|id| (id, now_ms));
        }
        (flush, candidate)
    }
}

pub fn qualified_starter_day(eligible_solo_seconds: u64, sparks_started: u64) -> bool {
    eligible_solo_seconds >= SOLO_STREAK_MIN_MINUTES * 60 || sparks_started > 0
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StarterProgress {
    pub current_streak_days: u64,
    pub best_streak_days: u64,
    pub solo_seed_days_season: u64,
}

/// Count distinct days by leveling season, with a streak live through yesterday.
pub fn starter_progress(mut qualified_days: Vec<u64>, now_ms: u64) -> StarterProgress {
    qualified_days.sort_unstable();
    qualified_days.dedup();
    let today = now_ms / DAY_MS;
    let season = |ms| season_id_for_ms(i64::try_from(ms).unwrap_or(i64::MAX));
    let current_season = season(now_ms);
    let mut progress = StarterProgress::default();
    let mut previous = None;
    for day in qualified_days.into_iter().take_while(|&day| day <= today) {
        if previous.and_then(|last: u64| last.checked_add(1)) != Some(day) {
            progress.current_streak_days = 0;
        }
        progress.current_streak_days += 1;
        progress.best_streak_days = progress.best_streak_days.max(progress.current_streak_days);
        progress.solo_seed_days_season += u64::from(season(day * DAY_MS) == current_season);
        previous = Some(day);
    }
    if previous.is_some_and(|day| today - day > 1) {
        progress.current_streak_days = 0;
    }
    progress
}

/// Counts are scoped to the configured founding window, including its early
/// closure when the weekly voice membership threshold is met.
pub fn founding_regular(is_bot: bool, starter_days: u64, rooms_sparked: u64) -> bool {
    !is_bot && (starter_days >= 5 || rooms_sparked >= 3)
}

pub fn lobby_starter_tier(starter_days: u64, rooms_sparked: u64) -> &'static str {
    match (starter_days, rooms_sparked) {
        (_, 25..) => "beacon",
        (_, 10..) => "igniter",
        (5.., _) | (_, 3..) => "spark",
        _ => "none",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: u64) -> Member {
        Member {
            id,
            ..Member::default()
        }
    }

    fn open_room() -> Room {
        Room {
            kind: Some(ChannelKind::Voice),
            ..Room::default()
        }
    }

    #[test]
    fn solo_blocks_close_and_discard() {
        let mut state = ChannelState::default();
        let room = open_room();
        let [mut m, mut bot] = [1, 2].map(member);
        bot.is_bot = true;
        let start = DAY_MS - 120_000;
        state.observe(start, room, &[m, bot], None);
        assert!(state.observe(DAY_MS, room, &[m], None).0.is_none());
        let (_, interval) = state.observe(start + BLOCK_MS, room, &[m], None).0.unwrap();
        let days: Vec<_> = solo_days(interval).collect();
        assert_eq!((days[0].eligible_solo_seconds, days[0].blocks), (120, 0));
        assert_eq!((days[1].eligible_solo_seconds, days[1].blocks), (180, 1));
        assert_eq!(days[1].award(60, 120), Some((0, "solo_daily_cap")));
        assert_eq!(days[1].award(90, 120), Some((10, "solo_block")));
        let mut afk = room;
        afk.is_afk = true;
        state.observe(start + BLOCK_MS, afk, &[m], None);
        let after_afk = start + BLOCK_MS * 2;
        assert!(state.observe(after_afk, room, &[m], None).0.is_none());
        afk.is_afk = false;
        afk.private = true;
        assert!(!afk.eligible(m));
        m.self_deaf = true;
        assert!(!room.eligible(m));
        state.discard_unflushed();
        assert!(state.observe(DAY_MS * 2, room, &[m], None).0.is_none());
    }

    #[test]
    fn spark_keeps_original_pair_and_rearms() {
        let mut state = ChannelState::default();
        let [s, j, k] = [1, 2, 3].map(member);
        let room = open_room();
        let mut at = |seconds: u64, members: &[Member], entrant| {
            state.observe(seconds * 1000, room, members, entrant).1
        };
        at(0, &[s], Some(s.id));
        at(120, &[s, j], Some(j.id));
        at(150, &[s], None);
        at(160, &[s, k], Some(k.id));
        assert!(at(459, &[s, k, j], Some(j.id)).is_none());
        assert_eq!(at(460, &[s, k, j], None).unwrap().pair(), (1, 3));
        at(500, &[s], None);
        at(1400, &[s, j], Some(j.id));
        assert_eq!(at(1700, &[s, j], None).unwrap().pair(), (1, 2));
    }

    #[test]
    fn spark_awards_apply_pair_member_and_account_caps() {
        let now = DISCORD_EPOCH_MS + 8 * DAY_MS;
        let mut candidate = SparkCandidate {
            starter_id: (DAY_MS << 22) + 1,
            joiner_id: 1,
            solo_eligible_since_ms: 0,
            overlap_since_ms: now - 300_000,
        };
        assert_eq!(candidate.pair(), (1, candidate.starter_id));
        let awards = candidate.awards(None, [2, 2]).unwrap();
        assert_eq!(awards, [(75, "spark_starter"), (50, "spark_joiner")]);
        assert!(candidate.awards(Some(now - 3_600_000), [0, 0]).is_none());
        assert!(candidate.awards(None, [0, 3]).is_none());
        candidate.starter_id += 1 << 22;
        assert!(candidate.awards(None, [0, 0]).is_none());
        candidate.overlap_since_ms += 18_000_000;
        assert!(candidate.awards(Some(now), [0, 0]).is_none());
    }

    #[test]
    fn progression_counts_days_across_streak_breaks() {
        assert!(!qualified_starter_day(899, 0));
        assert!(qualified_starter_day(900, 0) && qualified_starter_day(0, 1));
        let progress = starter_progress(vec![9, 7, 7, 8, 12], 12 * DAY_MS);
        assert_eq!(progress.current_streak_days, 1);
        assert_eq!(progress.best_streak_days, 3);
        assert_eq!(progress.solo_seed_days_season, 4);
        assert!(founding_regular(false, 5, 0) && founding_regular(false, 0, 3));
        assert!(!founding_regular(true, 5, 3));
        let tiers = [2, 3, 10, 25].map(|n| lobby_starter_tier(0, n));
        assert_eq!(tiers, ["none", "spark", "igniter", "beacon"]);
    }
}
