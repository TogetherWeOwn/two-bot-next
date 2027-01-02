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
    /// Discord repeated an interaction that already has a reply. The result is
    /// logged, but it is no second use, so nothing counts it.
    AlreadyAnswered,
}

impl Outcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Panicked => "panicked",
            Self::Cancelled => "cancelled",
            Self::AlreadyAnswered => "already_answered",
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
        succeeded,
        missed,
    );
}

struct State {
    meta: FlowMeta,
    /// First recorded failure class; set once, never poisoned.
    failure: OnceLock<&'static str>,
    /// Set only when this flow's own work panicked (not a sibling's unwind).
    panicked: AtomicBool,
    already_answered: AtomicBool,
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

/// A single member flow whose work crosses tasks (for example, an
/// interaction acknowledged immediately and completed later on an ordered
/// drain). Each segment runs under [`Self::scope`]; the one
/// `interaction_completed` summary is emitted on [`Self::finish_with`] or drop.
pub struct Flow {
    guard: Completion,
}

impl Flow {
    /// Start a new flow. Call [`Self::finish_with`] once the final segment runs.
    #[must_use]
    pub fn new(meta: FlowMeta) -> Self {
        let span = flow_span(&meta);
        let state = Arc::new(State {
            meta,
            failure: OnceLock::new(),
            panicked: AtomicBool::new(false),
            already_answered: AtomicBool::new(false),
            ack_metrics: OnceLock::new(),
            confirmed: OnceLock::new(),
        });
        Self {
            guard: Completion {
                state,
                span,
                started: Instant::now(),
                finished: false,
            },
        }
    }

    /// Run one non-final segment of the flow inside its span and task-local scope.
    pub async fn scope<F: Future>(&mut self, work: F) -> F::Output {
        let state = Arc::clone(&self.guard.state);
        let span = self.guard.span.clone();
        let work = Box::pin(work);
        let flow = async move {
            let owned = async move {
                let mut work = work;
                let output = (&mut work).await;
                drop(work);
                output
            };
            AssertUnwindSafe(owned).catch_unwind().await
        };
        match SCOPE.scope(state, flow).instrument(span).await {
            Ok(output) => output,
            Err(payload) => {
                self.guard.state.panicked.store(true, Ordering::Relaxed);
                std::panic::resume_unwind(payload)
            }
        }
    }

