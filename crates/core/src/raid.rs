//! Join-burst detection and join-risk evidence, without runtime activation.
//!
//! Frozen legacy source: `two-bot@d5d1179348feb9157bcac8c875de9399d4f5c76a`,
//! `analytics/raidWatch.ts` and `moderation/{containment,containmentStore}.ts`.
//! Raid state is deliberately volatile; join-risk counts and persistence claims
//! must come from a serialized durable store. Neither path mutates members.

use std::collections::HashMap;

use crate::funnel::format_iso_millis;
use crate::onboarding::MentionPolicy;
use crate::temporal::{Moment, Span};

pub const DEFAULT_RAID_WINDOW_SECONDS: f64 = 60.0;
pub const DEFAULT_RAID_THRESHOLD: f64 = 5.0;
pub const DEFAULT_RAID_COOLDOWN_SECONDS: f64 = 900.0;
pub const DEFAULT_RAID_MAX_IDS: usize = 50;
pub const DEFAULT_JOIN_RISK_WINDOW_SECONDS: f64 = 60.0;
pub const DEFAULT_JOIN_RISK_THRESHOLD: f64 = 5.0;
const DEFAULT_RAID_WINDOW_MS: u64 = 60_000;
const DEFAULT_RAID_COOLDOWN_MS: u64 = 900_000;
const DAY_MS: i128 = 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RaidConfigError {
    #[error("join window must be finite and positive")]
    Window,
    #[error("join threshold must be finite and positive")]
    Threshold,
    #[error("raid cooldown must be finite and nonnegative")]
    Cooldown,
}

/// One live-settings snapshot, supplied once per observation. Fractional
/// thresholds/windows are supported, as in legacy numeric readers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RaidTuning {
    window: Span,
    threshold: f64,
}

impl Default for RaidTuning {
    fn default() -> Self {
        Self {
            window: Span::from_millis(DEFAULT_RAID_WINDOW_MS),
            threshold: DEFAULT_RAID_THRESHOLD,
        }
    }
}

impl RaidTuning {
    pub fn new(window_seconds: f64, threshold: f64) -> Result<Self, RaidConfigError> {
        let window = Span::ceil_from_seconds(window_seconds)
            .filter(|window| *window > Span::from_millis(0))
            .ok_or(RaidConfigError::Window)?;
        if !threshold.is_finite() || threshold <= 0.0 {
            return Err(RaidConfigError::Threshold);
        }
        Ok(Self { window, threshold })
    }

    #[must_use]
    pub fn window_seconds(self) -> f64 {
        self.window.seconds_for_display()
    }

