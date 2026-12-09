#![cfg(test)]
//! Acceptance: `JobGate` single-flight around the Events tick.
//!
//! Failing-first contract for wiring the existing `JobGate` around the whole
//! Events tick in the scheduler: overlapping ticks must skip (the second
//! tick issues no fetch, publishes nothing, queues behind nothing and
//! returns no error) while sequential ticks are unaffected, the gate itself
//! is untouched, and cadence plus job registration are unchanged.
//!
//! RED NOW (baseline): `Kind::run_events_tick` does not exist yet, so every
//! call below resolves to the test-local `BaselineEventsTick` adapter,
//! which replays the current unwired behavior (straight to the events
//! fetch, gate ignored). The overlap test fails on the fetch count (2
//! scheduled-events GETs, expected 1) and on the first tick's result.
//!
//! GREEN (builder): add ONE inherent method with EXACTLY this signature:
//! ```ignore
//! impl Kind {
//!     pub async fn run_events_tick(
//!         pool: &PgPool,
//!         rest: &ActionExecutor,
//!         guild: &str,
//!         observation: &Mutex<()>,
//!         shutdown: &watch::Receiver<bool>,
//!         rank_heal: bool,
//!         gate: &JobGate,
//!     ) -> Result<(), ErrorClass>;
//! }
//! ```
//! The inherent tries the gate first and returns `Ok(())` at once on
//! failure (skip: no fetch, no publish, no queue, no error); otherwise it
//! runs the real Events tick with the guard held across it. Delegating to
//! the unchanged `snapshot_once` keeps every existing test compiling.
//! Inherent methods shadow trait methods, so these calls flip from the
//! adapter to the wired tick with no test edit. Then point the scheduler's
//! Events closure at the new method; that one-line swap is review-verified
//! (it is observationally quiet under today's supervisor, which already
//! discards busy deadlines — these tests pin the tick-level mechanism for
//! direct or concurrent callers, which is what the tick recipe documents).
//!
//! Shapes accepted: only this inherent method (exact name and signature). A
//! second gate-check on the same gate along the delegated path self-skips
//! every tick; the sequential test catches that (0 fetches, expected 2).
//!
//! Seams this file depends on (builder: preserve them, or return corrections
//! to the test author): `MockRest::start`, `start_gated_at`, `requests` and
//! `shutdown`; `ActionExecutor::with_proxy` and `get_json`;
//! `admission_pool_with_tls` (via `refused_admission_pool`); the three
//! interval constants; `NAMES`; `settings_jobs::NAME`; `JobGate::try_acquire`
//! (frozen: the gate itself must not change).
//!
//! The existing `job_gate_is_single_flight` unit test is the
//! no-`JobGate`-behavior-change pin: it is untouched and must stay green.
//! `baseline_adapter_keeps_the_unwired_path_callable` is load-bearing for
//! CI: its explicit `<Kind as BaselineEventsTick>::` call keeps the adapter
//! live after GREEN, else clippy `-D warnings` fails on a never-used trait
//! the builder is not allowed to fix here.

#[allow(dead_code)]
const GUILD: &str = "2222";
