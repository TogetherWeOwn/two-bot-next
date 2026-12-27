//! Change signal for the website roster scans. The gateway bumps the generation
//! on a member add/update/remove, a possible gap, a disconnect and a guild
//! availability change. A scan stamps it before its first page request, so a
//! change mid-scan leaves that scan stale.
//!
//! The generation only helps while member events arrive. [`RosterWatch::is_live`]
//! is false while they cannot, so one scan cannot pass as current for an outage.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use twilight_gateway::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;

pub(crate) struct RosterWatch {
    generation: AtomicU64,
    connected: AtomicBool,
    guild_available: AtomicBool,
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

    /// Apply one dispatch in gateway order; `guild` is the configured guild.
    pub(crate) fn observe(&self, event: &Event, guild: &str) {
        let available = match event {
            // A new session holds the guild back until its GUILD_CREATE.
            Event::Ready(_) => {
                self.guild_available.store(false, Ordering::Release);
                self.connected.store(true, Ordering::Release);
                return;
            }
            // Discord has replayed every missed event by now.
            Event::Resumed => {
                self.connected.store(true, Ordering::Release);
                return;
            }
            Event::MemberAdd(_) | Event::MemberUpdate(_) | Event::MemberRemove(_) => None,
            Event::GuildCreate(created) => {
                Some(matches!(created.as_ref(), GuildCreate::Available(_)))
            }
            Event::GuildDelete(_) => Some(false),
            _ => return,
        };
        if event.guild_id().is_none_or(|id| id.to_string() != guild) {
            return;
        }
        self.mark_dirty();
        if let Some(available) = available {
            self.guild_available.store(available, Ordering::Release);
        }
    }
}
