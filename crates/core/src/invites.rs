//! Invite attribution (port of two-bot `src/core/inviteTracker.ts`).
//!
//! Discord never says which invite a member used. The trick is a snapshot of
//! every invite's use count: on a join, the code whose count grew gets the
//! credit. One code grew → `invite:CODE`; several → `ambiguous:a+b`;
//! nothing (vanity URL or Discovery) → `vanity` / `unknown`. `ambiguous` and
//! `unknown` are different facts with different fixes — never round one into
//! the other (TOG-5681).
//!
//! Storage stays behind [`InviteSnapshotStore`] (S6 implements it with sqlx;
//! tests use [`MemSnapshots`]). Everything else here is pure.

use std::collections::{HashMap, HashSet};

use crate::{EventType, FunnelEvent, Snowflake};

/// One invite counter reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteState {
    pub code: String,
    pub uses: u64,
    pub inviter_id: Option<Snowflake>,
    pub channel_id: Option<Snowflake>,
    /// Creation-time cap (`max_uses`; 0 = unlimited). Retained from the
    /// `InviteCreate` witness so the seed baseline pins the code's terms;
    /// attribution itself diffs only `uses`.
    pub max_uses: u64,
    /// Creation-time temporariness. Retained with `max_uses`, same reason.
    pub temporary: bool,
}

/// Largest invite `uses` the `invite_snapshots.uses` INTEGER column can persist.
///
/// Discord counters are `u64`; every writer clamps to this bound instead of
/// failing, and every diff compares in this clamped domain so a saturated
/// baseline never reports growth forever.
pub const MAX_INVITE_USES: u64 = i32::MAX as u64;

/// Clamp a Discord-fed invite counter to [`MAX_INVITE_USES`].
#[must_use]
pub fn saturate_invite_uses(uses: u64) -> u64 {
    uses.min(MAX_INVITE_USES)
}

/// How much each invite code was used between two counter readings.
///
/// A code absent from `prev` was created inside the window, so ALL its uses
/// are new. A code whose count went DOWN (deleted and recreated) is clamped
/// out — never let it cancel a real increase elsewhere.
#[must_use]
pub fn invite_growth(prev: &HashMap<String, u64>, current: &[InviteState]) -> HashMap<String, u64> {
    let mut growth = HashMap::new();
    for inv in current {
        let delta = match prev.get(&inv.code) {
            None => inv.uses,
            Some(before) => inv.uses.saturating_sub(*before),
        };
        if delta > 0 {
            growth.insert(inv.code.clone(), delta);
        }
    }
    growth
}

/// One join's attribution for a whole capture window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinAttribution {
    /// `invite:CODE` / `ambiguous:a+b` / `vanity` / `unknown`.
    pub source: String,
    /// True only when THIS member provably came through THIS code. Per-code
    /// join COUNTS may be quoted on `false`; per-member rates (AM7/AM30) may not.
    pub exact: bool,
}

/// Decide a source for every join in one capture window.
///
/// * Nothing moved → vanity or unknown. Nobody's source is proven.
/// * Counters and member list AGREE → each code gets as many joins as it
///   gained (exact per-code counts; member↔code pairing still unobservable,
///   so `exact` stays false in the multi-code branch).
/// * They DISAGREE → honest `ambiguous:a+b` (someone joined and left inside
///   the window, or came via vanity).
///
/// `exact` is true only when one code moved AND the arithmetic closes.
#[must_use]
pub fn attribute_joins(
    growth: &HashMap<String, u64>,
    join_count: usize,
    guild_has_vanity: bool,
) -> Vec<JoinAttribution> {
    if join_count == 0 {
        return Vec::new();
    }
    let fill = |source: &str, exact: bool| {
        (0..join_count)
            .map(|_| JoinAttribution {
                source: source.to_owned(),
                exact,
            })
            .collect()
    };
    let mut codes: Vec<&String> = growth.keys().collect();
    codes.sort();
    let total: u64 = growth.values().sum();
    let closes = total == join_count as u64;

    if codes.is_empty() {
        return fill(
            if guild_has_vanity {
                "vanity"
            } else {
                "unknown"
            },
            false,
        );
    }
    if codes.len() == 1 {
        return fill(&format!("invite:{}", codes[0]), closes);
    }
    if !closes {
        let joined = codes
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("+");
        return fill(&format!("ambiguous:{joined}"), false);
    }
    let mut out = Vec::new();
    for code in codes {
        for _ in 0..growth.get(code).copied().unwrap_or(0) {
            out.push(JoinAttribution {
                source: format!("invite:{code}"),
                exact: false,
            });
        }
    }
    out
}

