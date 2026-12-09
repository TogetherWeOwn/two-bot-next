//! Bounded in-memory rate limiter for `/automod-preview` (spec §4.3).
//!
//! Per (`actor`, `guild`) rolling budgets — 1 per 5 s, 30 per hour, 120 per
//! day — plus a 300-per-day guild budget shared by the guild's actors. The
//! map borrows only the capacity/refuse-when-full discipline of the existing
//! actor cooldowns: expired entries are pruned and reusable, and a full map
//! refuses new actors rather than evicting live counters (fail closed).
//!
//! Charge on the monotonic admission clock, not the UTC interaction receipt.
//! A redelivered interaction does not charge again. Refusals never charge.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::time::Instant;

/// Minimum gap between two admitted previews of one actor in one guild.
pub const PREVIEW_MIN_INTERVAL_MS: u64 = 5_000;
/// Rolling-hour budget per (actor, guild).
pub const PREVIEW_PER_HOUR: usize = 30;
/// Rolling-day budget per (actor, guild).
pub const PREVIEW_PER_DAY: usize = 120;
/// Rolling-day budget shared by every actor in one guild.
pub const PREVIEW_GUILD_PER_DAY: usize = 300;
/// Default actor-bucket capacity (mirrors the member-runtime cooldown map).
pub const PREVIEW_LIMITER_CAPACITY: usize = 1024;

const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 86_400_000;
const HOUR: u128 = Duration::from_millis(HOUR_MS).as_nanos();
const DAY: u128 = Duration::from_millis(DAY_MS).as_nanos();
const COOLDOWN: u128 = Duration::from_millis(PREVIEW_MIN_INTERVAL_MS).as_nanos();

/// Outcome of a limiter check. `ReplayDuplicate` means the interaction was
/// already charged. The caller replays a committed row without evaluating, or
/// retries evaluation without another charge if the locked read found no row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewRateDecision {
    Admit,
    RateLimited,
    ReplayDuplicate,
}

#[derive(Debug, Default)]
struct ActorBucket {
    // Nanosecond ticks since the limiter was created.
    last_admit: Option<u128>,
    hour: VecDeque<u128>,
    day: VecDeque<u128>,
    seen: HashMap<u64, u128>,
}

impl ActorBucket {
    fn prune(&mut self, now: u128) {
        while self
            .hour
            .front()
            .is_some_and(|t| now.saturating_sub(*t) >= HOUR)
        {
            self.hour.pop_front();
        }
        while self
            .day
            .front()
            .is_some_and(|t| now.saturating_sub(*t) >= DAY)
        {
            self.day.pop_front();
        }
        self.seen.retain(|_, t| now.saturating_sub(*t) < DAY);
        if self.hour.is_empty() && self.day.is_empty() && self.seen.is_empty() {
            self.last_admit = None;
        }
    }

    fn is_live(&self) -> bool {
        self.last_admit.is_some() || !self.hour.is_empty() || !self.seen.is_empty()
    }
}

/// Bounded per-(actor, guild) preview budgets plus the shared guild-day cap.
#[derive(Debug)]
pub struct PreviewRateLimiter {
    buckets: HashMap<(String, String), ActorBucket>,
    capacity: usize,
    epoch: Instant,
}

impl PreviewRateLimiter {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(PREVIEW_LIMITER_CAPACITY)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            capacity,
            epoch: Instant::now(),
        }
    }

    /// Sample under the caller's limiter guard. An expired attempt changes no counters.
    pub fn admit_before(
        &mut self,
        actor: &str,
        guild: &str,
        interaction: u64,
        deadline: Instant,
    ) -> Option<PreviewRateDecision> {
        let now = Instant::now();
        let ticks = now.duration_since(self.epoch).as_nanos();
        (now < deadline).then(|| self.admit_at(actor, guild, interaction, ticks))
    }

    fn prune_all(&mut self, now: u128) {
        for bucket in self.buckets.values_mut() {
            bucket.prune(now);
        }
        self.buckets.retain(|_, bucket| bucket.is_live());
    }

    fn guild_day_count(&self, guild: &str) -> usize {
        self.buckets
            .iter()
            .filter(|((_, g), _)| g == guild)
            .map(|(_, bucket)| bucket.day.len())
            .sum()
    }

    /// Check the budgets and, on admit, charge all of them exactly once.
    /// Strict-decode refusals never reach this call, so every `Admit` here
    /// is an evaluated preview (including `no_match` and `exempt`); every
    /// `RateLimited` evaluated nothing and charged nothing.
    fn admit_at(
        &mut self,
        actor: &str,
        guild: &str,
        interaction: u64,
        now: u128,
    ) -> PreviewRateDecision {
        self.prune_all(now);
        let key = (actor.to_owned(), guild.to_owned());
        if let Some(bucket) = self.buckets.get(&key) {
            if bucket.seen.contains_key(&interaction) {
                return PreviewRateDecision::ReplayDuplicate;
            }
            if bucket
                .last_admit
                .is_some_and(|last| now.saturating_sub(last) < COOLDOWN)
            {
                return PreviewRateDecision::RateLimited;
            }
            if bucket.hour.len() >= PREVIEW_PER_HOUR || bucket.day.len() >= PREVIEW_PER_DAY {
                return PreviewRateDecision::RateLimited;
            }
            if self.guild_day_count(guild) >= PREVIEW_GUILD_PER_DAY {
                return PreviewRateDecision::RateLimited;
            }
        } else {
            if self.buckets.len() >= self.capacity {
                return PreviewRateDecision::RateLimited;
            }
            if self.guild_day_count(guild) >= PREVIEW_GUILD_PER_DAY {
                return PreviewRateDecision::RateLimited;
            }
        }
        let bucket = self.buckets.entry(key).or_default();
        bucket.last_admit = Some(now);
        bucket.hour.push_back(now);
        bucket.day.push_back(now);
        bucket.seen.insert(interaction, now);
        PreviewRateDecision::Admit
    }
}

impl Default for PreviewRateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl PreviewRateLimiter {}
}
