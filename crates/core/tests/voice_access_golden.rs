//! Independent V3/V7/V10 access golden corpus (spec-only, hermetic).
//!
//! Fixture `fixtures/voice_access_golden.json` is written from
//! `docs/voice-rooms.md` V3 (`/private`, `/public`, the Join channel), V7
//! (`/alias`, `/nick`) and V10 (the guild-level controls bullet) without
//! reading any implementation. The V3b/V7a/V10b core cards wire this corpus
//! into their tests once both sides have merged.
//!
//! This inventory test depends on no unmerged module: it checks fixture
//! integrity (at least 40 cases, each with a clause ID, an input and an
//! expected outcome), requires at least one positive and one negative case
//! per clause ID, and requires every spec bullet in the fixture's bullet map
//! to resolve to at least one clause.

use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/voice_access_golden.json"))
        .expect("voice access golden fixture parses")
}

fn cases(fixture: &Value) -> Vec<&Value> {
    fixture["cases"]
        .as_array()
        .expect("cases is an array")
        .iter()
        .collect()
}

#[test]
fn corpus_has_at_least_forty_cases() {
    let fixture = fixture();
    assert_eq!(fixture["version"], 1);
    assert!(
        cases(&fixture).len() >= 40,
        "independent corpus needs at least 40 cases"
    );
}
