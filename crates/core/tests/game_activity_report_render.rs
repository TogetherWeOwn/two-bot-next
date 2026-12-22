//! Acceptance pins for the read-only aggregate game-activity operator
//! report renderer (pure layer; the DB and CLI halves live in
//! `crates/cutover/tests/game_activity_report_db.rs` and
//! `game_activity_report_cli.rs`).
//!
//! The contract these tests pin, mirroring the reengagement renderer's
//! placement next to its domain type (`crates/core/src/inactivity.rs`):
//!
//! - `render_game_activity_report(guild_id, rows)` emits one JSON object:
//!   `{"guild_id": <echo>, "rows": [...], "truncated": <bool>}` plus a
//!   `"hint"` string exactly when `rows` is empty. Each row is exactly
//!   `{"game", "total_play_ms", "in_voice_ms", "session_count"}` — there is
//!   no member/user field anywhere (the aggregates table carries no member
//!   column by construction, and the report must not invent one).
//! - Untitled games (`game: None`, stored as `''`) render as the placeholder
//!   `GAME_ACTIVITY_UNTITLED_PLACEHOLDER` = `"(untitled)"`.
//! - Ordering is deterministic and input-order independent:
//!   `total_play_ms` desc, then `in_voice_ms` desc, then game title asc
//!   with the untitled row first among full ties.
//! - At most `GAME_ACTIVITY_REPORT_MAX_ROWS` (= 100) rows render;
//!   `"truncated": true` when bounded input was cut.
//! - Rows belonging to another guild never render, even if a caller hands
//!   them in (defense in depth behind the guild-scoped store read).
//! - `render_game_activity_unscoped()` is the no-`--guild` output: the same
//!   object shape with `"guild_id": null`, no rows, and a hint naming
//!   `--guild` (the `render_reengagement_unscoped` precedent).

use two_bot_core::game_activity::{render_game_activity_report, GuildGameAggregate};

const GUILD: &str = "100000000000000010";
const OTHER_GUILD: &str = "100000000000000011";
const MIN_MS: i64 = 60_000;

fn aggregate(
    guild_id: &str,
    game: Option<&str>,
    total_play_ms: i64,
    in_voice_ms: i64,
    session_count: u64,
) -> GuildGameAggregate {
    GuildGameAggregate {
        guild_id: guild_id.to_owned(),
        game: game.map(str::to_owned),
        total_play_ms,
        in_voice_ms,
        session_count,
    }
}

fn parse(report: &str) -> serde_json::Value {
    serde_json::from_str(report).expect("report is one JSON object")
}

fn rows_of(report: &serde_json::Value) -> &Vec<serde_json::Value> {
    report["rows"].as_array().expect("rows is an array")
}

#[test]
fn another_guilds_rows_never_render() {
    let rows = vec![
        aggregate(
            OTHER_GUILD,
            Some("SecretOtherGuildGame"),
            999 * MIN_MS,
            0,
            7,
        ),
        aggregate(GUILD, Some("Apex"), MIN_MS, 0, 1),
    ];
    let report = render_game_activity_report(GUILD, &rows);
    assert!(
        !report.contains("SecretOtherGuildGame"),
        "other guild's game leaked:\n{report}"
    );
    assert!(
        !report.contains(OTHER_GUILD),
        "other guild id leaked:\n{report}"
    );
    let parsed = parse(&report);
    assert_eq!(rows_of(&parsed).len(), 1);
    assert_eq!(rows_of(&parsed)[0]["game"], "Apex");
}