/// Attribution-quality bucket for the funnel report (TOG-5681).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionCategory {
    Ambiguous,
    Unknown,
    Other,
}

/// Which bucket one join `source` string belongs in.
#[must_use]
pub fn attribution_category(source: &str) -> AttributionCategory {
    if source == "unknown" {
        AttributionCategory::Unknown
    } else if source == "ambiguous" || source.starts_with("ambiguous:") {
        AttributionCategory::Ambiguous
    } else {
        AttributionCategory::Other
    }
}

/// Counts of the two honest-failure buckets over grouped join rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttributionSplit {
    pub ambiguous: u64,
    pub unknown: u64,
}

#[must_use]
pub fn summarize_attribution_split(rows: &[(&str, u64)]) -> AttributionSplit {
    let mut out = AttributionSplit::default();
    for (source, n) in rows {
        match attribution_category(source) {
            AttributionCategory::Ambiguous => out.ambiguous += n,
            AttributionCategory::Unknown => out.unknown += n,
            AttributionCategory::Other => {}
        }
    }
    out
}

/// Per-inviter referral counts over recorded join facts (referral-rewards
/// seam): count `MemberJoin` rows by their `metadata["inviterId"]`.
///
/// Only singly-credited joins carry that key (`on_join` writes it exactly
/// when `inviter_id` is `Some`), so `vanity`/`unknown`/`ambiguous` rows and
/// non-join rows contribute nothing. An unparseable inviter id is ignored,
/// never attributed.
///
/// Raw evidence, not credit decisions: each member counts at most once
/// (first credited join wins), and self-referrals (`member_id == inviter`)
/// are skipped. This seam never applies tenure or engagement rules.
#[must_use]
pub fn referral_counts(events: &[FunnelEvent]) -> HashMap<Snowflake, u64> {
    let mut out: HashMap<Snowflake, u64> = HashMap::new();
    let mut seen_members: HashSet<Snowflake> = HashSet::new();
    for event in events {
        if event.event_type != EventType::MemberJoin {
            continue;
        }
        let Some(inviter) = event
            .metadata
            .as_ref()
            .and_then(|m| m.get("inviterId"))
            .and_then(|v| {
                if let Some(s) = v.as_str() {
                    s.parse::<Snowflake>().ok()
                } else {
                    v.as_u64()
                }
            })
        else {
            continue;
        };
        let Some(member) = event.member_id else {
            continue;
        };
        if member == inviter {
            continue;
        }
        if !seen_members.insert(member) {
            continue;
        }
        *out.entry(inviter).or_default() += 1;
    }
    out
}

/// One interval in which the bot was not writing. Shape-matches `BlindWindow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DowntimeWindow {
    pub start: String,
    pub end: String,
    pub gap_ms: i64,
}

/// A down window plus the unknown joins in it (half-open `[start, end)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DowntimeWindowCount {
    pub window: DowntimeWindow,
    pub downtime_unknown: usize,
}

