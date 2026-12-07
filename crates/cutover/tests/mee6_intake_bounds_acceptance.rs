//! MEE6 intake bounds: hostile exports fail closed with bounded errors
//! (failing first, tests only).
//!
//! Base: `164343832156c3172dbbcfddd53892353cae23a5` (main at acceptance
//! authoring). At that base the MEE6 parsers accept any player count and
//! accumulate one problem per malformed row with no bound: a 180 000-row
//! export parses to a 180 000-row vec and a 200 000-row hostile export fails
//! with a 200 000-line error. The hostile tests are RED on that base for
//! exactly that reason, while the valid-import controls stay green. The paired
//! builder implements production code only and must NOT edit this file; the
//! tests pass unmodified once parsing enforces the contract below. No failing
//! test merges: this file is handed off unpublished for the builder's final
//! green implementation pull request. (CLI byte caps are covered by
//! `untrusted_file_intake_cap_acceptance.rs`, the staging manifest by
//! `staging_manifest_cap_acceptance.rs`.)
//!
//! ## Builder contract
//!
//! - Every hostile fixture below is under the 8 MiB file cap (each test
//!   self-checks its byte size), so a correct implementation refuses them via
//!   a player/problem bound, not the byte cap. Any player bound above ~200 000
//!   would be meaningless — the byte cap admits at most ~220 000 minimal
//!   rows — so the fixtures exceed every meaningful bound.
//! - Bound vocabulary (case-insensitive; one required): `exceeds` /
//!   `too many` / `too large` / `oversized` / `limit` / `maximum` / `cap` /
//!   `bound` / `truncated` / `more than`.
//! - Role vocabulary per parser (case-insensitive; one required): XP parser
//!   `player` / `export` / `row` / `mee6`; rewards parser `reward` / `role` /
//!   `export` / `mee6`.
//! - Truncated problem lists keep at most `MAX_KEPT_PROBLEMS` entries and
//!   carry a receipt: one entry matching `truncat*` / `remain*` / `omitt*` /
//!   `additional` / `further` / `suppress*` / `not shown`, or `N more` with a
//!   count. Counts are preserved in the receipt; content is truncated.
//! - Controls: valid exports parse byte-identical (exact rows pinned below),
//!   and extreme nesting keeps failing closed. Any over-blocking or rewording
//!   of the valid path fails the controls.

use two_bot_cutover::parse_mee6_export;

/// Maximum accumulated problems any correct implementation keeps: generous
/// headroom over any sane truncation bound, tight enough to prove hostile
/// input cannot grow the error 1:1 with rows.
#[allow(dead_code)]
const MAX_KEPT_PROBLEMS: usize = 5000;

#[test]
fn xp_parse_fails_closed_on_extreme_nesting() {
    // Depth alone already fails closed at the JSON recursion limit; this pins
    // that behavior so the new bounds cannot regress it into a panic or hang.
    let nested = format!("{}{}", "[".repeat(300), "]".repeat(300));
    let err = parse_mee6_export(&nested).expect_err("extreme nesting must fail closed");
    assert!(
        err.problems.len() <= 10,
        "nesting failure must stay a short error, got {} problems",
        err.problems.len()
    );
}
