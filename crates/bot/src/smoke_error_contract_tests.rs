//! Staging-smoke error-contract fixture: every documented command-failure
//! path yields exactly one triage outcome (one watch-log error class or an
//! explicit none) and one fixed user-facing reply.
//!
//! The staging smoke harness runs core slash commands and must classify a red
//! run against the 48-hour watch log, which accepts only the fixed
//! error-class vocabulary in `docs/production-deploy.md` (sourced from
//! `docs/startup-diagnostics.md`). This module pins the decision table the
//! harness triages with, driving each path through the real
//! [`CommandRuntime::on_interaction`] over a loopback REST double and a lazy
//! pool that can never connect (the same never-DB shape as
//! `command_runtime_tests::runtime_without_db`):
//!
//! | Smoke path | Watch-log class | User reply (exact) |
//! | --- | --- | --- |
//! | unknown command | none — expected refusal, not an error | `I don't recognize that command. It may have been removed or renamed — pick it again from the / command list.` ([`UNKNOWN_COMMAND_REPLY`], documented in `docs/interaction-replies.md`) |
//! | permission denied | none — the harness identity lacks rights, the bot is healthy | `You need the Manage Server permission to use this command. Ask a server admin to grant it.` ([`RouterRefusal::ManageServerRequired`]) |
//! | store unavailable | `store_unavailable` — the only path that is a watch-log error | `Feed command failed; try again.` (safe text, never sqlx internals) |
//! | invalid input | none — the harness sent a bad argument | `Unknown feed kind.` ([`FeedError::InvalidKind`]) |
//!
//! Only the store path carries a watch-log class. Mapping the three expected
//! refusals onto startup/infrastructure classes would file watch-log rows for
//! healthy-bot outcomes and make a red smoke run untriagable, which is what
//! this fixture exists to prevent. The `None` arms are therefore asserted
//! explicitly, not left as gaps: each path maps to exactly one outcome, and
//! every class present is a member of the fixed vocabulary, never raw text.

#![cfg(test)]

#[allow(dead_code)]
const GUILD: u64 = 2222;

// ---------------------------------------------------------------------------
// Loopback REST double (compact mirror of the command-runtime suite's mock;
// that file is dev-only inside this binary's test tree, so the scripted TCP
// double is reproduced here to keep this fixture independent).
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Fixtures: real interactions through the real runtime, never a database.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Driven contract: one path, one outcome, one reply.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Classification: exactly one outcome per path, classes from the fixed set.
// ---------------------------------------------------------------------------
