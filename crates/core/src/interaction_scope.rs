//! Request-scoped context for one member-triggered flow (an interaction, or a
//! gateway message/event with no interaction).
//!
//! [`run`] wraps the flow's whole future once, at the point where the bot
//! spawns it. Inside, it provides:
//!
//! * an `interaction` tracing span carrying `interaction_id` (or `ref` and
//!   `message_id` for a message flow),
//!   `guild_id` and `command`, so every log line of the flow — handler,
//!   store, follow-ups and work queued through `Instrument` — joins on one
//!   id. The JSON formatter derives `ref` from it (docs/logging.md);
//! * a task-local failure slot that error paths (or the WARN/ERROR logging
//!   hook) fill via [`record_failure`]; once set, the executor shows the
//!   member the [`Reference`] on every reply it sends for the flow;
//! * one `interaction_completed` line with `duration_ms`, `outcome` and
//!   `error_class`, emitted when the flow finishes, panics or is cancelled.
//!
//! The success path adds no `.await`, I/O or lock contention: one span, one
//! small allocation and an uncontended mutex read at completion.

use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use tracing::Instrument;

use crate::{
    message_safety::{text_len, truncate, CONTENT_LIMIT},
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
    failure: Mutex<Option<&'static str>>,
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
        failure: Mutex::new(None),
    });
    let mut guard = Completion {
        state: Arc::clone(&state),
        span: span.clone(),
        started: Instant::now(),
        finished: false,
    };
    let output = SCOPE.scope(state, work).instrument(span).await;
    guard.finished = true;
    output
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
    let _ = SCOPE.try_with(|state| {
        if let Ok(mut failure) = state.failure.lock() {
            failure.get_or_insert(error_class);
        }
    });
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
            let failed = state
                .failure
                .lock()
                .map_or(true, |failure| failure.is_some());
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
/// Content that already shows this reference (for example the generic
/// failure copy's inline `(ref …)`) is returned unchanged.
#[must_use]
pub fn with_reference(content: &str, reference: Reference) -> String {
    if content.contains(std::str::from_utf8(&reference.encode()).unwrap_or_default()) {
        return content.to_owned();
    }
    let line = reference_line(reference);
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

impl Drop for Completion {
    fn drop(&mut self) {
        let failure = self.state.failure.lock().ok().and_then(|failure| *failure);
        let outcome = if std::thread::panicking() {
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
            let summary = InteractionSummary {
                kind: meta.kind,
                command: &meta.command,
                command_static: meta.command_static,
                outcome,
                error_class,
                duration,
            };
            // This runs in Drop, possibly while the flow is already
            // unwinding: a panicking observer must never become a double
            // panic (process abort) or fail the flow it is observing.
            if std::panic::catch_unwind(AssertUnwindSafe(|| hook(&summary))).is_err() {
                tracing::error!(msg = "interaction_completion_hook_panicked");
            }
        }
    }
}

/// Built-in slash command names, leaked once into a bounded static set so a
/// metric dimension can never carry a custom (admin-chosen) command name.
#[must_use]
pub fn builtin_command(name: &str) -> Option<&'static str> {
    static BUILTINS: OnceLock<Vec<&'static str>> = OnceLock::new();
    let names = BUILTINS.get_or_init(|| {
        let mut names: Vec<&'static str> = [
            crate::commands::core_commands(),
            crate::commands::lobby_beacon_commands(),
            crate::feature_commands::feature_commands(),
            crate::feature_commands::automation_commands(),
            crate::feature_commands::announcement_commands(),
            crate::moderation::moderation_commands(),
            crate::voice_rooms::voice_commands(),
            crate::voice_assistant::assistant_commands(),
        ]
        .into_iter()
        .flatten()
        .map(|definition| &*Box::leak(definition.name.into_boxed_str()))
        .collect();
        names.sort_unstable();
        names.dedup();
        names
    });
    names.binary_search(&name).ok().map(|index| names[index])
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
            assert_eq!(decorate_failure("ok"), None);
            record_failure("first");
            record_failure("second");
            let decorated = decorate_failure("Could not save.").expect("failed flow");
            assert_eq!(
                decorated,
                format!(
                    "Could not save.\n-# Ref: {}",
                    Reference::from_snowflake(1_445_123_456_789_012_345)
                )
            );
            assert_eq!(
                SCOPE.with(|state| *state.failure.lock().unwrap()),
                Some("first")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_panicking_completion_hook_is_contained() {
        fn hook(summary: &InteractionSummary<'_>) {
            if summary.command == "hook-panics" {
                panic!("observer bug");
            }
        }
        // The hook is process-global and set once; other tests' flows
        // reach it too and pass through untouched.
        // No other core test installs a hook; if one ever does, this test
        // cannot install its own and has nothing to prove.
        if !set_completion_hook(hook) {
            return;
        }
        let mut meta = meta(9);
        meta.command = "hook-panics".into();
        assert_eq!(
            run(meta, async { 7 }).await,
            7,
            "the flow's result survives"
        );
    }

    #[test]
    fn with_reference_respects_the_content_ceiling_and_is_idempotent() {
        let reference = Reference::from_snowflake(42);
        let long = "x".repeat(2500);
        let decorated = with_reference(&long, reference);
        assert_eq!(text_len(&decorated), CONTENT_LIMIT);
        let wide = with_reference(&"😀".repeat(1000), reference);
        assert!(text_len(&wide) <= CONTENT_LIMIT);
        assert!(wide.ends_with(&reference_line(reference)));
        assert!(decorated.ends_with(&reference_line(reference)));
        assert_eq!(with_reference(&decorated, reference), decorated);
        assert_eq!(with_reference("  ", reference), reference_line(reference));
    }

    #[test]
    fn builtin_commands_are_bounded_and_exclude_unknown_names() {
        assert_eq!(builtin_command("rank"), Some("rank"));
        assert_eq!(builtin_command("help"), Some("help"));
        assert_eq!(builtin_command("my-custom-thing"), None);
    }
}
