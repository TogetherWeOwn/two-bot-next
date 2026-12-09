//! Offline classification/attribution corpus executed against pinned legacy code.
//! See docs/classifier-golden.md for the assertion map and excluded report surfaces.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use two_bot_core::community::{classify, ClassifierConfig, ClassifyInput};
use two_bot_core::invites::{
    attribute_joins, invite_growth, InviteState, InviteTracker, MemSnapshots,
};

fn fixture() -> Value {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/classifier_legacy.json")).unwrap();
    assert_eq!(fixture["version"], 1);
    assert_eq!(
        fixture["source"]["revision"],
        "96777468472f23a02a1e97a43ffab3912fe5df2a"
    );
    fixture
}

fn text(value: &Value) -> &str {
    value.as_str().expect("fixture string")
}

fn flag(value: &Value) -> bool {
    value.as_bool().unwrap_or(false)
}

fn actor(input: &Value) -> ClassifyInput {
    ClassifyInput {
        guild_id: text(&input["guildId"]).to_owned(),
        actor_id: text(&input["actorId"]).to_owned(),
        is_bot: flag(&input["isBot"]),
        webhook_id: input["webhookId"].as_str().map(str::to_owned),
        is_staff_automation: flag(&input["isStaffAutomation"]),
        is_raid: flag(&input["isRaid"]),
        is_staging: flag(&input["isStaging"]),
        is_test: flag(&input["isTest"]),
    }
}

fn counters(value: &Value) -> HashMap<String, u64> {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(code, count)| (code.clone(), count.as_u64().unwrap()))
        .collect()
}

#[test]
fn community_exclusions_and_precedence_match_legacy() {
    let f = fixture();
    let env = f["env"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), text(value).to_owned()))
        .collect();
    let config = ClassifierConfig::from_map(&env);
    let cases = f["community"].as_array().unwrap();
    assert_eq!(cases.len(), 18, "do not silently delete golden coverage");
    let mut ids = HashSet::new();
    for case in cases {
        let id = text(&case["id"]);
        assert!(ids.insert(id), "duplicate case {id}");
        let result = classify(&config, &actor(&case["input"]));
        assert_eq!(
            json!({
                "classification": result.classification,
                "classifierVersion": result.classifier_version,
                "matchedRule": result.matched_rule,
            }),
            case["expect"],
            "community case {id}"
        );
    }
}

#[test]
fn window_and_live_invite_attribution_match_legacy() {
    let f = fixture();
    let cases = f["invites"].as_array().unwrap();
    assert_eq!(cases.len(), 16, "all legacy golden cases must be retained");
    let tracker = InviteTracker::new(MemSnapshots::new());
    let mut ids = HashSet::new();
    let mut buckets = HashSet::new();
    for case in cases {
        let id = text(&case["id"]);
        assert!(ids.insert(id), "duplicate case {id}");
        buckets.insert(text(&case["expectCategory"]));
        let scenario = &case["scenario"];
        match text(&case["kind"]) {
            "window" => {
                let current: Vec<_> = scenario["currentUses"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|inv| InviteState {
                        code: text(&inv["code"]).to_owned(),
                        uses: inv["uses"].as_u64().unwrap(),
                        inviter_id: None,
                        channel_id: None,
                        max_uses: 0,
                        temporary: false,
                    })
                    .collect();
                let growth = invite_growth(&counters(&scenario["prevUses"]), &current);
                assert_eq!(growth, counters(&case["growth"]), "growth case {id}");
                let count = usize::try_from(scenario["joinCount"].as_u64().unwrap()).unwrap();
                let out = attribute_joins(&growth, count, flag(&scenario["guildHasVanity"]));
                assert_eq!(out.len(), count, "join count case {id}");
                assert_eq!(
                    json!(out.iter().map(|a| &a.source).collect::<Vec<_>>()),
                    case["expect"]["sources"],
                    "sources case {id}"
                );
                assert_eq!(
                    json!(out.iter().map(|a| a.exact).collect::<Vec<_>>()),
                    case["expect"]["exact"],
                    "exactness case {id}"
                );
            }
            "legacy-attribute" => {
                let grew: Vec<_> = scenario["grew"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|code| text(code).to_owned())
                    .collect();
                assert_eq!(
                    tracker.attribute(&grew, flag(&scenario["guildHasVanity"])),
                    text(&case["expect"]["source"]),
                    "live attribution case {id}"
                );
            }
            kind => panic!("unknown golden kind {kind}"),
        }
    }
    assert_eq!(
        buckets,
        HashSet::from([
            "ambiguous",
            "unknown",
            "vanity",
            "invite-exact",
            "invite-placed"
        ])
    );
}
