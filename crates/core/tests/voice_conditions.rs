//! Hermetic V6b acceptance cases against the public condition core API,
//! including every exact conditional case in the shared template corpus.

use proptest::prelude::*;
use two_bot_core::voice_conditions::{
    parse_condition, Condition, ConditionFacts, Conditions, MAX_CONDITION_BYTES,
};
use two_bot_core::voice_naming::{
    parse, render, render_str, Evaluation, ExtensionPolicy, RoomContext, Template,
};

/// A parent-style V6 policy: this slice's conditions plus a stand-in for the
/// V6a styling pass that upper-cases `upper` bodies.
struct V6<'f> {
    conditions: Conditions<'f>,
}

impl ExtensionPolicy for V6<'_> {
    fn conditional(&self, source: &str, evaluation: &mut Evaluation<'_, Self>) -> String {
        self.conditions.evaluate(source, evaluation)
    }

    fn styled(
        &self,
        modes: &str,
        body: &Template,
        _source: &str,
        evaluation: &mut Evaluation<'_, Self>,
    ) -> String {
        let text = evaluation.evaluate(body);
        if modes == "upper" {
            text.to_uppercase()
        } else {
            text
        }
    }
}

/// Unix timestamp at `hour` UTC on the first day matching the labels.
fn clock(weekday: &str, month: &str, hour: i64) -> i64 {
    let wanted = format!("{weekday}|{month}");
    (0..400)
        .map(|day| day * 86_400 + hour * 3_600)
        .find(|&timestamp| {
            let room = RoomContext {
                timestamp,
                ..RoomContext::default()
            };
            render_str("@@weekday@@|@@month@@", &room) == wanted
        })
        .expect("every weekday occurs in every month of a year")
}

/// One owner alone in temporary room 3, Wednesday noon in September.
fn room() -> RoomContext {
    RoomContext {
        room_number: 3,
        owner_name: "Alex".to_string(),
        member_count: 1,
        owner_present: true,
        timestamp: clock("Wednesday", "September", 12),
        ..RoomContext::default()
    }
}

fn facts() -> ConditionFacts {
    ConditionFacts {
        owner_id: Some("100".to_string()),
        member_ids: vec!["100".to_string()],
        ..ConditionFacts::default()
    }
}

/// Unfinalized output: no trim, truncation or fallback.
fn eval(template: &str, room: &RoomContext, facts: &ConditionFacts) -> String {
    let policy = V6 {
        conditions: Conditions::new(facts),
    };
    Evaluation::new(room, &policy).evaluate(&parse(template))
}

fn holds(condition: &str, room: &RoomContext, facts: &ConditionFacts) -> bool {
    parse_condition(condition).holds(facts, room)
}

#[test]
fn unknown_conditions_are_false_and_never_panic() {
    let solo = room();
    let everything = ConditionFacts {
        owner_playing: true,
        owner_live_discord: true,
        private: true,
        ..facts()
    };
    for condition in [
        "",
        "   ",
        "NOT_DEFINED",
        "!PRIVATE",
        "PRIVATE FULL",
        "OWNER=100",
        "ROLE=7",
        "FULL:1",
        "@@unknown@@ = 1",
        "\u{1F3AE} > 1",
        "99999999999999999999 > 1",
    ] {
        assert_eq!(
            parse_condition(condition),
            Condition::Unknown,
            "{condition}"
        );
        assert!(!holds(condition, &solo, &everything), "{condition}");
    }
    assert_eq!(eval("{{NOT_DEFINED ??yes//no}}", &solo, &everything), "no");

    // Over-long conditions are unknown even when they would otherwise match.
    let id = "9".repeat(MAX_CONDITION_BYTES);
    let member = ConditionFacts {
        member_ids: vec![id.clone()],
        ..facts()
    };
    assert!(!holds(&format!("MEMBER:{id}"), &solo, &member));
    let short = &id[..MAX_CONDITION_BYTES - "MEMBER:".len()];
    let member = ConditionFacts {
        member_ids: vec![short.to_string()],
        ..facts()
    };
    assert!(holds(&format!("MEMBER:{short}"), &solo, &member));
}

// ---------------------------------------------------------------------------
// Shared template corpus
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn property_condition_nodes_never_panic(
        pieces in proptest::collection::vec(
            proptest::sample::select(vec![
                "{{", "}}", "??", "//", "FULL", "OWNER", "ROLE:", "7", " ", "=", "!=", "<",
                "@@num@@", "$#", "##", "[[a/b]]", "\"\"upper:", "\"\"", "<<x/y>>", "GAME:",
            ]),
            0..48,
        )
    ) {
        let template = pieces.concat();
        let facts = facts();
        let out = render(&parse(&template), &room(), &V6 { conditions: Conditions::new(&facts) });
        prop_assert!(!out.is_empty());
        prop_assert!(out.chars().count() <= 100);
        // Same input, same name.
        let again = render(&parse(&template), &room(), &V6 { conditions: Conditions::new(&facts) });
        prop_assert_eq!(out, again);
    }
}