    #[must_use]
    pub fn threshold(self) -> f64 {
        self.threshold
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RaidAlert {
    pub guild_id: String,
    pub count: usize,
    pub window_seconds: f64,
    pub first_join_at: String,
    pub last_join_at: String,
    pub span_seconds: u64,
    pub member_ids: Vec<String>,
    pub truncated: bool,
    pub repeat: bool,
    /// The bot must not record some of these joins. The alert has their number and
    /// no IDs or join times, also not of the others.
    pub count_only: bool,
}

/// A staff/log message proposal, not permission to post. The shared executor
/// must preserve `MentionPolicy::None` (empty parse AND no explicit recipients).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaffAlertMessage {
    pub content: String,
    pub mentions: MentionPolicy,
}

impl RaidAlert {
    #[must_use]
    pub fn staff_message(&self) -> StaffAlertMessage {
        let when = if self.span_seconds <= 1 {
            "within a second".to_owned()
        } else {
            format!("in {}s", self.span_seconds)
        };
        let head = if self.repeat {
            format!(
                "**Join burst still going** - {} more joins {when}.",
                self.count
            )
        } else {
            format!(
                "**Join burst** - {} accounts joined {when} (threshold: 5 in {}s).",
                self.count, self.window_seconds
            )
        };
        if self.count_only {
            return StaffAlertMessage {
                content: [
                    head,
                    String::new(),
                    "Some accounts were not recorded, so this alert names nobody.".into(),
                    String::new(),
                    "This is an alert only - the bot has kicked, banned and messaged nobody."
                        .into(),
                    "Next: 1. Sort the member list by join date to see who joined.".into(),
                    "2. If it is a raid, Server Settings -> Safety Setup -> pause invites.".into(),
                ]
                .join("\n"),
                mentions: MentionPolicy::None,
            };
        }
        let ids = self
            .member_ids
            .iter()
            .map(|id| format!("`{id}`"))
            .collect::<Vec<_>>()
            .join(" ");
        let more = if self.truncated {
            format!(" ...and {} more", self.count - self.member_ids.len())
        } else {
            String::new()
        };
        StaffAlertMessage {
            content: [
                head,
                format!("First {}, last {}.", self.first_join_at, self.last_join_at),
                String::new(),
                format!("IDs: {ids}{more}"),
                String::new(),
                "This is an alert only - the bot has kicked, banned and messaged nobody.".into(),
                "Next: 1. Review join-attribution evidence to see which invite sent them.".into(),
                "2. If it is a raid, Server Settings -> Safety Setup -> pause invites.".into(),
            ]
            .join("\n"),
            mentions: MentionPolicy::None,
        }
    }
}

#[derive(Debug, Clone)]
struct RecentJoin {
    /// Unknown for a join that the bot must not record.
    member_id: Option<String>,
    at: Moment,
}

#[derive(Debug, Clone)]
pub struct RaidWatch {
    cooldown: Span,
    max_ids: usize,
    recent: HashMap<String, Vec<RecentJoin>>,
    last_alert_at: HashMap<String, Moment>,
}

impl Default for RaidWatch {
    fn default() -> Self {
        Self {
            cooldown: Span::from_millis(DEFAULT_RAID_COOLDOWN_MS),
            max_ids: DEFAULT_RAID_MAX_IDS,
            recent: HashMap::new(),
            last_alert_at: HashMap::new(),
        }
    }
}

impl RaidWatch {
    pub fn new(cooldown_seconds: f64, max_ids: usize) -> Result<Self, RaidConfigError> {
        Ok(Self {
            cooldown: Span::ceil_from_seconds(cooldown_seconds).ok_or(RaidConfigError::Cooldown)?,
            max_ids,
            recent: HashMap::new(),
            last_alert_at: HashMap::new(),
        })
    }

    /// The adapter supplies non-bot joins and valid epoch milliseconds. Pruning
    /// uses the newest occurrence, not the processing clock. Returning an alert
    /// consumes its cooldown, even if delivery later fails or is disabled.
    pub fn observe(
        &mut self,
        guild_id: &str,
        member_id: &str,
        at_ms: i64,
        tuning: RaidTuning,
    ) -> Option<RaidAlert> {
        self.observe_at(
            guild_id,
            member_id,
            Moment::from_unix_millis(at_ms)?,
            tuning,
        )
    }

    fn observe_at(
        &mut self,
        guild_id: &str,
        member_id: &str,
        at: Moment,
        tuning: RaidTuning,
    ) -> Option<RaidAlert> {
        let known = self.recent.get(guild_id).is_some_and(|list| {
            list.iter()
                .any(|row| row.member_id.as_deref() == Some(member_id))
        });
        if known {
            return None;
        }
        self.count(guild_id, Some(member_id.to_owned()), at, tuning)
    }

    /// [`Self::observe`] for a join that the bot must not record. The caller passes
    /// each account once.
    pub fn observe_unrecorded(
        &mut self,
        guild_id: &str,
        at_ms: i64,
        tuning: RaidTuning,
    ) -> Option<RaidAlert> {
        self.count(guild_id, None, Moment::from_unix_millis(at_ms)?, tuning)
    }

