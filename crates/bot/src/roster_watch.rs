//! Change signal for the website roster scans. The gateway bumps the generation
//! on a member add/update/remove, a possible gap, a disconnect and a guild
//! availability change. A scan stamps it before its first page request, so a
//! change mid-scan leaves that scan stale.
//!
//! Pending member expectations from add/update/remove events stay active until
//! a scan matches them, so a scan taken while Discord's REST member list lags
//! behind the gateway is not reused as current.
//!
//! The generation only helps while member events arrive. [`RosterWatch::is_live`]
//! is false while they cannot, so one scan cannot pass as current for an outage.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use twilight_gateway::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;
use two_bot_core::RosterMember;

use crate::website_jobs::ROSTER_RECONCILE_INTERVAL;

/// Bound on distinct members tracked while waiting for REST to catch up.
const MAX_PENDING_MEMBER_CHECKS: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExpectedMember {
    Present { is_bot: bool, roles: Vec<String> },
    Absent,
}

struct PendingMember {
    expected: ExpectedMember,
    recorded_at: Instant,
}

struct PendingState {
    members: BTreeMap<String, PendingMember>,
    overflowed_at: Option<Instant>,
}

impl PendingState {
    const fn new() -> Self {
        Self {
            members: BTreeMap::new(),
            overflowed_at: None,
        }
    }

    fn clear(&mut self) {
        self.members.clear();
        self.overflowed_at = None;
    }

    fn expire(&mut self, now: Instant) {
        self.members.retain(|_, entry| {
            now.saturating_duration_since(entry.recorded_at) < ROSTER_RECONCILE_INTERVAL
        });
        if self
            .overflowed_at
            .is_some_and(|at| now.saturating_duration_since(at) >= ROSTER_RECONCILE_INTERVAL)
        {
            self.overflowed_at = None;
        }
    }
}

pub(crate) struct RosterWatch {
    generation: AtomicU64,
    connected: AtomicBool,
    guild_available: AtomicBool,
    pending: Mutex<PendingState>,
}

static GLOBAL: RosterWatch = RosterWatch::new();