#[must_use]
pub fn count_downtime_unknown_joins(
    windows: &[DowntimeWindow],
    joins: &[(&str, &str)],
) -> Vec<DowntimeWindowCount> {
    use crate::funnel::parse_iso_millis;
    let bounds: Vec<(Option<i64>, Option<i64>)> = windows
        .iter()
        .map(|w| (parse_iso_millis(&w.start), parse_iso_millis(&w.end)))
        .collect();
    let mut out: Vec<DowntimeWindowCount> = windows
        .iter()
        .cloned()
        .map(|window| DowntimeWindowCount {
            window,
            downtime_unknown: 0,
        })
        .collect();
    for (occurred_at, source) in joins {
        if *source != "unknown" {
            continue;
        }
        let Some(t) = parse_iso_millis(occurred_at) else {
            continue;
        };
        for (i, (start, end)) in bounds.iter().enumerate() {
            match (start, end) {
                (Some(s), Some(e)) if *s <= t && t < *e => {
                    out[i].downtime_unknown += 1;
                    break;
                }
                _ => {}
            }
        }
    }
    out
}

/// Maximum age of a successful full invite snapshot before its counters stop
/// being trusted for attribution.
///
/// One hour: presence probes on the same cadence, well under the 2h voice
/// blind-window bound, and long enough that an active guild (snapshotted on
/// every join) never trips it — only genuinely quiet/stale baselines do.
pub const INVITE_SNAPSHOT_STALENESS_BOUND_MS: i64 = 3_600_000;

/// True when the baseline observed at `last_observed_ms` is too old to trust
/// for attribution at `now_ms`.
///
/// * No baseline (`None`) is NOT stale: the window diff already treats every
///   code as new (no credit) except codes witnessed at creation via
///   [`InviteTracker::seed`], which is exactly the seeding path.
/// * A backwards clock (negative age) is a glitch, not evidence of drift.
/// * An overflowing subtraction is unmeasurable — call it stale.
#[must_use]
pub fn is_snapshot_stale(last_observed_ms: Option<i64>, now_ms: i64) -> bool {
    match last_observed_ms {
        None => false,
        Some(last) => match now_ms.checked_sub(last) {
            Some(age) => age > INVITE_SNAPSHOT_STALENESS_BOUND_MS,
            None => true,
        },
    }
}

/// Wall clock in epoch millis (mirrors `funnel::now_millis` without pulling
/// that module in; this file stays dependency-free).
fn wall_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Snapshot persistence seam. S6 implements this with sqlx over
/// `invite_snapshots`; the tracker logic above it is storage-free.
pub trait InviteSnapshotStore {
    fn load(&self, guild_id: Snowflake) -> Vec<InviteState>;
    fn store_all(&self, guild_id: Snowflake, states: &[InviteState]);
    fn delete_missing(&self, guild_id: Snowflake, live_codes: &HashSet<String>);
}

/// Live invite tracker: snapshot diffing + attribution strings.
///
/// Owns the per-guild freshness clock behind
/// [`INVITE_SNAPSHOT_STALENESS_BOUND_MS`]. Only successful FULL reads refresh
/// it: single-code [`InviteTracker::seed`] upserts say nothing about the
/// other codes' counters, and failed reads never reach the tracker.
pub struct InviteTracker<S> {
    store: S,
    last_observed_ms: std::sync::Mutex<HashMap<Snowflake, i64>>,
}

