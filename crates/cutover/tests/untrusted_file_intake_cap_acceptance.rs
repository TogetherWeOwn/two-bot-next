//! Untrusted file intake caps: every cutover import CLI refuses an over-cap
//! file before any parse, database or network touch (failing first, tests only).
//!
//! Base: `164343832156c3172dbbcfddd53892353cae23a5` (main at acceptance
//! authoring). At that base the CLI read sites below buffer their whole input
//! with `std::fs::read` / `read_to_string` and only then discover the file is
//! hostile: an over-cap file sails through the missing cap and either dies at
//! a downstream fence (database URL, Discord token, TLS policy) or is parsed
//! and reported as if fine. The over-cap tests are RED on that base for
//! exactly that reason, while the controls stay green. The paired builder
//! implements production code only and must NOT edit this file; the tests pass
//! unmodified once every site enforces the contract below. No failing test
//! merges: this file is handed off unpublished for the builder's final green
//! implementation pull request. (The staging-manifest read site lives in the
//! library, not a CLI, and is covered by
//! `staging_manifest_cap_acceptance.rs`; MEE6 row bounds by
//! `mee6_intake_bounds_acceptance.rs`.)
//!
//! ## Builder contract
//!
//! - One byte cap everywhere: `INTAKE_CAP_BYTES` (8 MiB, matching the capped
//!   operator-tool siblings). Exactly the cap is admitted; one byte more is
//!   refused. A site that justifies a smaller cap routes the correction
//!   through this file's author; the builder never edits this file. One site
//!   has a larger cap since #3720: the rollback import takes 64 MiB, because
//!   it has to take every file that `rollback-delta --export` writes, and the
//!   export refuses to write more.
//! - The refusal fires before any parse, database or network touch: with no
//!   credentials configured, an over-cap run names the cap, never a downstream
//!   fence.
//! - Size vocabulary (case-insensitive; one size word plus one unit required):
//!   size words `exceeds` / `too large` / `oversized` / `too big` /
//!   `larger than`, units `MiB` / `KiB` / `bytes`.
//! - File-role words per site (case-insensitive; one required): MEE6 XP import
//!   `export` / `mee6` / `player`; rewards probe export `export` / `mee6` /
//!   `reward`; rewards probe roles `role`; voice config `voice` / `config` /
//!   `v11`; rollback import `import` / `delta` / `ndjson` / `export`; legacy
//!   mapping `mapping` / `spec`.
//! - A refused run exits non-zero and prints no report to stdout.
//! - The NDJSON row path additionally refuses a single line that alone exceeds
//!   any sane line bound: the 2 MiB single-line fixture (2 MiB total, under
//!   the file cap, so only a line cap can refuse it) must be refused with a
//!   bound word naming the line.
//! - Controls: at-cap files sail through the read to the downstream fence (or
//!   succeed outright where the path is offline), small valid files keep
//!   parsing, and the voice library's existing 256 KiB decode cap keeps
//!   refusing. Any over-blocking fails the controls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use two_bot_core::voice_config::{decode_configuration, GuildInventory};
use two_bot_cutover::legacy_mapping::MappingSpec;
use two_bot_cutover::rollback_delta::MAX_EXPORT_BYTES;
use two_bot_cutover::rollback_import::parse_import;
use two_bot_cutover::voice_config_apply::{plan_apply, ApplyPlan};

/// The intake byte cap every read site must enforce: 8 MiB, matching the
/// capped operator-tool siblings. Boundary: exactly this many bytes is
/// admitted, one byte more is refused before any parse or I/O.
const INTAKE_CAP_BYTES: usize = 8 * 1024 * 1024;

/// Reserved-block guild that is never the live guild, so no test needs the
/// live-guild opt-in.
const GUILD: &str = "900000000000000001";

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// Unique scratch file under the run-owned scratch dir (shared-controller
/// convention), falling back to the process temp dir.
fn scratch_file(tag: &str) -> PathBuf {
    let base = std::env::var_os("PAPERCLIP_RUN_SCRATCH_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("PAPERCLIP_SCRATCH_DIR").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&base);
    let id = NEXT_FILE.fetch_add(1, Ordering::SeqCst);
    base.join(format!("intake-cap-{}-{id}-{tag}", std::process::id()))
}

fn write_scratch(tag: &str, contents: &[u8]) -> PathBuf {
    let path = scratch_file(tag);
    std::fs::write(&path, contents).expect("scratch file must be writable");
    path
}

/// True when `stderr` carries a fixed-vocabulary size refusal: one size word
/// plus one unit, case-insensitive. This is the contract's size half.
fn is_size_refusal(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    let size_word = ["exceed", "too large", "oversiz", "too big", "larger than"]
        .into_iter()
        .any(|w| lower.contains(w));
    let unit = ["mib", "kib", "bytes", "byte"]
        .into_iter()
        .any(|u| lower.contains(u));
    size_word && unit
}

/// True when `stderr` carries a bound refusal (row, line or player bound):
/// bound words only, no byte unit required. This is the contract's bound half.
fn is_bound_refusal(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "exceed",
        "too many",
        "too large",
        "oversiz",
        "too big",
        "larger than",
        "limit",
        "maximum",
        "capped",
        "cap ",
        "cap:",
        "(cap",
        "bound",
        "truncat",
        "more than",
    ]
    .into_iter()
    .any(|w| lower.contains(w))
}

