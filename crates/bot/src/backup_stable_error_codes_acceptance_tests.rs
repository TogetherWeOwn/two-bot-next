//! Acceptance: backup/upload/snapshot failures emit stable `code=` tokens.
//!
//! BUILDER CONTRACT: this file is frozen. Build on the test card's branch,
//! keep every test here verbatim, and make the suite green by changing
//! production code only — add a stable `code=<token>` to every failure line
//! in `cmd_backup`, `cmd_backup_upload`, `cmd_guild_config_snapshot` and
//! `upload_failure_message` in `crates/bot/src/backup_cli.rs`. Do not edit
//! this file or the `#[cfg(test)] mod backup_stable_error_codes_acceptance_tests;`
//! wiring in `main.rs`.
//!
//! - Every `eprintln!`/`format!` failure site listed below must contain a
//!   `code=` token on the same invocation: `code=[a-z0-9_]{1,32}`.
//!   The token vocabulary is yours to choose, but each failure class needs a
//!   stable code an agent can match without substring-matching English.
//!   At least 12 distinct codes across the file (there are 30 sites;
//!   grouping is allowed, a single catch-all is not).
//! - Failure output keeps its human-readable text; the code is additive.
//!   Secrets, URLs, argv and child output stay redacted as today.
//! - Success lines stay byte-identical (see GREEN controls).
//! - No new env vars, dependencies or behavior beyond the additive token.
//!
//! Suite map (all offline: source pins + pure helper calls, no DB, no network,
//! no process env mutation):
//!
//! - backup failure pins (RED now: free text, no `code=`): database URL,
//!   retention refusal, dest create, pool open, stat, empty event log,
//!   dump failed, prune failed.
//! - upload failure pins (RED now): usage, not-regular-file, empty file,
//!   S3 target, read failed, PUT status, PUT failed.
//! - snapshot failure pins (RED now): token load, token check, guild id,
//!   governed API, identity, capture, atomic write, re-read, hash changed,
//!   seal missing, local-only refusal.
//! - upload-helper pins (RED now): exit-nonzero, spawn failed, wait failed,
//!   timed out.
//! - code vocabulary pins (RED now: zero codes): token shape + distinctness.
//! - GREEN controls (pass before and after): retention parse/prune helpers,
//!   S3 object-key helper, and success markers byte-identical.

use two_bot_core::backup::retention;

// ---------------------------------------------------------------------------
// backup failure pins (RED now)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// upload failure pins (RED now)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// snapshot failure pins (RED now)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// upload-helper pins (RED now)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// code vocabulary pins (RED now)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// GREEN controls: valid paths byte-identical (pass before and after)
// ---------------------------------------------------------------------------

#[test]
fn control_retention_prune_arithmetic() {
    let newest_first = ["c", "b", "a"];
    assert!(retention::to_prune::<&str>(&[], 1).is_empty());
    assert!(retention::to_prune(&newest_first, 3).is_empty());
    assert!(retention::to_prune(&newest_first, 5).is_empty());
    assert_eq!(retention::to_prune(&newest_first, 1), &["b", "a"][..]);
    assert_eq!(retention::to_prune(&newest_first, 2), &["a"][..]);
}
