//! Change signal for the website roster scans: the gateway bumps it on a member
//! add/update/remove and on a possible gap. A scan stamps it before its first
//! page request, so a change mid-scan leaves that scan stale.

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