impl<S: InviteSnapshotStore> InviteTracker<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            last_observed_ms: std::sync::Mutex::default(),
        }
    }

    /// Replace the stored snapshot; return the codes that grew. New codes are
    /// stored but never count as growth live (only the window path,
    /// [`invite_growth`], credits those).
    ///
    /// Wall-clock shorthand for [`InviteTracker::diff_and_store_at`].
    pub fn diff_and_store(&self, guild_id: Snowflake, current: &[InviteState]) -> Vec<String> {
        self.diff_and_store_at(guild_id, current, None)
    }

    /// Replace the stored snapshot as observed at `now_ms` (epoch millis;
    /// `None` falls back to the wall clock); return the codes that grew.
    ///
    /// When the guild's last successful full read is older than
    /// [`INVITE_SNAPSHOT_STALENESS_BOUND_MS`], the baseline is untrusted:
    /// the fresh counters are STORED (re-seed) but nothing is credited, so
    /// this window's join files `vanity`/`unknown` and the next join diffs
    /// against the fresh baseline.
    pub fn diff_and_store_at(
        &self,
        guild_id: Snowflake,
        current: &[InviteState],
        now_ms: Option<i64>,
    ) -> Vec<String> {
        let now = now_ms.unwrap_or_else(wall_millis);
        let last = self.lock_freshness().get(&guild_id).copied();
        let stale = is_snapshot_stale(last, now);
        let prev: HashMap<String, u64> = self
            .store
            .load(guild_id)
            .into_iter()
            .map(|s| (s.code, s.uses))
            .collect();
        let mut grew = Vec::new();
        if !stale {
            for inv in current {
                let uses = saturate_invite_uses(inv.uses);
                if let Some(before) = prev.get(&inv.code) {
                    if uses > *before {
                        grew.push(inv.code.clone());
                    }
                }
            }
        }
        self.store.store_all(guild_id, current);
        let live: HashSet<String> = current.iter().map(|s| s.code.clone()).collect();
        self.store.delete_missing(guild_id, &live);
        self.lock_freshness().insert(guild_id, now);
        grew
    }

    fn lock_freshness(&self) -> std::sync::MutexGuard<'_, HashMap<Snowflake, i64>> {
        #[expect(
            clippy::expect_used,
            reason = "freshness map critical sections only read or insert timestamps"
        )]
        self.last_observed_ms.lock().expect("freshness lock")
    }

    /// Seed a newly created code without treating it as a complete guild
    /// listing. Pruning belongs only to a successful full snapshot.
    pub fn seed(&self, guild_id: Snowflake, state: InviteState) {
        self.store.store_all(guild_id, &[state]);
    }

    /// Rotate one permanent invite code without dropping its funnel row.
    ///
    /// Drops the `old_code` snapshot row and stores the `new_code` row
    /// carrying the old row's inviter and channel with `uses` reset to zero:
    /// a rotated permanent invite is fresh in Discord but keeps its funnel
    /// attribution. Returns the stored row, or `None` (storing nothing) when
    /// `old_code` is unknown.
    pub fn rotate_code(
        &self,
        guild_id: Snowflake,
        old_code: &str,
        new_code: &str,
    ) -> Option<InviteState> {
        let current = self.store.load(guild_id);
        if old_code == new_code {
            return current.into_iter().find(|state| state.code == old_code);
        }
        let old = current.iter().find(|state| state.code == old_code)?.clone();
        let rotated = InviteState {
            code: new_code.to_owned(),
            uses: 0,
            inviter_id: old.inviter_id,
            channel_id: old.channel_id,
            max_uses: old.max_uses,
            temporary: old.temporary,
        };
        self.store
            .store_all(guild_id, std::slice::from_ref(&rotated));
        let live: HashSet<String> = current
            .iter()
            .map(|state| state.code.clone())
            .filter(|code| code != old_code)
            .chain(std::iter::once(new_code.to_owned()))
            .collect();
        self.store.delete_missing(guild_id, &live);
        Some(rotated)
    }

    /// Attribution string for a join, given the codes that grew.
    ///
    /// Multi-code growth files `ambiguous:a+b` with the codes SORTED, so the
    /// filed string never depends on the snapshot read order.
    #[must_use]
    pub fn attribute(&self, grew: &[String], guild_has_vanity: bool) -> String {
        match grew {
            [single] => format!("invite:{single}"),
            [first, rest @ ..] => {
                let mut codes = vec![first.as_str()];
                codes.extend(rest.iter().map(String::as_str));
                codes.sort_unstable();
                format!("ambiguous:{}", codes.join("+"))
            }
            [] => {
                if guild_has_vanity {
                    "vanity".to_owned()
                } else {
                    "unknown".to_owned()
                }
            }
        }
    }

    /// Inviter for a singly-grown code (only called when `grew.len() == 1`).
    #[must_use]
    pub fn inviter_for(&self, guild_id: Snowflake, code: &str) -> Option<Snowflake> {
        self.store
            .load(guild_id)
            .into_iter()
            .find(|s| s.code == code)
            .and_then(|s| s.inviter_id)
    }
}

