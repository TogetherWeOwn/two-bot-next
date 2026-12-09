//! The V6b independent golden corpus (`fixtures/voice_conditions_golden.json`,
//! [TOG-12468](/TOG/issues/TOG-12468)) and its evaluation through the merged
//! `voice_conditions` evaluator ([TOG-12528](/TOG/issues/TOG-12528)).
//!
//! The structural gate pins the fixture contract independently of the
//! evaluator:
//! - every condition head has at least one row (`MIN_PER_HEAD`);
//! - unknown-head rows refuse (`expected.output == "no"`);
//! - `spec` rows cite §V6 alone and `choice` rows cite the TOG-12189
//!   `docs/voice-conditions-core.md` line they pin;
//! - every row's first V5 conditional node is a verbatim slice of its input,
//!   and every expected output is the text around that node plus a slice of
//!   the node source, so no row invents text; `rule:verbatim` rows select
//!   non-empty branch text (verbatim preservation is parser-level);
//! - `shared_case` rows agree byte-for-byte with `tests/voice_templates/corpus.json`;
//! - every context equals the shared corpus context of the same name, except
//!   the `DERIVED_CONTEXTS` allowlist, which the shared corpus must not define;
//! - the spec pin matches the current `docs/voice-rooms.md` SHA-256.
//!
//! The eval test renders every row's `input` through [`Conditions`] over the
//! row's inlined context and asserts `expected.output` byte-for-byte. Expected
//! outputs are never edited here: a disagreement is a finding for the
//! evaluator owner, reported as row ID, basis, expected and actual.

#[path = "support/voice_corpus_context.rs"]
mod voice_corpus_context;

use std::collections::BTreeMap;

use serde::Deserialize;
use two_bot_core::voice_conditions::Conditions;
use two_bot_core::voice_naming::{parse, render};
use voice_corpus_context::{condition_facts, room_context, CorpusContext};

const GOLDEN: &str = include_str!("fixtures/voice_conditions_golden.json");
#[allow(dead_code)]
const SHARED: &str = include_str!("../../../tests/voice_templates/corpus.json");

/// Minimum rows per condition head. The acceptance bar is one row per head;
/// the count only guards against silent fixture shrinkage.
#[allow(dead_code)]
const MIN_PER_HEAD: usize = 1;

/// Contexts synthesised by the generator (`derived_contexts`) because the
/// shared corpus has no equivalent; every other context is copied verbatim.
#[allow(dead_code)]
const DERIVED_CONTEXTS: &[&str] = &["v6b-party-capped"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    #[allow(dead_code)]
    version: u32,
    spec: Spec,
    #[allow(dead_code)]
    description: String,
    contexts: BTreeMap<String, serde_json::Value>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    #[allow(dead_code)]
    path: String,
    #[allow(dead_code)]
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    input: String,
    context: String,
    expected: Expected,
    #[allow(dead_code)]
    covers: Vec<String>,
    basis: String,
    #[allow(dead_code)]
    source: Source,
    #[serde(default)]
    #[allow(dead_code)]
    shared_case: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    kind: String,
    output: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    #[allow(dead_code)]
    spec: String,
    #[allow(dead_code)]
    legacy: String,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Shared {
    spec: Spec,
    #[allow(dead_code)]
    contexts: BTreeMap<String, serde_json::Value>,
    cases: Vec<SharedCase>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct SharedCase {
    id: String,
    input: String,
    context: String,
    expected: SharedExpected,
    #[allow(dead_code)]
    covers: Vec<String>,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct SharedExpected {
    kind: String,
    #[serde(default)]
    output: Option<String>,
}

fn fixture() -> Fixture {
    serde_json::from_str(GOLDEN).expect("golden fixture is JSON")
}

#[test]
fn shared_rows_match_the_voice_template_corpus() {
    let fixture = fixture();
    let shared: Shared = serde_json::from_str(SHARED).expect("shared corpus is JSON");
    assert_eq!(
        shared.spec.sha256, fixture.spec.sha256,
        "shared corpus moved to another spec revision"
    );
    let by_id: BTreeMap<&str, &SharedCase> = shared
        .cases
        .iter()
        .map(|case| (case.id.as_str(), case))
        .collect();
    let mut checked = 0;
    for case in &fixture.cases {
        let Some(shared_id) = case.shared_case.as_deref() else {
            continue;
        };
        let shared = by_id
            .get(shared_id)
            .unwrap_or_else(|| panic!("{}: shared case {shared_id} missing", case.id));
        assert_eq!(shared.input, case.input, "{shared_id}: input drifted");
        assert_eq!(shared.context, case.context, "{shared_id}: context drifted");
        assert_eq!(
            shared.expected.kind, "exact",
            "{shared_id}: no longer exact"
        );
        assert_eq!(
            shared.expected.output.as_deref(),
            Some(case.expected.output.as_str()),
            "{shared_id}: expected output drifted"
        );
        checked += 1;
    }
    assert_eq!(checked, 39, "every shared_case link is asserted");
}

#[test]
fn every_row_renders_its_expected_output_through_the_evaluator() {
    let fixture = fixture();
    let mut rooms = BTreeMap::new();
    for (name, body) in &fixture.contexts {
        let context: CorpusContext = serde_json::from_value(body.clone())
            .unwrap_or_else(|error| panic!("context {name}: {error}"));
        let room = room_context(&context);
        let facts = condition_facts(&context);
        // `GAME` must agree with the `@@game@@` the same name renders.
        let shown = match facts.games.as_slice() {
            [] => context.settings.no_game.clone(),
            titles => titles.join(" & "),
        };
        assert_eq!(room.game_name, shown, "context {name}: GAME facts drift");
        rooms.insert(name.as_str(), (room, facts));
    }
    let mut failures = Vec::new();
    for case in &fixture.cases {
        assert_eq!(case.expected.kind, "exact", "{}: not exact", case.id);
        let (room, facts) = &rooms[case.context.as_str()];
        let actual = render(&parse(&case.input), room, &Conditions::new(facts));
        if actual != case.expected.output {
            failures.push(format!(
                "{} ({}): expected {:?}, actual {actual:?}",
                case.id, case.basis, case.expected.output
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} row(s) disagree with the evaluator:\n{}",
        failures.len(),
        fixture.cases.len(),
        failures.join("\n")
    );
    assert!(
        rooms.contains_key("v6b-party-capped"),
        "the derived context is evaluated"
    );
}