    fn count(
        &mut self,
        guild_id: &str,
        member_id: Option<String>,
        at: Moment,
        tuning: RaidTuning,
    ) -> Option<RaidAlert> {
        let list = self.recent.entry(guild_id.to_owned()).or_default();
        list.push(RecentJoin { member_id, at });
        list.sort_by_key(|row| row.at);
        let newest = list.last()?.at;
        list.retain(|row| newest.elapsed_since(row.at) < tuning.window);
        if (list.len() as f64) < tuning.threshold {
            return None;
        }
        let last = self.last_alert_at.get(guild_id).copied();
        if last.is_some_and(|last| newest < last || newest.elapsed_since(last) < self.cooldown) {
            return None;
        }
        self.last_alert_at.insert(guild_id.to_owned(), newest);
        let first = list[0].at;
        let count_only = list.iter().any(|row| row.member_id.is_none());
        let joined_at = |at: Moment| {
            if count_only {
                String::new()
            } else {
                at.floor_iso_millis()
            }
        };
        Some(RaidAlert {
            guild_id: guild_id.to_owned(),
            count: list.len(),
            window_seconds: tuning.window_seconds(),
            first_join_at: joined_at(first),
            last_join_at: joined_at(newest),
            span_seconds: newest.elapsed_since(first).round_seconds(),
            member_ids: list
                .iter()
                .filter(|_| !count_only)
                .filter_map(|row| row.member_id.clone())
                .take(self.max_ids)
                .collect(),
            truncated: !count_only && list.len() > self.max_ids,
            repeat: last.is_some(),
            count_only,
        })
    }
}

/// One recorded join for [`scan_joins_for_bursts`]. `occurred_at` is the
/// stored occurrence time as an RFC 3339 string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoricalJoin {
    pub guild_id: String,
    pub member_id: String,
    pub occurred_at: String,
}

/// Fixed settings for one replay. Legacy replay passes plain numbers, so a
/// threshold cannot change halfway through a scan.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RaidScanOptions {
    pub tuning: RaidTuning,
    pub cooldown_seconds: f64,
    pub max_ids: usize,
}

impl Default for RaidScanOptions {
    fn default() -> Self {
        Self {
            tuning: RaidTuning::default(),
            cooldown_seconds: DEFAULT_RAID_COOLDOWN_SECONDS,
            max_ids: DEFAULT_RAID_MAX_IDS,
        }
    }
}

