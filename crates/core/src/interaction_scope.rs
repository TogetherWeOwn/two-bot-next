//! Request-scoped context for one member-triggered flow (an interaction, or a
//! gateway message/event with no interaction).
//!
//! [`run`] wraps the flow's whole future once, at the point where the bot
//! spawns it. Inside, it provides:
//!
//! * an `interaction` span (`interaction_id`, or `ref` + `message_id`, plus
//!   `guild_id`, `command`, `version`) on the flow's lines, including tasks it
//!   spawns with `Instrument`; the JSON formatter derives `ref` (docs/logging.md);
//! * a task-local failure slot that error paths (or the WARN/ERROR logging
//!   hook) fill via [`record_failure`]; once set, the executor shows the
//!   member the [`Reference`] on every reply it sends for the flow;
//! * one `interaction_completed` line with `duration_ms`, `outcome` and
//!   `error_class`, emitted when the flow finishes, panics or is cancelled.
//!
//! The success path adds no `.await`, I/O or locking: one span and one small
//! allocation per flow.

use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use tracing::Instrument;

use crate::reference::Reference;

/// What triggered the flow. The label is a bounded static string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    Slash,
    Component,
    Modal,
    /// A gateway message (or other event) with no interaction.
    Message,
}

impl FlowKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Slash => "slash",
            Self::Component => "component",
            Self::Modal => "modal",
            Self::Message => "message",
        }
    }
}

/// How a flow ended. The label is a bounded static string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Failed,
    Panicked,
    /// The future was dropped before completing (timeout, abort, shutdown).
    Cancelled,
}

impl Outcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Panicked => "panicked",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Identity of one flow, built by the Discord adapter before spawning.
/// `command` holds names only (slash and subcommand names, or a fixed
/// component label), never option values or free text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowMeta {
    pub source_id: u64,
    pub guild_id: Option<u64>,
    pub kind: FlowKind,
    pub command: String,
    /// Bounded label safe for metric dimensions: a built-in command name or
    /// a fixed component label; `None` for custom or unrecognized commands.
    pub command_static: Option<&'static str>,
}

/// Completion record handed to the optional [`set_completion_hook`].
#[derive(Debug, Clone, Copy)]
pub struct InteractionSummary<'a> {
    pub kind: FlowKind,
    /// Log-only label; use `command_static` for metric dimensions.
    pub command: &'a str,
    pub command_static: Option<&'static str>,
    pub outcome: Outcome,
    pub error_class: Option<&'static str>,
    pub duration: Duration,
}

struct State {
    meta: FlowMeta,
    /// First recorded failure class; set once, never poisoned.
    failure: OnceLock<&'static str>,
    /// Set only when this flow's own work panicked (not a sibling's unwind).
    panicked: AtomicBool,
}

tokio::task_local! {
    static SCOPE: Arc<State>;
}

