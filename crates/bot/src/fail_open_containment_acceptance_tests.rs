#![cfg(test)]
//! Protected fail-open acceptance: a dropped quarantine outcome surfaces.
//!
//! Paired build card implements the fix; the Builder must not edit this file.
//! `finish` currently logs a `complete_incident` failure and posts the staff
//! alert anyway with the unrecorded outcome, so the alert and the durable
//! incident record silently disagree. The contract pinned here:
//!
//! - When `complete_incident` fails, the staff alert carries the existing
//!   `uncertain` outcome vocabulary (never the unrecorded outcome as fact)
//!   and the `two_bot_containment_store_errors_total{op="complete_incident"}`
//!   series increments. The Builder retries first if desired; with the
//!   failure injected below every attempt fails, so the verdict is always
//!   outcome-unknown. The series name and `op` label value are pinned: the
//!   Builder adds exactly them.
//! - With a healthy store the alert posts the decided outcome with no
//!   unknown marker (healthy path unchanged).
//!
//! Injection is a `BEFORE UPDATE` trigger on `containment_incidents` in the
//! test's own disposable schema: `claim_event` and `begin_incident` only
//! `INSERT` into that table (the event flip `UPDATE`s `containment_events`),
//! so the trigger breaks exactly the completion write, deterministically,
//! with no timing race. Ignored by default like the other worker-path tests:
//! the disposable database is the hard-coded
//! `postgres://agent_test@agent-testdb:5432/postgres` in a fresh per-test
//! schema. `DATABASE_URL` is never read.

#[allow(dead_code)]
const GUILD: u64 = 22;