    /// Run the final segment of the flow and emit `interaction_completed`
    /// inside the flow's span and task-local scope.
    pub fn finish_with<F: Future>(self, work: F) -> impl Future<Output = F::Output> {
        let mut guard = self.guard;
        let state = Arc::clone(&guard.state);
        let span = guard.span.clone();
        let work = Box::pin(work);
        let flow = async move {
            let owned = async move {
                let mut work = work;
                let output = (&mut work).await;
                drop(work);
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
        SCOPE.scope(state, flow).instrument(span)
    }
}

/// Run `work` as one flow. See the module docs.
pub fn run<F: Future>(meta: FlowMeta, work: F) -> impl Future<Output = F::Output> {
    Flow::new(meta).finish_with(work)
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

/// Mark the current flow as a repeat that already has a reply. This replaces a
/// recorded failure, whose reply the member never saw.
pub fn record_already_answered() {
    let _ = SCOPE.try_with(|state| state.already_answered.store(true, Ordering::Relaxed));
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
        } else if self.state.already_answered.load(Ordering::Relaxed) {
            Outcome::AlreadyAnswered
        } else if failure.is_some() {
            Outcome::Failed
        } else {
            Outcome::Ok
        };
        let error_class = match outcome {
            Outcome::Panicked => Some(failure.unwrap_or("panic")),
            Outcome::AlreadyAnswered => None,
            _ => failure,
        };
        let duration = self.started.elapsed();
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let meta = &self.state.meta;
        let counted = outcome != Outcome::AlreadyAnswered;
        if let Some(metrics) = self.state.ack_metrics.get().filter(|_| counted) {
            record_ack_outcome(
                metrics,
                meta,
                outcome == Outcome::Ok,
                self.state.confirmed.get().copied(),
            );
        }
        let _entered = self.span.enter();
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
        if let Some(hook) = COMPLETION_HOOK.get().filter(|_| counted) {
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

/// Every slash name the bot can publish or dispatch. Starts from the
/// maintained reservation set (builtins, voice, assistant, lobby beacon,
/// music, `/stats` and the dark routed names) and adds the router's
/// conditionally published names it does not reserve, so a published command
/// is never folded into `other` and a quiet one still renders at zero.
pub(crate) fn builtin_commands() -> &'static [&'static str] {
    static BUILTINS: OnceLock<Vec<&'static str>> = OnceLock::new();
    BUILTINS.get_or_init(|| {
        let mut names = crate::custom_commands::reserved_command_names();
        names.extend(
            [
                crate::commands::GAME_PRICE_COMMAND,
                crate::guild_event_tools::COMMAND,
                crate::lfg_list::PILOT_COMMAND,
            ]
            .map(str::to_owned),
        );
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort_unstable();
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

    /// Outcomes per command label, via the one recording hook core tests install.
    fn outcomes(command: &str) -> Vec<(Outcome, Option<&'static str>)> {
        static SEEN: std::sync::Mutex<Vec<(String, Outcome, Option<&'static str>)>> =
            std::sync::Mutex::new(Vec::new());
        fn record(summary: &InteractionSummary<'_>) {
            if let Ok(mut seen) = SEEN.lock() {
                seen.push((summary.command.into(), summary.outcome, summary.error_class));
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

    #[test]
    fn custom_and_unknown_slash_names_fold_into_other_in_the_command_series() {
        let metrics = Metrics::default();
        for (name, expected) in [
            ("rank", "rank"),
            ("totally-custom-name", "other"),
            ("mod-preflight", "mod-preflight"),
        ] {
            let flow = FlowMeta {
                command: name.into(),
                command_static: builtin_command(name),
                ..meta(1)
            };
            record_unanswered(&metrics, &flow);
            let text = metrics.render(None);
            assert!(
                text.contains(&format!(
                    "two_bot_command_invocations_total{{command=\"{expected}\",outcome=\"errored\"}} 1\n"
                )),
                "{name} should be counted under {expected}"
            );
        }
        assert!(!metrics
            .render(None)
            .contains("command=\"totally-custom-name\""));
    }

    #[tokio::test]
    async fn a_repeat_that_already_has_a_reply_is_not_counted() {
        let metrics: &'static Metrics = Box::leak(Box::default());
        let before = metrics.render(None);
        run(named("already-answered"), async {
            observe_ack(metrics);
            record_failure("help_unavailable");
            record_already_answered();
        })
        .await;
        assert_eq!(metrics.render(None), before);
        assert!(outcomes("already-answered").is_empty());
    }

    /// `rank` series (handled, errored, missed) after one flow that confirms its
    /// callback after `confirmed` (never, if `None`) and fails if `failed`.
    async fn rank_counts(confirmed: Option<Duration>, failed: bool) -> [u64; 3] {
        let metrics: &'static Metrics = Box::leak(Box::default());
        run(meta(5), async move {
            observe_ack(metrics);
            if let Some(elapsed) = confirmed {
                confirm_ack(5, elapsed);
            }
            if failed {
                record_failure("boom");
            }
        })
        .await;
        let text = metrics.render(None);
        ["handled", "errored", "missed_3s_deadline"].map(|outcome| {
            let prefix = format!(
                "two_bot_command_invocations_total{{command=\"rank\",outcome=\"{outcome}\"}} "
            );
            let line = text.lines().find_map(|line| line.strip_prefix(&prefix));
            line.and_then(|count| count.parse().ok()).unwrap_or(0)
        })
    }

    #[tokio::test]
    async fn a_late_ack_is_missed_without_turning_a_success_into_an_error() {
        let late = Some(Duration::from_secs(4));
        assert_eq!(
            rank_counts(Some(Duration::from_millis(100)), false).await,
            [1, 0, 0]
        );
        assert_eq!(rank_counts(late, false).await, [1, 0, 1], "late success");
        assert_eq!(
            rank_counts(None, false).await,
            [1, 0, 1],
            "success, no ack seen"
        );
        assert_eq!(rank_counts(late, true).await, [0, 1, 1], "late failure");
        assert_eq!(
            rank_counts(Some(Duration::from_millis(100)), true).await,
            [0, 1, 0]
        );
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

    #[tokio::test]
    async fn split_flow_shares_failure_and_reports_one_completion() {
        outcomes("");
        let mut flow = Flow::new(FlowMeta {
            source_id: 42,
            ..named("split-failed")
        });
        flow.scope(async {
            record_failure("first");
            record_failure("second");
        })
        .await;
        let seen = flow.finish_with(async { failed_reference() }).await;
        assert_eq!(seen, Some(Reference::from_snowflake(42)));
        assert_eq!(outcomes("split-failed"), [(Outcome::Failed, Some("first"))]);

        let mut cancelled = Flow::new(named("split-cancelled"));
        cancelled.scope(async {}).await;
        drop(cancelled);
        assert_eq!(outcomes("split-cancelled"), [(Outcome::Cancelled, None)]);

        let panicked = tokio::spawn(async {
            let mut flow = Flow::new(named("split-panicked"));
            flow.scope(async { std::panic::panic_any("bug") }).await;
            flow.finish_with(async {}).await;
        })
        .await;
        assert!(panicked.is_err());
        assert_eq!(
            outcomes("split-panicked"),
            [(Outcome::Panicked, Some("panic"))]
        );
    }
}