static COMPLETION_HOOK: OnceLock<fn(&InteractionSummary<'_>)> = OnceLock::new();

/// Register one synchronous completion observer (metrics). It runs on the
/// flow's task after `interaction_completed` is logged, so it must not block.
/// Returns false when a hook is already installed.
pub fn set_completion_hook(hook: fn(&InteractionSummary<'_>)) -> bool {
    COMPLETION_HOOK.set(hook).is_ok()
}

/// Run `work` as one flow. See the module docs.
pub async fn run<F: Future>(meta: FlowMeta, work: F) -> F::Output {
    let span = flow_span(&meta);
    let state = Arc::new(State {
        meta,
        failure: OnceLock::new(),
        panicked: AtomicBool::new(false),
    });
    let mut guard = Completion {
        state: Arc::clone(&state),
        span: span.clone(),
        started: Instant::now(),
        finished: false,
    };
    // Catch at this future's own poll boundary, so an enclosing select!
    // whose sibling panics reports this pending flow as cancelled.
    let caught = SCOPE.scope(Arc::clone(&state), AssertUnwindSafe(work).catch_unwind());
    match caught.instrument(span).await {
        Ok(output) => {
            guard.finished = true;
            output
        }
        Err(payload) => {
            state.panicked.store(true, Ordering::Relaxed);
            drop(guard);
            std::panic::resume_unwind(payload)
        }
    }
}

/// Bot release version (one workspace version) on every flow line.
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn flow_span(meta: &FlowMeta) -> tracing::Span {
    let guild_id = meta.guild_id.map(|id| id.to_string());
    match meta.kind {
        FlowKind::Message => tracing::info_span!(
            "interaction",
            message_id = %meta.source_id,
            "ref" = %Reference::from_snowflake(meta.source_id),
            guild_id,
            command = %meta.command,
            version = VERSION,
        ),
        _ => tracing::info_span!(
            "interaction",
            interaction_id = %meta.source_id,
            guild_id,
            command = %meta.command,
            version = VERSION,
        ),
    }
}

/// Mark the current flow failed. The first class wins, so the root cause is
/// kept when later steps fail as a consequence. No-op outside a flow.
pub fn record_failure(error_class: &'static str) {
    let _ = SCOPE.try_with(|state| state.failure.set(error_class));
}

/// The current flow's reference, if inside one.
#[must_use]
pub fn current_reference() -> Option<Reference> {
    SCOPE
        .try_with(|state| Reference::from_snowflake(state.meta.source_id))
        .ok()
}

/// The current flow's reference once a failure has been recorded.
#[must_use]
pub fn failed_reference() -> Option<Reference> {
    SCOPE
        .try_with(|state| {
            let failed = state.failure.get().is_some();
            failed.then(|| Reference::from_snowflake(state.meta.source_id))
        })
        .ok()
        .flatten()
}

struct Completion {
    state: Arc<State>,
    span: tracing::Span,
    started: Instant,
    finished: bool,
}

impl Drop for Completion {
    fn drop(&mut self) {
        let failure = self.state.failure.get().copied();
        let outcome = if self.state.panicked.load(Ordering::Relaxed) {
            Outcome::Panicked
        } else if !self.finished {
            Outcome::Cancelled
        } else if failure.is_some() {
            Outcome::Failed
        } else {
            Outcome::Ok
        };
        let error_class = match outcome {
            Outcome::Panicked => Some(failure.unwrap_or("panic")),
            _ => failure,
        };
        let duration = self.started.elapsed();
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let meta = &self.state.meta;
        let _entered = self.span.enter();
        // Every guild message is a flow; only its failures are worth a line
        // (log volume stays proportional to commands, not chat traffic).
        let quiet = meta.kind == FlowKind::Message && outcome == Outcome::Ok;
        if !quiet {
            tracing::info!(
                msg = "interaction_completed",
                kind = meta.kind.as_str(),
                outcome = outcome.as_str(),
                error_class,
                duration_ms,
            );
        }
        if let Some(hook) = COMPLETION_HOOK.get() {
            notify(
                *hook,
                &InteractionSummary {
                    kind: meta.kind,
                    command: &meta.command,
                    command_static: meta.command_static,
                    outcome,
                    error_class,
                    duration,
                },
            );
        }
    }
}

/// Runs in Drop, possibly during the flow's own unwind: a panicking observer
/// must never become a double panic (process abort) or fail the flow. The
/// payload is leaked, not dropped, since its destructor could panic too.
fn notify(hook: fn(&InteractionSummary<'_>), summary: &InteractionSummary<'_>) {
    if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| hook(summary))) {
        std::mem::forget(payload);
        tracing::error!(msg = "interaction_completion_hook_panicked");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: u64) -> FlowMeta {
        FlowMeta {
            source_id: id,
            guild_id: Some(7),
            kind: FlowKind::Slash,
            command: "rank".into(),
            command_static: Some("rank"),
        }
    }

    #[tokio::test]
    async fn failure_reference_appears_only_after_a_recorded_failure() {
        assert_eq!(failed_reference(), None, "outside a flow");
        run(meta(1_445_123_456_789_012_345), async {
            assert_eq!(
                current_reference(),
                Some(Reference::from_snowflake(1_445_123_456_789_012_345))
            );
            assert_eq!(failed_reference(), None);
            record_failure("first");
            record_failure("second");
            assert_eq!(
                failed_reference(),
                Some(Reference::from_snowflake(1_445_123_456_789_012_345))
            );
            assert_eq!(
                SCOPE.with(|state| state.failure.get().copied()),
                Some("first")
            );
        })
        .await;
    }

    /// Outcomes per command label, from the one recording hook core tests
    /// install (no other core test sets the process-global hook).
    fn outcomes(command: &str) -> Vec<(Outcome, Option<&'static str>)> {
        static SEEN: std::sync::Mutex<Vec<(String, Outcome, Option<&'static str>)>> =
            std::sync::Mutex::new(Vec::new());
        fn record(summary: &InteractionSummary<'_>) {
            if let Ok(mut seen) = SEEN.lock() {
                seen.push((summary.command.into(), summary.outcome, summary.error_class));
            }
        }
        let _ = set_completion_hook(record);
        assert!(COMPLETION_HOOK.get().is_some());
        let seen = SEEN.lock().map(|seen| seen.clone()).unwrap_or_default();
        seen.into_iter()
            .filter(|(seen, ..)| seen == command)
            .map(|(_, outcome, class)| (outcome, class))
            .collect()
    }

    fn named(command: &str) -> FlowMeta {
        FlowMeta {
            command: command.into(),
            ..meta(9)
        }
    }

    #[tokio::test]
    async fn each_flow_reports_exactly_one_outcome() {
        outcomes("");
        run(named("ok"), async {}).await;
        run(named("failed"), async { record_failure("first") }).await;
        let pending = run(named("cancelled"), std::future::pending::<()>());
        let _ = tokio::time::timeout(Duration::from_millis(1), pending).await;
        let own = tokio::spawn(run(named("panicked"), async {
            std::panic::panic_any("bug")
        }));
        assert!(own.await.is_err(), "the flow's own panic still propagates");
        // A sibling panics while this flow is pending inside the same task.
        let mut sibling = Box::pin(run(named("sibling"), std::future::pending::<()>()));
        assert!(futures_util::poll!(&mut sibling).is_pending());
        let unwound = std::panic::catch_unwind(AssertUnwindSafe(move || {
            let _sibling = sibling;
            std::panic::panic_any("sibling bug");
        }));
        assert!(unwound.is_err());
        assert_eq!(outcomes("ok"), [(Outcome::Ok, None)]);
        assert_eq!(outcomes("failed"), [(Outcome::Failed, Some("first"))]);
        assert_eq!(outcomes("cancelled"), [(Outcome::Cancelled, None)]);
        assert_eq!(outcomes("panicked"), [(Outcome::Panicked, Some("panic"))]);
        assert_eq!(outcomes("sibling"), [(Outcome::Cancelled, None)]);
    }

    #[test]
    fn a_panicking_observer_and_its_payload_are_contained() {
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                std::panic::panic_any("payload drop");
            }
        }
        fn hook(_: &InteractionSummary<'_>) {
            std::panic::panic_any(Bomb);
        }
        let summary = InteractionSummary {
            kind: FlowKind::Slash,
            command: "rank",
            command_static: Some("rank"),
            outcome: Outcome::Ok,
            error_class: None,
            duration: Duration::ZERO,
        };
        notify(hook, &summary);
    }
}
