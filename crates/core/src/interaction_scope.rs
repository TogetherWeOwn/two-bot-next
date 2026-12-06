//! Request-scoped context for one member-triggered flow (an interaction, or a
//! gateway message/event with no interaction).
//!
//! [`run`] wraps the flow's whole future once where the bot spawns it:
//! * an `interaction` span (`interaction_id`, or `ref` + `message_id`, plus
//!   `guild_id`, `command`, `version`) on the flow's lines, including tasks it
//!   spawns with `Instrument`; the JSON formatter derives `ref` (docs/logging.md);
//! * a task-local failure slot that error paths (or the WARN/ERROR logging
//!   hook) fill via [`record_failure`]; once set, the executor shows the
//!   member the [`Reference`] on every reply it sends for the flow;
//! * one `interaction_completed` line with `duration_ms`, `outcome` and
//!   `error_class`, emitted when the flow finishes, panics or is cancelled.
//!
//! No `.await`, I/O or locking on the success path; per flow it allocates the
//! state, the boxed work future and (for guild flows) the guild id string.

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

use crate::{
    message_safety::{text_len, truncate, CONTENT_LIMIT},
    metrics::{InteractionCommandKind, Metrics},
    reference::Reference,
};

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

/// Identity of one flow. `command` holds names only (slash and subcommand
/// names, or a fixed component label), never option values or free text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowMeta {
    pub source_id: u64,
    pub guild_id: Option<u64>,
    pub kind: FlowKind,
    pub command: String,
    /// Bounded metric label: a built-in name (shared by a same-named custom) or component label.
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

/// Attach callback outcome observations to the current flow.
pub fn observe_ack(metrics: &'static Metrics) {
    let _ = SCOPE.try_with(|state| state.ack_metrics.set(metrics));
}

/// Record the runtime's first confirmed initial callback.
pub fn confirm_ack(interaction_id: u64, elapsed: Duration) {
    let _ = SCOPE.try_with(|state| {
        if state.meta.source_id == interaction_id {
            let _ = state.confirmed.set(elapsed);
        }
    });
}

/// Record a flow whose owner could not admit a callback task.
pub fn record_unanswered(metrics: &Metrics, meta: &FlowMeta) {
    record_ack_outcome(metrics, meta, false, None);
}

fn record_ack_outcome(
    metrics: &Metrics,
    meta: &FlowMeta,
    succeeded: bool,
    confirmed: Option<Duration>,
) {
    let kind = match meta.kind {
        FlowKind::Slash => InteractionCommandKind::Slash,
        FlowKind::Component => InteractionCommandKind::Component,
        FlowKind::Modal | FlowKind::Message => return,
    };
    let missed = confirmed.is_none_or(|latency| latency > Duration::from_secs(3));
    metrics.record_interaction_outcome(
        kind,
        meta.command_static.unwrap_or("other"),
        succeeded && !missed,
        missed,
    );
}

struct State {
    meta: FlowMeta,
    /// First recorded failure class; set once, never poisoned.
    failure: OnceLock<&'static str>,
    /// Set only when this flow's own work panicked (not a sibling's unwind).
    panicked: AtomicBool,
    ack_metrics: OnceLock<&'static Metrics>,
    confirmed: OnceLock<Duration>,
}

tokio::task_local! {
    static SCOPE: Arc<State>;
}

static COMPLETION_HOOK: OnceLock<fn(&InteractionSummary<'_>)> = OnceLock::new();

/// Register one synchronous, non-blocking completion observer (metrics),
/// called after `interaction_completed`. False if one is already installed.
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
        ack_metrics: OnceLock::new(),
        confirmed: OnceLock::new(),
    });
    let mut guard = Completion {
        state: Arc::clone(&state),
        span: span.clone(),
        started: Instant::now(),
        finished: false,
    };
    // Guard inside the scoped future: completion sees this flow's task-local
    // and span even on drop. The catch is at this flow's own poll boundary (a
    // sibling's panic reads as cancelled). Boxing keeps debug stacks small.
    let work = Box::pin(work);
    let flow = async move {
        let owned = async move {
            let mut work = work;
            let output = (&mut work).await;
            drop(work); // inside the catch: a destructor panic counts as ours
            output
        };
        match AssertUnwindSafe(owned).catch_unwind().await {
            Ok(output) => {
                guard.finish();
                output
            }
            Err(payload) => {
                guard.state.panicked.store(true, Ordering::Relaxed);
                drop(guard);
                std::panic::resume_unwind(payload)
            }
        }
    };
    SCOPE.scope(state, flow).instrument(span).await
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

