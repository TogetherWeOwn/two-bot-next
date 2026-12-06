//! Change signal for the website counter/rank roster scans. The gateway bumps
//! the generation on a member add/update/remove for the guild and on a possible
//! gap (new session, sequence jump); a roster scanned at generation `g` is current while it stays `g`.
//! Scans read it before their first page request, so a mid-scan change leaves
//! that scan stale.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(crate) struct RosterWatch {
    generation: AtomicU64,
}

static GLOBAL: RosterWatch = RosterWatch {
    generation: AtomicU64::new(0),
};

impl RosterWatch {
    /// The process-wide watch the gateway feeds and the website jobs read.
    pub(crate) fn global() -> &'static Self {
        &GLOBAL
    }

    pub(crate) fn mark_dirty(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}
