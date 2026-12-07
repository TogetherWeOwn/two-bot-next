use two_bot_core::voice_naming::{
    parse, Evaluation, ExtensionPolicy, PassthroughExtensions, Template,
};
use two_bot_core::voice_template_lint::lint;

const PASSTHROUGH: PassthroughExtensions = PassthroughExtensions;

/// Minimal stand-in for a V6 conditions policy: `{{COND ?? yes // no}}` with
/// a handful of keywords; every other condition is false.
#[allow(dead_code)]
struct TestConditions;

impl ExtensionPolicy for TestConditions {
    fn conditional(&self, source: &str, evaluation: &mut Evaluation<'_, Self>) -> String {
        let inner = &source[2..source.len() - 2];
        let Some((condition, branches)) = inner.split_once("??") else {
            return String::new();
        };
        let (yes, no) = branches.split_once("//").unwrap_or((branches, ""));
        let room = evaluation.context();
        let truth = match condition.trim() {
            "LIVE" => room.live_count > 0,
            "FULL" => room.user_limit > 0 && room.member_count >= room.user_limit,
            "GAME" => room.members_playing > 0,
            // 1970-01-01 was a Thursday; 0 is Sunday and 6 is Saturday.
            "WEEKEND" => matches!((room.timestamp.div_euclid(86_400) + 4) % 7, 0 | 6),
            _ => false,
        };
        evaluation.evaluate(&parse(if truth { yes } else { no }))
    }

    fn styled(
        &self,
        _modes: &str,
        body: &Template,
        _source: &str,
        evaluation: &mut Evaluation<'_, Self>,
    ) -> String {
        evaluation.evaluate(body).to_uppercase()
    }
}

// --- parse errors -----------------------------------------------------------

// --- unknown tokens -----------------------------------------------------------

// --- empty renders ------------------------------------------------------------

#[test]
fn empty_render_is_not_reported_for_a_name_in_every_scenario() {
    assert!(lint("Room ##", &PASSTHROUGH).is_clean());
    assert!(lint("@@game_name@@", &PASSTHROUGH).is_clean());
}

// --- conditions that never match --------------------------------------------

// --- bounds -----------------------------------------------------------------

// --- preview ----------------------------------------------------------------

// --- properties -------------------------------------------------------------