/// Mark the current flow failed; the first class (the root cause) wins.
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

/// The line shown to members: Discord `-#` subtext, plain and short.
#[must_use]
pub fn reference_line(reference: Reference) -> String {
    format!("-# Ref: {reference}")
}

/// Append the reference line to member-visible content, keeping the total
/// within Discord's ceiling (the body is shortened, never the reference).
/// Content that fits and already shows this reference as a `Ref:` line or
/// the generic failure copy's inline `(ref …)` is returned unchanged.
#[must_use]
pub fn with_reference(content: &str, reference: Reference) -> String {
    let line = reference_line(reference);
    // Only an exact `Ref:` line or the generic copy's `(ref …)` counts; a
    // longer token such as `-# Ref: <ref>0` must not suppress the real one.
    let shown = content.lines().any(|candidate| candidate == line)
        || content.contains(&format!("(ref {reference})"));
    if shown && text_len(content) <= CONTENT_LIMIT {
        return content.to_owned();
    }
    if content.trim().is_empty() {
        return line;
    }
    // Discord measures the ceiling in UTF-16 units (`message_safety`).
    let budget = CONTENT_LIMIT.saturating_sub(text_len(&line) + 1);
    let mut body = truncate(content, budget);
    body.push('\n');
    body.push_str(&line);
    body
}

/// `with_reference` for the current flow, only after a recorded failure.
/// `None` (no allocation) on the success path and outside a flow.
#[must_use]
pub fn decorate_failure(content: &str) -> Option<String> {
    failed_reference().map(|reference| with_reference(content, reference))
}

struct Completion {
    state: Arc<State>,
    span: tracing::Span,
    started: Instant,
    finished: bool,
}

impl Completion {
    fn finish(&mut self) {
        self.finished = true;
    }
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
        if let Some(metrics) = self.state.ack_metrics.get() {
            record_ack_outcome(
                metrics,
                meta,
                outcome == Outcome::Ok,
                self.state.confirmed.get().copied(),
            );
        }
        let _entered = self.span.enter();
        // Every guild message is a flow; only failed ones log (volume tracks commands).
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

/// Contain a panicking observer (no double panic); leak its payload, whose Drop may panic.
fn notify(hook: fn(&InteractionSummary<'_>), summary: &InteractionSummary<'_>) {
    if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(|| hook(summary))) {
        std::mem::forget(payload);
        tracing::error!(msg = "interaction_completion_hook_panicked");
    }
}

/// Built-in slash command names, leaked once into a bounded static set so a
/// metric dimension can never carry a custom (admin-chosen) command name.
#[must_use]
pub fn builtin_command(name: &str) -> Option<&'static str> {
    let names = builtin_commands();
    names.binary_search(&name).ok().map(|index| names[index])
}