/// True when `stderr` names one of the file-role words for the site under test.
fn names_role(stderr: &str, roles: &[&str]) -> bool {
    let lower = stderr.to_lowercase();
    roles.iter().any(|r| lower.contains(&r.to_lowercase()))
}

/// Run a CLI under test with a fully cleared environment: no database URL, no
/// Discord token, no inherited connection settings. A capped read refuses
/// before noticing anything is missing; an uncapped read falls through to a
/// downstream fence.
fn run(bin: &str, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_clear()
        .output()
        .expect("CLI under test must spawn")
}

/// Minimal valid V11 voice document (the stored-defaults shape). It is never
/// decoded on the paths under test — the Discord-credential fence fires first
/// — but keeping it valid proves the file sails through the read on its own
/// merits rather than as malformed input.
fn voice_document() -> String {
    serde_json::json!({
        "version": 1,
        "guild_id": GUILD,
        "creators": [],
        "templates": [],
        "aliases": [],
        "lists": [],
        "logging": null,
        "settings": {
            "creation_enabled": true,
            "unique_names": false,
            "no_game_label": "General",
            "force_single_game": false,
            "count_members_without_activity": false,
            "time_zone": "UTC",
            "text_channel_name": "voice-chat",
            "text_viewer_role_id": null,
            "command_role_id": null,
            "command_roles": []
        }
    })
    .to_string()
}

/// Over-cap NDJSON that sails through every other check: exactly 50 000
/// `events` rows (the per-table row-cap boundary itself) with bytes past the
/// cap, so only the missing size enforcement can be blamed pre-fix.
fn over_cap_ndjson() -> String {
    let mut out = String::with_capacity(MAX_EXPORT_BYTES + INTAKE_CAP_BYTES);
    for id in 0..50_000 {
        out.push_str(&format!(
            "{{\"table\":\"events\",\"row\":{{\"id\":{id},\"pad\":\"{}\"}}}}\n",
            "x".repeat(1_300)
        ));
    }
    assert!(out.len() > MAX_EXPORT_BYTES, "fixture must clear the cap");
    out
}

#[test]
fn rollback_import_refuses_over_cap_file_before_parsing_it() {
    let path = write_scratch("rollback-over", over_cap_ndjson().as_bytes());
    let output = run(
        env!("CARGO_BIN_EXE_rollback-delta"),
        &["import", "--file", &path.to_string_lossy()],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let _ = std::fs::remove_file(&path);
    assert!(
        !output.status.success(),
        "over-cap file must be refused, got exit 0 with: {stdout}"
    );
    assert!(
        is_size_refusal(&stderr),
        "refusal must name the size cap, got: {stderr}"
    );
    assert!(
        names_role(&stderr, &["import", "delta", "ndjson", "export"]),
        "refusal must name the file role, got: {stderr}"
    );
    assert!(output.stdout.is_empty(), "refusal prints no plan");
}

#[test]
fn rollback_import_refuses_an_overlong_single_line() {
    let line = format!(
        "{{\"table\":\"events\",\"row\":{{\"pad\":\"{}\"}}}}",
        "x".repeat(2 * 1024 * 1024)
    );
    assert!(
        line.len() > 1024 * 1024,
        "line must clear any sane line bound"
    );
    assert!(
        line.len() < INTAKE_CAP_BYTES,
        "line must stay under the file cap"
    );
    // Map the Ok payload to () FIRST: on RED the parser accepts the 2 MiB
    // row and expect_err would Debug-print all 2 MiB into one log line,
    // which wedges the CI log runner until the job times out.
    let err = parse_import(&line)
        .map(|_| ())
        .expect_err("a 2 MiB single line must be refused");
    let message = err.to_string();
    assert!(
        is_bound_refusal(&message),
        "refusal must name the line bound, got: {message}"
    );
    assert!(
        names_role(&message, &["line", "row", "record", "ndjson"]),
        "refusal must name the line role, got: {message}"
    );
}

#[test]
fn mapping_parse_still_refuses_malformed_spec() {
    assert!(MappingSpec::parse("{not json").is_err());
    assert!(
        MappingSpec::parse(r#"{"version":2,"tables":[]}"#).is_err(),
        "wrong version still refuses"
    );
}

#[test]
fn voice_apply_fails_closed_on_deeply_nested_document() {
    let current = decode_configuration(voice_document().as_bytes()).expect("valid V11 decodes");
    let inventory = GuildInventory {
        guild_id: GUILD.to_owned(),
        channels: BTreeMap::new(),
        roles: BTreeMap::new(),
        members: BTreeMap::new(),
    };
    let nested = format!("{}{}", "[".repeat(300), "]".repeat(300));
    match plan_apply(&current, nested.as_bytes(), &inventory) {
        ApplyPlan::Refuse { .. } => {}
        plan => panic!("deeply nested document must refuse, got: {plan:?}"),
    }
}
