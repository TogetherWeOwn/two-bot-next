//! V6 acceptance for the composed template policy: every styling mode through
//! the naming engine, nested fallback chains, stable random positions and the
//! naming fallback contract.

use two_bot_core::voice_conditions::ConditionFacts;
use two_bot_core::voice_naming::{parse, render, RoomContext};
use two_bot_core::voice_template::TemplateExtensions;

fn room(seed: u64) -> RoomContext {
    RoomContext {
        owner_name: "Alex".to_string(),
        original_creator_name: "Alex".to_string(),
        member_count: 1,
        owner_present: true,
        room_number: 1,
        seed,
        ..RoomContext::default()
    }
}

fn v6(template: &str, ctx: &RoomContext, facts: &ConditionFacts) -> String {
    render(&parse(template), ctx, &TemplateExtensions::new(facts))
}

#[test]
fn nested_fallback_chain_resolves_role_then_live_then_default() {
    let template =
        "{{ROLE:raid ??Raid crew//{{LIVE ??\"\"upper:@@owner@@\"\" live//@@owner@@'s room}}}}";
    let ctx = room(3);
    let role = vec!["raid".to_string()];
    let facts = |owner_role_ids: Vec<String>, owner_live_discord: bool| ConditionFacts {
        owner_role_ids,
        owner_live_discord,
        ..ConditionFacts::default()
    };
    assert_eq!(v6(template, &ctx, &facts(role.clone(), true)), "Raid crew");
    assert_eq!(v6(template, &ctx, &facts(role, false)), "Raid crew");
    assert_eq!(v6(template, &ctx, &facts(Vec::new(), true)), "ALEX live");
    assert_eq!(v6(template, &ctx, &facts(Vec::new(), false)), "Alex's room");
}

#[test]
fn a_condition_flip_never_rerolls_later_picks() {
    let template = "{{LIVE ??[[a/b/c]]//\"\"upper:[[d/e]]\"\"}} [[p/q/r/s]]";
    let live = ConditionFacts {
        owner_live_external: true,
        ..ConditionFacts::default()
    };
    for seed in 0..64 {
        let ctx = room(seed);
        let on = v6(template, &ctx, &live);
        let off = v6(template, &ctx, &ConditionFacts::default());
        assert_eq!(on.split(' ').nth(1), off.split(' ').nth(1), "seed {seed}");
        assert!(off.split(' ').next().is_some_and(|w| w == "D" || w == "E"));
    }
}