pub(crate) fn builtin_commands() -> &'static [&'static str] {
    static BUILTINS: OnceLock<Vec<&'static str>> = OnceLock::new();
    BUILTINS.get_or_init(|| {
        let mut names: Vec<String> = [
            crate::commands::core_commands(),
            crate::commands::lobby_beacon_commands(),
            vec![crate::commands::next_event_command()],
            crate::feature_commands::feature_commands(),
            crate::moderation::moderation_commands(),
            crate::voice_rooms::voice_commands(),
            crate::voice_assistant::assistant_commands(),
            // Published separately by the router when staging enables it.
            vec![crate::automod_preview::automod_preview_definition()],
        ]
        .into_iter()
        .flatten()
        .map(|definition| definition.name)
        .collect();
        names.sort_unstable();
        names.dedup();
        // One leak per distinct built-in name, bounded by the static registry.
        names
            .into_iter()
            .map(|name| &*Box::leak(name.into_boxed_str()))
            .collect()
    })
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
    async fn interaction_outcome_counts_errors_and_deadline_misses_once() {
        static METRICS: std::sync::LazyLock<Metrics> = std::sync::LazyLock::new(Metrics::default);
        let timely = Duration::from_millis(150);
        let late = Duration::from_secs(4);
        run(meta(1), async {
            observe_ack(&METRICS);
            confirm_ack(2, late);
            confirm_ack(1, timely);
            confirm_ack(1, late);
        })
        .await;
        run(meta(2), async {
            observe_ack(&METRICS);
            confirm_ack(2, timely);
            record_failure("handler_error");
        })
        .await;
        run(meta(3), async {
            observe_ack(&METRICS);
            confirm_ack(3, late);
        })
        .await;
        let mut cancelled = Box::pin(run(meta(4), async {
            observe_ack(&METRICS);
            std::future::pending::<()>().await;
        }));
        assert!(futures_util::poll!(&mut cancelled).is_pending());
        drop(cancelled);
        record_unanswered(
            &METRICS,
            &FlowMeta {
                command: "untrusted custom command name".into(),
                command_static: None,
                ..meta(5)
            },
        );

        let text = METRICS.render(None);
        for (command, outcome, count) in [
            ("rank", "handled", 1),
            ("rank", "errored", 3),
            ("rank", "missed_3s_deadline", 2),
            ("other", "errored", 1),
            ("other", "missed_3s_deadline", 1),
        ] {
            assert!(text.contains(&format!(
                "two_bot_command_invocations_total{{command=\"{command}\",outcome=\"{outcome}\"}} {count}\n"
            )));
        }
        assert!(!text.contains("untrusted custom command name"));
    }

    /// Outcomes per command label, via the one recording hook core tests install.
    fn outcomes(command: &str) -> Vec<(Outcome, Option<&'static str>)> {
        static SEEN: std::sync::Mutex<Vec<(String, Outcome, Option<&'static str>)>> =
            std::sync::Mutex::new(Vec::new());
        fn record(summary: &InteractionSummary<'_>) {
            if let Ok(mut seen) = SEEN.lock() {
                seen.push((summary.command.into(), summary.outcome, summary.error_class));
                // Observers see the completing flow's own task-local.
                if summary.command == "inner"
                    && SCOPE.try_with(|state| state.meta.source_id) == Ok(2)
                {
                    seen.push(("inner-ref".into(), summary.outcome, None));
                }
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
        run(named("failed"), async {
            record_failure("first");
            record_failure("second");
        })
        .await;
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
        // The work returns Ready from poll; only its destructor panics.
        struct ReadyThenPanicsOnDrop;
        impl Future for ReadyThenPanicsOnDrop {
            type Output = ();
            fn poll(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<()> {
                std::task::Poll::Ready(())
            }
        }
        impl Drop for ReadyThenPanicsOnDrop {
            fn drop(&mut self) {
                std::panic::panic_any("cleanup bug");
            }
        }
        let cleanup = tokio::spawn(run(named("cleanup"), ReadyThenPanicsOnDrop)).await;
        let payload = cleanup.err().map(tokio::task::JoinError::into_panic);
        let message = payload.as_ref().and_then(|p| p.downcast_ref::<&str>());
        assert_eq!(
            message,
            Some(&"cleanup bug"),
            "the original panic propagates"
        );
        assert_eq!(outcomes("cleanup"), [(Outcome::Panicked, Some("panic"))]);
        // A nested flow completes under its own task-local, not the outer one.
        let outer = FlowMeta {
            source_id: 1,
            ..named("outer")
        };
        run(
            outer,
            run(
                FlowMeta {
                    source_id: 2,
                    ..named("inner")
                },
                async {},
            ),
        )
        .await;
        assert_eq!(outcomes("inner-ref"), [(Outcome::Ok, None)]);
    }

    #[test]
    fn a_panicking_observer_and_its_payload_are_contained() {
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                std::panic::panic_any("payload drop");
            }
        }
        static CALLED: AtomicBool = AtomicBool::new(false);
        fn hook(_: &InteractionSummary<'_>) {
            CALLED.store(true, Ordering::Relaxed);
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
        assert!(CALLED.load(Ordering::Relaxed), "the observer actually ran");
    }

    #[tokio::test]
    async fn decoration_starts_only_after_a_recorded_failure() {
        assert_eq!(decorate_failure("ok"), None, "outside a flow");
        assert_eq!(current_reference(), None, "outside a flow");
        run(meta(1_445_123_456_789_012_345), async {
            assert_eq!(decorate_failure("ok"), None);
            let reference = Reference::from_snowflake(1_445_123_456_789_012_345);
            assert_eq!(current_reference(), Some(reference), "before any failure");
            assert_eq!(failed_reference(), None);
            record_failure("first");
            // The generic copy already names the reference inline: unchanged.
            let generic = format!("Something went wrong (ref {reference}). Please try again.");
            assert_eq!(decorate_failure(&generic), Some(generic.clone()));
            // A literal, not the production helper: the member must see this id.
            assert_eq!(
                decorate_failure("Could not save."),
                Some("Could not save.\n-# Ref: 183GW42D7WQVS".to_owned())
            );
        })
        .await;
    }

    #[test]
    fn with_reference_respects_the_content_ceiling_and_is_idempotent() {
        let reference = Reference::from_snowflake(42);
        assert_eq!(reference_line(reference), "-# Ref: 000000000001A");
        assert_eq!(
            with_reference("Failed.", reference),
            "Failed.\n-# Ref: 000000000001A"
        );
        let long = "x".repeat(2500);
        let decorated = with_reference(&long, reference);
        assert_eq!(text_len(&decorated), CONTENT_LIMIT);
        let wide = with_reference(&"😀".repeat(1000), reference);
        assert!(text_len(&wide) <= CONTENT_LIMIT);
        assert!(wide.ends_with(&reference_line(reference)));
        assert!(decorated.ends_with(&reference_line(reference)));
        assert_eq!(with_reference(&decorated, reference), decorated);
        // A shown reference never bypasses the ceiling, and a bare match
        // inside other text does not count as shown.
        let over = format!("(ref {reference}) {}", "x".repeat(2000));
        let fixed = with_reference(&over, reference);
        assert!(text_len(&fixed) <= CONTENT_LIMIT && fixed.ends_with(&reference_line(reference)));
        let suffixed = format!("{}0", reference_line(reference));
        assert!(with_reference(&suffixed, reference)
            .ends_with(&format!("\n{}", reference_line(reference))));
        let at_limit = format!(
            "{}\n{}",
            "x".repeat(CONTENT_LIMIT - 1 - text_len(&reference_line(reference))),
            reference_line(reference)
        );
        assert_eq!(text_len(&at_limit), CONTENT_LIMIT);
        assert_eq!(
            with_reference(&at_limit, reference),
            at_limit,
            "exact marker at the limit"
        );
        let bare = format!("id{reference}");
        assert!(with_reference(&bare, reference).ends_with(&reference_line(reference)));
        assert_eq!(with_reference("  ", reference), reference_line(reference));
    }

    #[test]
    fn builtin_commands_are_bounded_and_exclude_unknown_names() {
        assert_eq!(builtin_command("rank"), Some("rank"));
        assert_eq!(builtin_command("help"), Some("help"));
        assert_eq!(builtin_command("automod-preview"), Some("automod-preview"));
        assert_eq!(builtin_command("my-custom-thing"), None);
    }
}
