//! Home gate matrix drift: `docs/home-gate-matrix.md` against the code that gates
//! each job and command. A moved gate, fence or unlisted command fails here.

use std::collections::{BTreeSet, HashMap};

use two_bot_core::{
    activation::{LiveCapability, LIVE_CLEARED_CAPABILITIES},
    FeatureGates, InteractionRouter, ModerationGates, RouterGates, SurfaceFlags,
};

use crate::activation::fixtures::{self, live};
use crate::{
    audit_runtime, automod_gateway, community_jobs, event_social, feed_jobs, giveaway_runtime,
    lfg_jobs, member_count, member_runtime, retention_alerts, retention_jobs, retention_unqueued,
    scheduled_jobs, self_role_handlers, steam_jobs, voice_snapshot::heat, website_jobs,
};

const DOC: &str = include_str!("../../../docs/home-gate-matrix.md");
const FORWARDED: &str = include_str!("../../../wrangler/src/container-env.ts");
const WRANGLER: &str = include_str!("../../../wrangler/wrangler.toml");

const FEAT: &str = include_str!("../../core/src/feature_commands.rs");
const MOD: &str = include_str!("../../core/src/moderation.rs");
const MAIN: &str = include_str!("main.rs");
const WEB: &str = include_str!("website_jobs.rs");

/// Compiled job names and the files that read their gate or apply their fence.
const JOB_SOURCES: [(&[&str], &[&str]); 16] = [
    (&website_jobs::NAMES, &[WEB]),
    (&community_jobs::NAMES, &[include_str!("community_jobs.rs")]),
    (&audit_runtime::NAMES, &[include_str!("audit_runtime.rs")]),
    (
        &scheduled_jobs::NAMES,
        &[include_str!("scheduled_jobs.rs"), FEAT],
    ),
    (
        &member_runtime::NAMES,
        &[include_str!("member_runtime.rs"), MOD],
    ),
    (
        &[self_role_handlers::RECOVERY_JOB_NAME],
        &[include_str!("self_role_handlers.rs")],
    ),
    (&[feed_jobs::NAME], &[include_str!("feed_jobs.rs"), FEAT]),
    (
        &[giveaway_runtime::REFRESH_JOB, giveaway_runtime::DRAW_JOB],
        &[include_str!("giveaway_runtime.rs"), FEAT],
    ),
    (&[lfg_jobs::NAME], &[include_str!("lfg_jobs.rs"), FEAT]),
    (
        &[retention_jobs::NAME, heat::NAME],
        &[include_str!("retention_jobs.rs"), WEB],
    ),
    (&[event_social::NAME], &[include_str!("event_social.rs")]),
    (
        &[retention_alerts::NAME],
        &[include_str!("retention_alerts.rs")],
    ),
    (
        &[retention_unqueued::NAME],
        &[
            include_str!("retention_unqueued.rs"),
            include_str!("retention_jobs.rs"),
        ],
    ),
    (
        &[automod_gateway::JOB_NAME],
        &[include_str!("automod_gateway.rs"), MAIN],
    ),
    (&[member_count::NAME], &[include_str!("member_count.rs")]),
    (&[steam_jobs::NAME], &[include_str!("steam_jobs.rs")]),
];

/// Files that name the optional commands and their enabling variables.
const OPTIONAL_SOURCES: [&str; 6] = [
    include_str!("music_commands.rs"),
    include_str!("command_runtime.rs"),
    include_str!("../../core/src/commands.rs"),
    include_str!("../../core/src/router.rs"),
    include_str!("../../core/src/lfg_list.rs"),
    include_str!("../../core/src/guild_event_tools.rs"),
];

/// Cells of every row in each table whose header starts with `first`.
fn table(first: &str) -> Vec<Vec<String>> {
    let header = format!("| {first} |");
    let mut rows = Vec::new();
    let mut lines = DOC.lines();
    while let Some(line) = lines.next() {
        if line.starts_with(&header) {
            lines.next();
            for row in lines.by_ref().take_while(|row| row.starts_with('|')) {
                let cells = row.trim().trim_matches('|');
                rows.push(cells.split(" | ").map(|c| c.trim().to_owned()).collect());
            }
        }
    }
    assert!(!rows.is_empty(), "doc lost the `{first}` table");
    rows
}

