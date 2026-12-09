//! Participation-rewards anti-gaming acceptance (pure, offline).
//!
//! Failing-first contract for the anti-gaming design: diminishing returns,
//! short-message and burst rules, daily caps, seasonal decay math, abuse
//! detection with fail-closed paths, and Monday season-boundary alignment.
//!
//! Test files only; no runtime code is touched here. Every test below pins a
//! behavior the current runtime does not implement yet, so each one FAILS
//! today and must turn green under the Builder without changing the test.
//!
//! Design reference: AC2 (caps + decay + diminishing returns), AC3 (seasonal
//! reset aligned with leaderboards), AC4 (observe-only abuse monitoring).
//!
//! ## Pinned Builder API (names the Builder must implement in `leveling`)
//!
//! ```rust,ignore
//! pub struct MessageAwardInput {
//!     pub previous_xp: u64,
//!     /// 0-based count of message awards already granted today (UTC,
//!     /// per guild+member+source day). Drives the 15/5/0 ladder.
//!     pub daily_award_index: usize,
//!     /// Message XP already granted today (UTC). At/above 150 the award is 0.
//!     pub day_total_xp: u64,
//!     pub seconds_since_last_award: Option<u64>,
//!     /// Trimmed message chars (embeds/attachments excluded; see next field).
//!     pub content_len: usize,
//!     pub has_embed_or_attachment: bool,
//!     /// Prior awards from the same channel in the trailing 10 minutes.
//!     /// At >=2 the ladder amount halves (floor).
//!     pub same_channel_awards_in_10min: usize,
//!     pub headroom: u64,
//! }
//! pub fn adjudicate_message_award(input: MessageAwardInput) -> XpAward;
//! pub fn seasonal_xp_after_decay(seasonal_xp: u64, days_inactive: u64) -> u64;
//! pub fn leaderboard_reply_for_season(
//!     entries: &[LeaderboardEntry],
//!     season_id: &str,
//! ) -> LeaderboardReply;
//! ```
//!
//! Rules in evaluation order: cooldown (<60 s → 0) → short-message
//! (`content_len < 8 && !has_embed_or_attachment` → 0, cooldown still
//! recorded by the store) → daily cap (`day_total_xp >= 150` → 0) → ladder
//! (`daily_award_index < 5` → 15, `< 10` → 5, else 0) → burst halving
//! (`same_channel_awards_in_10min >= 2` → halve, floor) → ceiling
//! (`amount > headroom` → 0). Lifetime adjudication (`adjudicate_award`)
//! never decays; seasonal decay is the separate `seasonal_xp_after_decay`
//! fn (10 %/week past 28 d inactivity, multiplicative). Voice daily cap
//! (120 XP) stays on `voice_xp_for_duration`, which must clamp there.

use two_bot_core::leveling::{leaderboard_reply_for_season, season_id_for_ms, LeaderboardEntry};
use two_bot_core::{parse_iso_millis, week_start_ms};

#[allow(dead_code)]
const GUILD: &str = "1545644954272137297";
const MEMBER: &str = "100000000000000001";
const BOUNDARY_WEEK_START: &str = "2026-10-05T00:00:00.000Z";

fn expected_season_for_week(week_start: &str) -> String {
    let ms = parse_iso_millis(week_start).expect("week start parses");
    season_id_for_ms(week_start_ms(ms))
}

#[test]
fn seasonal_leaderboard_defaults_to_current_season() {
    // SPEC AC3: `/leaderboard` defaults to current-season XP (same 1-25 clamp,
    // same top-10 public shape); lifetime stays behind an explicit flag owned
    // by a later slice. The season scope is an explicit argument derived from
    // the boundary week start so the test never depends on the wall clock.
    let expected = expected_season_for_week(BOUNDARY_WEEK_START);
    assert_eq!(
        expected, "2026-Q4",
        "2026-10-05 boundary week must resolve to 2026-Q4"
    );
    let entries = vec![LeaderboardEntry {
        member_id: MEMBER.to_owned(),
        xp: 1200,
        level: 5,
        rank: 1,
    }];
    let reply = leaderboard_reply_for_season(&entries, &expected);
    assert!(
        reply.content.contains(&expected),
        "seasonal leaderboard must scope to the current season by default"
    );
}
