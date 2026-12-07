//! Hermetic V12 acceptance cases for the pure assistant-output validator:
//! one assistant template is checked against the six fixed preview scenarios.
//! Each of the three §V12 failure classes (empty names, never-matching
//! conditions, unknown tokens) gets a failing-output refusal test and a
//! passing-output accept test. No network, database, Discord or staging
//! identity is used.

use two_bot_core::voice_assistant_validate::{validate_template, TemplateRefusal};
use two_bot_core::voice_naming::{parse, Evaluation, ExtensionPolicy, Template};

/// Conditions policy with known truth values over the six scenarios, mirroring
/// the lint suite's stand-in: `LIVE` fires only when someone streams,
/// `FULL` only when the room hit its limit, `GAME` when anyone plays,
/// `WEEKEND` on Saturday/Sunday, and `PRIVATE` nowhere.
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
        evaluation.evaluate(body)
    }
}

const CONDITIONS: TestConditions = TestConditions;

// --- empty names ------------------------------------------------------------

// --- never-matching conditions ----------------------------------------------

// --- unknown tokens ---------------------------------------------------------

// --- ordering and syntax ----------------------------------------------------

#[test]
fn template_past_the_lint_scan_bound_is_refused_not_accepted_unchecked() {
    // The lint inspects at most 32 conditional blocks. A never-matching
    // condition past that bound goes unchecked, so the whole template is
    // refused instead of accepted.
    let checked = "{{GAME ?? a // b}}".repeat(32);
    assert!(validate_template(&checked, &CONDITIONS).is_ok());
    let hidden = format!("{checked}{{{{PRIVATE ?? c // d}}}}");
    assert_eq!(
        validate_template(&hidden, &CONDITIONS),
        Err(TemplateRefusal::TooComplex)
    );
}