fn ticks(cell: &str) -> Vec<String> {
    cell.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// Environment variable names in a cell (`TWO_X=0` counts as `TWO_X`).
fn env_names(cell: &str) -> Vec<String> {
    let upper = |name: &String| {
        name.contains('_') && name.chars().all(|c| c == '_' || c.is_ascii_uppercase())
    };
    let names = ticks(cell).into_iter();
    names
        .map(|t| t.split('=').next().unwrap_or_default().to_owned())
        .filter(upper)
        .collect()
}

#[test]
fn every_registered_job_has_exactly_one_row() {
    let compiled: BTreeSet<&str> = JOB_SOURCES
        .iter()
        .flat_map(|(jobs, _)| *jobs)
        .copied()
        .collect();
    let documented: Vec<String> = table("Job")
        .iter()
        .filter_map(|r| ticks(&r[0]).pop())
        .collect();
    let unique: BTreeSet<&str> = documented.iter().map(String::as_str).collect();
    assert_eq!(
        (documented.len(), unique),
        (compiled.len(), compiled),
        "job rows drifted"
    );
}

#[test]
fn job_gates_and_fences_match_their_source() {
    for row in table("Job") {
        let job = ticks(&row[0]).pop().expect("job name");
        let (_, files) = JOB_SOURCES
            .iter()
            .find(|(jobs, _)| jobs.contains(&job.as_str()))
            .unwrap();
        let source = files.concat();
        let gates = env_names(&row[1]);
        let bare = row[1].contains("prerequisites") || row[1] == "database only";
        assert!(!gates.is_empty() || bare, "{job}: no env gate");
        for gate in &gates {
            assert!(
                source.contains(&format!("\"{gate}\"")),
                "{job}: {gate} is not read by its source"
            );
        }
        let fenced = source.contains("constrain_features(") || source.contains(".permitted(");
        match row[2].as_str() {
            "none" => assert!(
                !fenced && !source.contains("staging_allowlist"),
                "{job}: now fenced"
            ),
            "staging-guild" => assert!(
                source.contains("staging_allowlist"),
                "{job}: allowlist gone"
            ),
            names => {
                let listed: Vec<_> = names
                    .split(" or ")
                    .map(|name| {
                        LiveCapability::ALL
                            .into_iter()
                            .find(|c| c.as_str() == name)
                            .unwrap_or_else(|| panic!("{job}: unknown fence {name}"))
                    })
                    .collect();
                for &capability in &listed {
                    let name = capability.as_str();
                    let applied = files[0].contains(&format!(".{name}"))
                        || source.contains(&format!("LiveCapability::{capability:?}"));
                    assert!(fenced && applied, "{job}: {name} fence gone");
                    let twin = match name {
                        "automations" => Some("TWO_AUTOMATIONS"),
                        "announcements" => Some("TWO_ANNOUNCEMENTS"),
                        "lfg_pilot" => Some("TWO_LFG_PILOT_CHANNEL_ID"),
                        _ => None,
                    };
                    if let Some(twin) = twin {
                        assert!(
                            gates.iter().any(|g| g == twin),
                            "{job}: {name} fence needs {twin}"
                        );
                    }
                }
                for capability in LiveCapability::ALL {
                    let name = capability.as_str();
                    let applied = files[0].contains(&format!(".{name}"))
                        || files[0].contains(&format!("LiveCapability::{capability:?}"));
                    assert!(
                        !applied || listed.contains(&capability),
                        "{job}: {name} fence is missing from the matrix"
                    );
                }
                let any_live = listed.iter().any(|&c| live().permitted(c));
                assert_eq!(
                    row[3].starts_with("env decides"),
                    any_live,
                    "{job}: live clearance column disagrees with live capabilities"
                );
            }
        }
    }
}

#[test]
fn live_clearance_matches_the_doc() {
    let listed = |label: &str| ticks(DOC.lines().find(|l| l.starts_with(label)).expect(label));
    let name = |c: &LiveCapability| c.as_str().to_owned();
    let cleared: Vec<_> = LIVE_CLEARED_CAPABILITIES.iter().map(name).collect();
    let all = LiveCapability::ALL.iter();
    let refused: Vec<_> = all
        .filter(|c| !LIVE_CLEARED_CAPABILITIES.contains(c))
        .map(name)
        .collect();
    assert_eq!(listed("Live-cleared:"), cleared);
    assert_eq!(listed("Live-refused:"), refused);
}

/// Router gates with the first `on` of the five publish gates enabled.
fn gates(on: usize) -> RouterGates {
    RouterGates {
        configured_guild: Some(fixtures::LIVE_GUILD),
        scorecard: on > 0,
        automations: on > 1,
        announcements: on > 2,
        moderation: on > 3,
        voice: on > 4,
        voice_assistant: false,
        tickets: false,
        self_roles: false,
        onboarding_picker: false,
        session_picker: false,
    }
}

fn published(router: &InteractionRouter) -> BTreeSet<String> {
    let set = router.publish_set(&[]).expect("compiled registry");
    set.into_iter().map(|command| command.name).collect()
}

fn documented(cell: &str) -> BTreeSet<String> {
    ticks(cell)
        .iter()
        .map(|tick| tick.trim_start_matches('/').to_owned())
        .collect()
}

#[test]
fn every_built_in_command_is_listed_under_its_gate_and_fence() {
    let rows = table("Gate");
    let row = |key: &str| {
        rows.iter()
            .find(|r| r[0] == key)
            .unwrap_or_else(|| panic!("no {key} row"))
    };
    let mut seen = published(&InteractionRouter::new(gates(0)));
    assert_eq!(documented(&row("always")[3]), seen);
    let f = live().constrain_router(gates(5));
    let keys = [("scorecard", f.scorecard), ("automations", f.automations)];
    let keys = keys.into_iter().chain([("announcements", f.announcements)]);
    let keys = keys.chain([("moderation", f.moderation), ("voice", f.voice)]);
    for (index, (key, open)) in keys.enumerate() {
        let now = published(&InteractionRouter::new(gates(index + 1)));
        assert_eq!(documented(&row(key)[3]), &now - &seen, "{key} commands");
        seen = now;
        assert_eq!(
            row(key)[2],
            ["refused", "open"][usize::from(open)],
            "{key} fence"
        );
        for name in env_names(&row(key)[1]) {
            assert!(
                FORWARDED.contains(&format!("\"{name}\"")),
                "{key}: {name} unforwarded"
            );
        }
    }
    let every = RouterGates {
        voice_assistant: true,
        tickets: true,
        self_roles: true,
        onboarding_picker: true,
        session_picker: true,
        ..gates(5)
    };
    let all = published(&InteractionRouter::new(every));
    assert_eq!(seen, all, "a gate outside the table adds commands");
}

#[test]
fn live_pair_optional_commands_match_the_doc() {
    let application = live().application_id().expect("live fixture token");
    let fenced = || InteractionRouter::new(live().constrain_router(gates(5)));
    let mut router = fenced();
    router.enable_mod_preflight(application);
    router.enable_lfg_pilot(application, "326474832151838731");
    router.enable_home_stats(application);
    let extra = &published(&router) - &published(&fenced());
    let rows = table("Optional");
    let listed = |label: &str| documented(&rows.iter().find(|r| r[0] == label).expect(label)[2]);
    let expected = ["mod preflight", "home stats", "LFG pilot"]
        .into_iter()
        .flat_map(listed)
        .collect::<BTreeSet<_>>();
    assert_eq!(extra, expected, "live optional commands drifted");
    let known = OPTIONAL_SOURCES.concat();
    for row in &rows {
        for name in documented(&row[2]).into_iter().chain(env_names(&row[1])) {
            assert!(known.contains(&format!("\"{name}\"")), "{name} is not read");
        }
    }
}

/// Commands the live pair publishes with these container variables.
fn live_commands(vars: &HashMap<String, String>) -> BTreeSet<String> {
    let gates = RouterGates::from_slices(
        Some(fixtures::LIVE_GUILD),
        &FeatureGates::from_map(vars).expect("feature gates"),
        &ModerationGates::from_map(vars).expect("moderation gates"),
        SurfaceFlags {
            scorecard: vars
                .get("TWO_COMMUNITY_SCORECARD")
                .is_some_and(|v| v == "1"),
            ..SurfaceFlags::default()
        },
    );
    published(&InteractionRouter::new(live().constrain_router(gates)))
}

/// Setting the variable adds `/attendance` and nothing else; removing it, which is
/// the rollback, withdraws `/attendance` and nothing else.
#[test]
fn production_scorecard_gate_adds_only_attendance() {
    let (_, production) = WRANGLER
        .split_once("[env.production.vars]\n")
        .expect("production vars");
    let mut vars: HashMap<String, String> = production
        .lines()
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once(" = "))
        .filter(|(name, _)| FORWARDED.contains(&format!("\"{name}\"")))
        .map(|(name, value)| (name.to_owned(), value.trim_matches('"').to_owned()))
        .collect();
    let on = live_commands(&vars);
    assert_eq!(
        vars.remove("TWO_COMMUNITY_SCORECARD").as_deref(),
        Some("1"),
        "production sets and the Worker forwards the gate"
    );
    let off = live_commands(&vars);
    assert!(off.is_subset(&on));
    assert_eq!(&on - &off, BTreeSet::from(["attendance".to_owned()]));
}