/// In-memory snapshots for tests.
#[derive(Debug, Default)]
pub struct MemSnapshots {
    tables: std::sync::Mutex<HashMap<Snowflake, HashMap<String, InviteState>>>,
}

impl MemSnapshots {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Snowflake, HashMap<String, InviteState>>> {
        #[expect(
            clippy::expect_used,
            reason = "in-memory snapshot critical sections only read or update map entries"
        )]
        self.tables.lock().expect("snapshot lock")
    }
}

impl InviteSnapshotStore for MemSnapshots {
    fn load(&self, guild_id: Snowflake) -> Vec<InviteState> {
        self.lock()
            .get(&guild_id)
            .map_or_else(Vec::new, |t| t.values().cloned().collect())
    }

    fn store_all(&self, guild_id: Snowflake, states: &[InviteState]) {
        let mut tables = self.lock();
        let table = tables.entry(guild_id).or_default();
        for s in states {
            table.insert(s.code.clone(), s.clone());
        }
    }

    fn delete_missing(&self, guild_id: Snowflake, live_codes: &HashSet<String>) {
        if let Some(table) = self.lock().get_mut(&guild_id) {
            table.retain(|code, _| live_codes.contains(code));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(code: &str, uses: u64) -> InviteState {
        InviteState {
            code: code.to_owned(),
            uses,
            inviter_id: Some(7),
            channel_id: None,
            max_uses: 0,
            temporary: false,
        }
    }

    #[test]
    fn live_diff_ignores_new_codes() {
        let t = InviteTracker::new(MemSnapshots::new());
        assert!(t.diff_and_store(1, &[state("a", 5)]).is_empty());
        let grew = t.diff_and_store(1, &[state("a", 6), state("new", 4)]);
        assert_eq!(grew, vec!["a".to_owned()]);
        assert_eq!(t.attribute(&grew, false), "invite:a");
        assert_eq!(t.inviter_for(1, "a"), Some(7));
        let grew = t.diff_and_store(1, &[state("a", 6)]);
        assert!(grew.is_empty());
        let grew = t.diff_and_store(1, &[state("a", 6), state("new", 9)]);
        assert!(grew.is_empty());
    }

    /// A store that persists the column's clamp:
    /// `load` returns at most `MAX_INVITE_USES` while live counters stay raw.
    #[allow(dead_code)]
    struct ClampingSnapshots {
        inner: MemSnapshots,
    }

    impl InviteSnapshotStore for ClampingSnapshots {
        fn load(&self, guild_id: Snowflake) -> Vec<InviteState> {
            self.inner.load(guild_id)
        }

        fn store_all(&self, guild_id: Snowflake, states: &[InviteState]) {
            let clamped: Vec<InviteState> = states
                .iter()
                .map(|state| InviteState {
                    uses: saturate_invite_uses(state.uses),
                    ..state.clone()
                })
                .collect();
            self.inner.store_all(guild_id, &clamped);
        }

        fn delete_missing(&self, guild_id: Snowflake, live_codes: &HashSet<String>) {
            self.inner.delete_missing(guild_id, live_codes);
        }
    }

    #[test]
    fn rotate_same_code_keeps_row_and_uses() {
        let t = InviteTracker::new(MemSnapshots::new());
        t.diff_and_store(1, &[state("a", 5)]);
        assert_eq!(t.rotate_code(1, "a", "a"), Some(state("a", 5)));
        assert!(t.diff_and_store(1, &[state("a", 5)]).is_empty());
        assert_eq!(t.rotate_code(1, "missing", "missing"), None);
    }

    #[test]
    fn window_attribution_rules() {
        let g = HashMap::from([("b".to_owned(), 1), ("a".to_owned(), 2)]);
        let out = attribute_joins(&g, 3, false);
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|a| !a.exact));
        assert_eq!(out[0].source, "invite:a");
        assert_eq!(out[2].source, "invite:b");
        let out = attribute_joins(&g, 5, false);
        assert!(out.iter().all(|a| a.source == "ambiguous:a+b" && !a.exact));
        let one = HashMap::from([("a".to_owned(), 2)]);
        let out = attribute_joins(&one, 2, false);
        assert!(out.iter().all(|a| a.source == "invite:a" && a.exact));
        let out = attribute_joins(&one, 3, false);
        assert!(out.iter().all(|a| a.source == "invite:a" && !a.exact));
        assert_eq!(
            attribute_joins(&HashMap::new(), 2, true)[0].source,
            "vanity"
        );
        assert_eq!(
            attribute_joins(&HashMap::new(), 2, false)[0].source,
            "unknown"
        );
    }