impl RosterWatch {
    /// A process starts with no gateway session. The guild counts as available
    /// because a cold RESUME sends no `GUILD_CREATE` to say so.
    pub(crate) const fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            connected: AtomicBool::new(false),
            guild_available: AtomicBool::new(true),
            pending: Mutex::new(PendingState::new()),
        }
    }

    /// The process-wide watch the gateway feeds and the website jobs read.
    pub(crate) fn global() -> &'static Self {
        &GLOBAL
    }

    /// Its own watch with member events flowing, so tests cannot affect each other.
    #[cfg(test)]
    pub(crate) fn leaked_live() -> &'static Self {
        let watch = Box::leak(Box::new(Self::new()));
        watch.connected.store(true, Ordering::Release);
        watch
    }

    fn pending_members(&self) -> MutexGuard<'_, PendingState> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn mark_dirty(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Whether the gateway would report a member change right now.
    pub(crate) fn is_live(&self) -> bool {
        self.connected.load(Ordering::Acquire) && self.guild_available.load(Ordering::Acquire)
    }

    /// The gateway may report one loss several times; only the first counts.
    pub(crate) fn disconnected(&self) {
        if self.connected.swap(false, Ordering::AcqRel) {
            self.mark_dirty();
        }
    }

    /// Verify that a completed scan is still at `generation` and reflects every
    /// pending member event. Clears pending expectations only when all match.
    pub(crate) fn settles(&self, generation: u64, members: &[RosterMember]) -> bool {
        let mut pending = self.pending_members();
        if self.generation.load(Ordering::Acquire) != generation {
            return false;
        }
        let now = Instant::now();
        pending.expire(now);
        if pending.overflowed_at.is_some() {
            return false;
        }
        if pending.members.is_empty() {
            return true;
        }
        if roster_matches(&pending.members, members) {
            pending.members.clear();
            true
        } else {
            false
        }
    }

    /// Apply one dispatch in gateway order; `guild` is the configured guild.
    pub(crate) fn observe(&self, event: &Event, guild: &str) {
        let (available, expected, clear_pending) = match event {
            // A new session holds the guild back until its GUILD_CREATE.
            // Missed events from the old session are not replayed.
            Event::Ready(_) => {
                self.pending_members().clear();
                self.guild_available.store(false, Ordering::Release);
                self.connected.store(true, Ordering::Release);
                return;
            }
            // Discord has replayed every missed event by now.
            Event::Resumed => {
                self.connected.store(true, Ordering::Release);
                return;
            }
            Event::MemberAdd(member) => (
                None,
                Some((
                    member.user.id.to_string(),
                    ExpectedMember::Present {
                        is_bot: member.user.bot,
                        roles: normalize_roles(
                            member.roles.iter().map(ToString::to_string).collect(),
                        ),
                    },
                )),
                false,
            ),
            Event::MemberUpdate(member) => (
                None,
                Some((
                    member.user.id.to_string(),
                    ExpectedMember::Present {
                        is_bot: member.user.bot,
                        roles: normalize_roles(
                            member.roles.iter().map(ToString::to_string).collect(),
                        ),
                    },
                )),
                false,
            ),
            Event::MemberRemove(member) => (
                None,
                Some((member.user.id.to_string(), ExpectedMember::Absent)),
                false,
            ),
            Event::GuildCreate(created) => (
                Some(matches!(created.as_ref(), GuildCreate::Available(_))),
                None,
                true,
            ),
            Event::GuildDelete(_) => (Some(false), None, true),
            _ => return,
        };
        if event.guild_id().is_none_or(|id| id.to_string() != guild) {
            return;
        }
        {
            // Keep the pending lock across mark_dirty so settles never observes
            // an old generation with a half-applied member expectation.
            let mut pending = self.pending_members();
            if clear_pending {
                pending.clear();
            } else if let Some((user_id, expected)) = expected {
                let now = Instant::now();
                pending.expire(now);
                if pending.members.len() < MAX_PENDING_MEMBER_CHECKS
                    || pending.members.contains_key(&user_id)
                {
                    pending.members.insert(
                        user_id,
                        PendingMember {
                            expected,
                            recorded_at: now,
                        },
                    );
                } else {
                    // Fail closed until the overflow window expires or a guild reset arrives.
                    pending.overflowed_at = Some(now);
                }
            }
            self.mark_dirty();
        }
        if let Some(available) = available {
            self.guild_available.store(available, Ordering::Release);
        }
    }
}

fn normalize_roles(mut roles: Vec<String>) -> Vec<String> {
    roles.sort_unstable();
    roles.dedup();
    roles
}

fn roster_matches(pending: &BTreeMap<String, PendingMember>, members: &[RosterMember]) -> bool {
    let expected_present = pending
        .values()
        .filter(|entry| matches!(entry.expected, ExpectedMember::Present { .. }))
        .count();
    let mut matched_present = 0usize;
    for member in members {
        let Some(entry) = pending.get(&member.user_id) else {
            continue;
        };
        match &entry.expected {
            ExpectedMember::Absent => return false,
            ExpectedMember::Present { is_bot, roles } => {
                if member.is_bot != *is_bot || normalize_roles(member.roles.clone()) != *roles {
                    return false;
                }
                matched_present += 1;
            }
        }
    }
    matched_present == expected_present
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member_remove(guild: &str, user_id: &str) -> Event {
        Event::MemberRemove(
            serde_json::from_value(serde_json::json!({
                "guild_id": guild,
                "user": { "id": user_id, "username": "m", "discriminator": "0" }
            }))
            .unwrap(),
        )
    }

    #[test]
    fn overflow_past_cap_fails_closed_until_guild_reset() {
        let guild = "100";
        let watch = RosterWatch::new();
        for index in 0..=MAX_PENDING_MEMBER_CHECKS {
            let id = (1_000 + index).to_string();
            watch.observe(&member_remove(guild, &id), guild);
        }
        assert!(
            !watch.settles(watch.generation(), &[]),
            "scan must not settle while unverified members overflowed the pending cap"
        );
        let reset = Event::GuildDelete(
            serde_json::from_value(serde_json::json!({ "id": guild, "unavailable": true }))
                .unwrap(),
        );
        watch.observe(&reset, guild);
        assert!(watch.settles(watch.generation(), &[]));
    }
}