/// Replays recorded joins through a fresh [`RaidWatch`], so a threshold can be
/// checked against history before it ships. Input need not be sorted: joins are
/// stably sorted by parsed instant (input order on ties), not by string. A
/// timestamp that is not valid RFC 3339 is skipped, as legacy skipped
/// `Date.parse` NaN. Window, dedupe and cooldown state stay per guild.
pub fn scan_joins_for_bursts(
    joins: &[HistoricalJoin],
    options: RaidScanOptions,
) -> Result<Vec<RaidAlert>, RaidConfigError> {
    let mut watch = RaidWatch::new(options.cooldown_seconds, options.max_ids)?;
    let mut ordered: Vec<_> = joins
        .iter()
        .filter_map(|join| Some((Moment::parse(&join.occurred_at)?, join)))
        .collect();
    ordered.sort_by_key(|(at, _)| *at);
    Ok(ordered
        .into_iter()
        .filter_map(|(at, join)| {
            watch.observe_at(&join.guild_id, &join.member_id, at, options.tuning)
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinRiskInput {
    pub guild_id: String,
    pub member_id: String,
    pub member_is_bot: bool,
    pub account_created_at_ms: i64,
    pub joined_at_ms: Option<i64>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinRiskPolicy {
    guild_id: String,
    tuning: RaidTuning,
    bulk_join_window_until_ms: Option<i64>,
}

impl JoinRiskPolicy {
    pub fn new(
        guild_id: String,
        window_seconds: f64,
        join_threshold: f64,
        bulk_join_window_until_ms: Option<i64>,
    ) -> Result<Self, RaidConfigError> {
        Ok(Self::from_tuning(
            guild_id,
            RaidTuning::new(window_seconds, join_threshold)?,
            bulk_join_window_until_ms,
        ))
    }

    pub fn from_tuning(
        guild_id: String,
        tuning: RaidTuning,
        bulk_join_window_until_ms: Option<i64>,
    ) -> Self {
        Self {
            guild_id,
            tuning,
            bulk_join_window_until_ms,
        }
    }

    /// No executor trusted/protected list applies to joining members. Legacy
    /// neither rejects stale/future joins nor clamps negative account ages.
    #[must_use]
    pub fn prepare(
        &self,
        input: &JoinRiskInput,
        fallback_now_ms: i64,
    ) -> Option<JoinRiskObservation> {
        if input.member_is_bot || input.guild_id != self.guild_id {
            return None;
        }
        let joined_at_ms = input.joined_at_ms.unwrap_or(fallback_now_ms);
        let age = i128::from(joined_at_ms) - i128::from(input.account_created_at_ms);
        let (account_score, account_reasons) = if age < DAY_MS {
            (3, vec!["account younger than 24 hours".to_owned()])
        } else if age < 7 * DAY_MS {
            (1, vec!["account younger than 7 days".to_owned()])
        } else {
            (0, vec![])
        };
        let joined_at = format_iso_millis(joined_at_ms);
        Some(JoinRiskObservation {
            event_id: format!("{}:{}:{joined_at}", input.guild_id, input.member_id),
            guild_id: input.guild_id.clone(),
            member_id: input.member_id.clone(),
            account_created_at: format_iso_millis(input.account_created_at_ms),
            joined_at,
            source: input.source.clone(),
            account_score,
            account_reasons,
            bulk_join_window: self
                .bulk_join_window_until_ms
                .is_some_and(|until| until >= joined_at_ms),
            tuning: self.tuning,
        })
    }
}

/// Proposal for the store's guild-serialized transaction: check `event_id`,
/// count prior rows, score and insert. A proposal is not a durable claim.
#[derive(Debug, Clone, PartialEq)]
pub struct JoinRiskObservation {
    pub event_id: String,
    pub guild_id: String,
    pub member_id: String,
    pub account_created_at: String,
    pub joined_at: String,
    pub source: String,
    pub account_score: u8,
    pub account_reasons: Vec<String>,
    pub bulk_join_window: bool,
    tuning: RaidTuning,
}

impl JoinRiskObservation {
    #[must_use]
    pub fn window_seconds(&self) -> f64 {
        self.tuning.window_seconds()
    }

    #[cfg(feature = "db")]
    pub(crate) fn first_in_window_ms(&self, now_ms: i64) -> Option<i64> {
        self.tuning.window.first_in_window_ms(now_ms)
    }

    /// `prior_join_count` includes unflagged and bulk-suppressed observations
    /// inside (processing-now - window, processing-now], never occurrence time.
    /// The current observation is not in that count; it contributes one here.
    #[must_use]
    pub fn score(self, prior_join_count: u64) -> JoinRiskEvidence {
        let join_count = prior_join_count.saturating_add(1);
        let mut score = self.account_score;
        let mut reasons = self.account_reasons.clone();
        if join_count as f64 >= self.tuning.threshold {
            score += 2;
            reasons.push(format!(
                "{join_count} joins inside {}s",
                self.tuning.window_seconds()
            ));
        }
        let flagged = !self.bulk_join_window && score >= 3;
        JoinRiskEvidence {
            observation: self,
            join_count,
            score,
            reasons,
            flagged,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinRiskEvidence {
    pub observation: JoinRiskObservation,
    pub join_count: u64,
    pub score: u8,
    pub reasons: Vec<String>,
    pub flagged: bool,
}

impl JoinRiskEvidence {
    /// Call only with the actual insert/duplicate disposition from the store.
    /// A failed send must not turn a duplicate replay into a second alert.
    #[must_use]
    pub fn staff_message(&self, persisted: bool) -> Option<StaffAlertMessage> {
        if !persisted || !self.flagged {
            return None;
        }
        let reasons = if self.reasons.is_empty() {
            "none".to_owned()
        } else {
            self.reasons.join("; ")
        };
        Some(StaffAlertMessage {
            content: format!(
                "**Join risk flag** — score {}.\nMember: `{}` · reasons: {}.\nFlag only: Owen did not kick, ban, timeout, or message this member.",
                self.score, self.observation.member_id, reasons
            ),
            mentions: MentionPolicy::None,
        })
    }
}

/// Already-claimed rows, including unflagged and bulk-suppressed evidence.
/// The production store must ensure event-ID uniqueness and serial ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedJoinRisk {
    pub guild_id: String,
    pub created_at_ms: i64,
}

/// Pure equivalent of the legacy store's recent-row WHERE clause. The caller
/// supplies claimed rows, not raw gateway deliveries. This does not claim IDs.
#[must_use]
pub fn count_recent_join_risks(
    rows: &[RecordedJoinRisk],
    guild_id: &str,
    processing_now_ms: i64,
    window_seconds: f64,
) -> u64 {
    let Some(first) = Span::ceil_from_seconds(window_seconds)
        .and_then(|window| window.first_in_window_ms(processing_now_ms))
    else {
        return 0;
    };
    rows.iter()
        .filter(|row| {
            row.guild_id == guild_id && (first..=processing_now_ms).contains(&row.created_at_ms)
        })
        .count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(age_ms: i64) -> JoinRiskInput {
        JoinRiskInput {
            guild_id: "g1".into(),
            member_id: "m1".into(),
            member_is_bot: false,
            account_created_at_ms: 1_000_000_000 - age_ms,
            joined_at_ms: Some(1_000_000_000),
            source: "unknown".into(),
        }
    }

    fn policy(bulk_until: Option<i64>) -> JoinRiskPolicy {
        JoinRiskPolicy::new("g1".into(), 60.0, 5.0, bulk_until).unwrap()
    }

    #[test]
    fn ordinary_joins_do_not_alert_and_fifth_join_does() {
        let mut watch = RaidWatch::default();
        for i in 0..4 {
            assert!(watch
                .observe("g1", &i.to_string(), i * 1000, RaidTuning::default())
                .is_none());
        }
        let alert = watch
            .observe("g1", "4", 4000, RaidTuning::default())
            .unwrap();
        assert_eq!(alert.count, 5);
        assert_eq!(alert.span_seconds, 4);
        assert!(!alert.repeat);
        assert_eq!(alert.member_ids, ["0", "1", "2", "3", "4"]);
    }

    #[test]
    fn historical_scan_skips_invalid_timestamp_separators() {
        let mut joins = [0, 1, 2, 3, 4].map(|i| HistoricalJoin {
            guild_id: "g1".into(),
            member_id: i.to_string(),
            occurred_at: format!("2025-01-01T00:00:0{i}Z"),
        });
        for (separator, expected) in [('T', 1), ('t', 1), ('X', 0)] {
            joins[4].occurred_at = format!("2025-01-01{separator}00:00:04Z");
            let alerts = scan_joins_for_bursts(&joins, RaidScanOptions::default()).unwrap();
            assert_eq!(alerts.len(), expected, "separator {separator}");
        }
    }

    #[test]
    fn an_alert_has_only_the_number_if_one_join_must_not_be_recorded() {
        let mut watch = RaidWatch::default();
        let tuning = RaidTuning::default();
        for i in 0..4 {
            let id = format!("known-{i}");
            assert!(watch.observe("g1", &id, i * 1000, tuning).is_none());
        }
        let alert = watch.observe_unrecorded("g1", 4000, tuning).unwrap();
        assert_eq!((alert.count, alert.member_ids.len()), (5, 0));
        let text = alert.staff_message().content;
        assert!(text.contains("5 accounts joined in 4s"), "{text}");
        assert!(text.contains("Some accounts were not recorded"), "{text}");
        assert!(!text.contains("known") && !text.contains("1970"), "{text}");

        for i in 0..4 {
            assert!(watch.observe_unrecorded("g2", i, tuning).is_none());
        }
        assert_eq!(watch.observe_unrecorded("g2", 4, tuning).unwrap().count, 5);

        let later = 1_000_000;
        for i in 0..4 {
            watch.observe("g1", &format!("later-{i}"), later + i, tuning);
        }
        let alert = watch.observe("g1", "later-4", later + 4, tuning).unwrap();
        assert_eq!(alert.member_ids.len(), 5, "only these are in the window");
    }

    #[test]
    fn tuning_is_read_per_call_and_fractional_values_survive() {
        let mut watch = RaidWatch::new(0.0, 50).unwrap();
        let old = RaidTuning::new(60.0, 5.0).unwrap();
        watch.observe("g", "a", 0, old);
        watch.observe("g", "b", 1000, old);
        let next = RaidTuning::new(1.5, 1.5).unwrap();
        let alert = watch.observe("g", "c", 2000, next).unwrap();
        assert_eq!(alert.member_ids, ["b", "c"]);
        assert_eq!(alert.window_seconds, 1.5);
        assert!(alert
            .staff_message()
            .content
            .contains("threshold: 5 in 1.5s"));
    }

    #[test]
    fn bots_and_other_guilds_are_ignored() {
        let mut input = join(1000);
        input.member_is_bot = true;
        assert!(policy(None).prepare(&input, 0).is_none());
        input.member_is_bot = false;
        input.guild_id = "g2".into();
        assert!(policy(None).prepare(&input, 0).is_none());
    }

    #[test]
    fn event_identity_distinguishes_rejoins_and_fallback_clocks() {
        let mut input = join(1000);
        let first = policy(None).prepare(&input, 0).unwrap();
        let duplicate = policy(None).prepare(&input, 999).unwrap();
        assert_eq!(first.event_id, duplicate.event_id);
        assert_eq!(first.event_id, "g1:m1:1970-01-12T13:46:40.000Z");
        input.joined_at_ms = Some(1_000_000_001);
        assert_ne!(
            first.event_id,
            policy(None).prepare(&input, 0).unwrap().event_id
        );
        input.joined_at_ms = None;
        assert_ne!(
            policy(None).prepare(&input, 0).unwrap().event_id,
            policy(None).prepare(&input, 1).unwrap().event_id
        );
    }

    #[test]
    fn recent_count_uses_strict_processing_window_and_guild_isolation() {
        let rows = [
            RecordedJoinRisk {
                guild_id: "g".into(),
                created_at_ms: 0,
            },
            RecordedJoinRisk {
                guild_id: "g".into(),
                created_at_ms: 1,
            },
            RecordedJoinRisk {
                guild_id: "g".into(),
                created_at_ms: 60_000,
            },
            RecordedJoinRisk {
                guild_id: "g".into(),
                created_at_ms: 60_001,
            },
            RecordedJoinRisk {
                guild_id: "other".into(),
                created_at_ms: 1,
            },
        ];
        assert_eq!(count_recent_join_risks(&rows, "g", 60_000, 60.0), 2);
    }

    #[test]
    fn defaults_match_public_constants() {
        assert_eq!(
            RaidTuning::default(),
            RaidTuning::new(DEFAULT_RAID_WINDOW_SECONDS, DEFAULT_RAID_THRESHOLD).unwrap()
        );
        let default_watch = RaidWatch::default();
        let parsed_watch =
            RaidWatch::new(DEFAULT_RAID_COOLDOWN_SECONDS, DEFAULT_RAID_MAX_IDS).unwrap();
        assert_eq!(default_watch.cooldown, parsed_watch.cooldown);
        assert_eq!(default_watch.max_ids, parsed_watch.max_ids);
    }
}