    #[test]
    fn stale_snapshot_reseeds_without_credit_and_next_join_attributes() {
        let t = InviteTracker::new(MemSnapshots::new());
        let t0 = 1_700_000_000_000_i64;
        assert!(t
            .diff_and_store_at(1, &[state("a", 5)], Some(t0))
            .is_empty());
        let grew = t.diff_and_store_at(1, &[state("a", 6)], Some(t0 + 60_000));
        assert_eq!(grew, vec!["a".to_owned()]);
        let grew = t.diff_and_store_at(
            1,
            &[state("a", 9)],
            Some(t0 + 60_000 + INVITE_SNAPSHOT_STALENESS_BOUND_MS + 1),
        );
        assert!(grew.is_empty());
        assert_eq!(t.attribute(&grew, false), "unknown");
        let grew = t.diff_and_store_at(
            1,
            &[state("a", 10)],
            Some(t0 + 120_000 + INVITE_SNAPSHOT_STALENESS_BOUND_MS + 1),
        );
        assert_eq!(grew, vec!["a".to_owned()]);
    }

    #[test]
    fn seed_baseline_attributes_next_join_without_refreshing_clock() {
        let t = InviteTracker::new(MemSnapshots::new());
        t.seed(1, state("fresh", 0));
        let grew = t.diff_and_store_at(
            1,
            &[state("fresh", 1)],
            Some(1_700_000_000_000 + 10 * INVITE_SNAPSHOT_STALENESS_BOUND_MS),
        );
        assert_eq!(grew, vec!["fresh".to_owned()]);
        assert_eq!(t.attribute(&grew, false), "invite:fresh");
    }

    #[test]
    fn downtime_counts_unknown_in_half_open_window() {
        let w = vec![DowntimeWindow {
            start: "2026-09-20T10:00:00.000Z".to_owned(),
            end: "2026-09-20T12:00:00.000Z".to_owned(),
            gap_ms: 7_200_000,
        }];
        let joins = vec![
            ("2026-09-20T11:00:00.000Z", "unknown"),
            ("2026-09-20T12:00:00.000Z", "unknown"),
            ("2026-09-20T11:30:00.000Z", "invite:x"),
        ];
        let c = count_downtime_unknown_joins(&w, &joins);
        assert_eq!(c[0].downtime_unknown, 1);
    }

    #[test]
    fn referral_counts_dedupes_rejoins_and_skips_self_referrals() {
        fn credited_join(member_id: u64, inviter_id: u64) -> FunnelEvent {
            FunnelEvent {
                guild_id: 1,
                member_id: Some(member_id),
                event_type: EventType::MemberJoin,
                occurred_at: "2026-09-20T12:00:00.000Z".to_owned(),
                source: "invite:a".to_owned(),
                metadata: Some(serde_json::json!({ "inviterId": inviter_id.to_string() })),
                dedupe_token: None,
            }
        }
        let events = vec![
            credited_join(5, 7),
            credited_join(5, 7),
            credited_join(5, 7),
            credited_join(7, 7),
        ];
        let counts = referral_counts(&events);
        assert_eq!(
            counts.get(&7),
            Some(&1),
            "first credited join wins; rejoins and self-referrals add nothing"
        );
        assert_eq!(counts.len(), 1);
    }
}
