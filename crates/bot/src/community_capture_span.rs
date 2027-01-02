//! The stretch of gateway events this process stored without a known loss.
//!
//! The weekly scorecard may only call a week complete when one process saw all
//! of it. Process uptime does not show that: after a cold RESUME the bot closes
//! that Discord session and opens a new one, and nothing shows that no event
//! fell between the two. So the gateway reports each break here, each loss, and
//! each event it has stored.

use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use two_bot_cutover::guild_dispatch_capture::event_identity::Gaps;

#[derive(Default)]
pub(crate) struct CaptureSpan(Mutex<Span>);

#[derive(Default)]
struct Span {
    /// Receipt time of the first event after the last break. `None` until the
    /// gateway delivers one.
    since_ms: Option<i64>,
    /// Receipt time of the newest event Discord replayed after a dropped
    /// connection. More of the replay may follow it.
    replayed_ms: Option<i64>,
    /// Receipt time of the newest event stored together with all before it.
    stored_ms: Option<i64>,
    gaps: Gaps,
}

static GLOBAL: LazyLock<Arc<CaptureSpan>> = LazyLock::new(Arc::default);

impl CaptureSpan {
    /// The process-wide span the gateway feeds and the scorecard job reads.
    pub(crate) fn global() -> Arc<Self> {
        Arc::clone(&GLOBAL)
    }

    fn span(&self) -> std::sync::MutexGuard<'_, Span> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An event arrived. `broken` means events before it may be lost: another
    /// session, or a hole in this one's sequence. `replayed` means a RESUME is
    /// still catching up.
    pub(crate) fn received(&self, at_ms: i64, broken: bool, replayed: bool) {
        let mut span = self.span();
        if broken {
            span.gaps.add();
        }
        if broken || span.since_ms.is_none() {
            span.since_ms = Some(at_ms);
        }
        if replayed {
            span.replayed_ms = Some(at_ms);
        }
    }

    /// Counts the breaks, for the event log's writers.
    pub(crate) fn gaps(&self) -> Gaps {
        self.span().gaps.clone()
    }

    /// Facts from events received up to `at_ms` were thrown away.
    pub(crate) fn lost(&self, at_ms: i64) {
        let mut span = self.span();
        span.since_ms = span.since_ms.max(Some(at_ms + 1));
    }

    /// The event received at `at_ms`, and every one before it, is stored.
    pub(crate) fn stored(&self, at_ms: i64) {
        let mut span = self.span();
        span.stored_ms = span.stored_ms.max(Some(at_ms));
    }

    /// When the current stretch began, if it had begun by `end_ms` and an event
    /// received at or after `end_ms`, and after any replay, is stored.
    pub(crate) fn since_if_past(&self, end_ms: i64) -> Option<i64> {
        let span = self.span();
        span.since_ms.filter(|&since| {
            since <= end_ms && span.stored_ms >= Some(end_ms) && span.stored_ms > span.replayed_ms
        })
    }
}

#[cfg(test)]
impl CaptureSpan {
    pub(crate) fn of(since_ms: i64, stored_ms: i64) -> Arc<Self> {
        let span = Self::default();
        span.received(since_ms, true, false);
        span.stored(stored_ms);
        Arc::new(span)
    }

    pub(crate) fn since_ms(&self) -> Option<i64> {
        self.span().since_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_only_an_unbroken_stored_stretch() {
        let span = CaptureSpan::default();
        assert_eq!(span.since_if_past(100), None, "no event yet");
        span.received(10, false, false);
        assert_eq!(span.since_if_past(100), None, "nothing stored");
        span.stored(99);
        assert_eq!(span.since_if_past(100), None, "stopped before the end");
        span.received(100, false, false);
        assert_eq!(span.since_if_past(100), None, "received but not stored");
        span.stored(100);
        assert_eq!(span.since_if_past(100), Some(10));
        span.received(150, true, false);
        span.stored(150);
        assert_eq!(span.since_if_past(100), None, "a break ends the stretch");
        assert_eq!(span.since_if_past(150), Some(150));
    }

    #[test]
    fn waits_for_a_replay_to_finish() {
        let span = CaptureSpan::default();
        span.received(10, false, false);
        span.stored(10);
        span.received(120, false, true);
        span.stored(120);
        assert_eq!(span.since_if_past(100), None, "more events may follow");
        span.received(121, false, false);
        span.stored(121);
        assert_eq!(span.since_if_past(100), Some(10), "a resume loses nothing");
    }
}
