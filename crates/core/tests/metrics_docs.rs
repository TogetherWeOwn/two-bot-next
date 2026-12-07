//! Conformance: every counter row in `docs/metrics.md` renders in the
//! `/metrics` exposition with its allowlisted labels, every exposition counter
//! has a doc row, and the job error-class gauge matches its complete fixed
//! label product. Counters added by hand (e.g. the dispatch-drops counter) drift
//! silently without this pin.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use two_bot_core::automod_preview_report::PreviewMetricLabels;
use two_bot_core::metrics::{
    Metrics, AUTOMOD_DECISION_OUTCOMES, CHECKPOINT_FAILURE_STAGES, COMMUNITY_FACTS_DRAIN_REASONS,
    CONTAINMENT_STORE_OPS, DB_ERROR_OPS, DISPATCH_LANES, DROP_POISON_GUARDS, EVENTS,
    EVENTSUB_DELIVERY_KINDS, EVENTSUB_POST_OUTCOMES, EVENTSUB_RECONCILE_ACTIONS,
    EVENTSUB_RECONCILE_ERROR_CLASSES, EVENTSUB_RECONCILE_OUTCOMES, EVENT_VOICE_TICK_OUTCOMES,
    FEED_FETCH_ERROR_CLASSES, FEED_FETCH_OUTCOMES, INTERNAL_ACTION_FAMILIES,
    INTERNAL_ACTION_OUTCOMES, JOBS, JOB_ERROR_CLASSES, JOB_OUTCOMES,
    MODERATION_ENFORCEMENT_OUTCOMES, MODERATION_VERBS, PREFIX_TRIGGER_REFUSED_REASONS,
    PRESENCE_CAPTURE_OUTCOMES, REST_ROUTES, RESULTS, SEND_ADMISSION_BLOCKED_ROUTE_CLASSES,
    SEND_ADMISSION_OUTCOMES, TICKET_LIFECYCLE_EVENTS, TICKET_LIFECYCLE_OUTCOMES,
    VOICE_DEAD_ACTIONS, VOICE_JOIN_OCCUPANCY_BUCKETS, VOICE_JOIN_REFUSAL_REASONS,
    VOICE_NAME_OUTCOMES, VOICE_OPERATIONS, VOICE_OUTCOMES, VOICE_RECONCILE_ACTIONS,
    VOICE_VOTE_KICK_OUTCOMES,
};

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Fixed `reason` values for the raid/join-risk drop counters. Mirrors the
/// private `JOIN_QUEUE_DROP_REASONS` table in `crates/core/src/metrics.rs`
/// (`queue_full`, `queue_closed`); hardcoded because the production table is
/// private and this conformance pin must fail closed on any drift.
const JOIN_QUEUE_DROP_REASON_VALUES: &[&str] = &["queue_full", "queue_closed"];

const PREVIEW_METRIC: &str = "two_bot_automod_previews_total";
const PREVIEW_RESULTS: &[&str] = &[
    "matched",
    "no_match",
    "exempt",
    "partial",
    "rate_limited",
    "not_evaluated",
    "unavailable",
];
const PREVIEW_FILTERS: &[&str] = &[
    "bad_words",
    "repeated_message",
    "mention_spam",
    "invite_link",
    "external_link",
    "attachment_type",
    "none",
];
const PREVIEW_MODES: &[&str] = &["dry_run", "enforce", "not_evaluated"];

#[test]
fn automod_preview_metrics_accept_only_valid_tuples() {
    fn samples(text: &str) -> BTreeSet<&str> {
        text.lines()
            .filter(|line| line.starts_with(PREVIEW_METRIC))
            .collect()
    }

    let metrics = Metrics::default();
    let mut expected = BTreeMap::new();
    let first = PreviewMetricLabels {
        result: "matched",
        filter: "bad_words",
        mode: "dry_run",
    };
    for &result in PREVIEW_RESULTS {
        for &filter in PREVIEW_FILTERS {
            for &mode in PREVIEW_MODES {
                let labels = PreviewMetricLabels {
                    result,
                    filter,
                    mode,
                };
                metrics.automod_preview(labels);
                let valid = match result {
                    "matched" => filter != "none" && mode != "not_evaluated",
                    "not_evaluated" => filter == "none" && mode == "not_evaluated",
                    "unavailable" => filter == "none",
                    _ => filter == "none" && mode != "not_evaluated",
                };
                if valid {
                    let key = format!(
                        r#"{PREVIEW_METRIC}{{result="{result}",filter="{filter}",mode="{mode}"}}"#
                    );
                    expected.insert(key, if labels == first { 2 } else { 1 });
                }
            }
        }
    }

    let forged = "sample\"} 999\nforged_series";
    for labels in [
        PreviewMetricLabels {
            result: forged,
            ..first
        },
        PreviewMetricLabels {
            filter: forged,
            ..first
        },
        PreviewMetricLabels {
            mode: forged,
            ..first
        },
    ] {
        metrics.automod_preview(labels);
    }
    metrics.automod_preview(first);
    let text = metrics.render(None);
    assert!(!text.contains("forged_series"));
    let baseline = Metrics::default().render(None);
    let (zero, actual) = (samples(&baseline), samples(&text));
    assert_eq!((zero.len(), actual.len()), (24, 24));
    for (key, count) in expected {
        assert!(zero.contains(format!("{key} 0").as_str()), "{key}");
        assert!(actual.contains(format!("{key} {count}").as_str()), "{key}");
    }
}

/// One `| Metric | Meaning |` row whose name ends in `_total`.
#[derive(Debug, PartialEq, Eq)]
struct DocCounter {
    name: String,
    labels: Vec<String>,
}

fn parse_doc_counters(doc: &str) -> Vec<DocCounter> {
    let mut rows = Vec::new();
    for line in doc.lines() {
        let line = line.trim();
        if !line.starts_with('|') || !line.contains("`two_bot") || !line.contains("_total") {
            continue;
        }
        let cells: Vec<&str> = line.split('|').collect();
        if cells.len() < 2 {
            continue;
        }
        let raw = cells[1].trim().trim_matches('`').trim().to_owned();
        if raw.is_empty() || raw == "Metric" {
            continue;
        }
        let (name, labels) = match raw.find('{') {
            Some(open) => {
                let close = raw.find('}').unwrap_or(raw.len());
                let labels = raw[open + 1..close]
                    .split(',')
                    .map(|label| label.trim().to_owned())
                    .filter(|label| !label.is_empty())
                    .collect();
                (raw[..open].to_owned(), labels)
            }
            None => (raw, Vec::new()),
        };
        if name.ends_with("_total") {
            rows.push(DocCounter { name, labels });
        }
    }
    rows
}

#[derive(Debug, Default)]
struct ExpoFamily {
    kind: String,
    label_keys: Vec<String>,
    values: BTreeMap<String, BTreeSet<String>>,
}

fn parse_exposition(exposition: &str) -> BTreeMap<String, ExpoFamily> {
    let mut families: BTreeMap<String, ExpoFamily> = BTreeMap::new();
    for line in exposition.lines() {
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let mut parts = rest.split_whitespace();
            if let (Some(name), Some(kind)) = (parts.next(), parts.next()) {
                families.entry(name.to_owned()).or_default().kind = kind.to_owned();
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, labels) = match line.find('{') {
            Some(open) => {
                let close = line.find('}').unwrap_or(line.len());
                (&line[..open], &line[open + 1..close])
            }
            None => (line.split_whitespace().next().unwrap_or(""), ""),
        };
        // Histogram rendering adds `_bucket`/`_sum`/`_count` siblings; only the
        // exact family name belongs to the family.
        let Some(family) = families.get_mut(name) else {
            continue;
        };
        if labels.is_empty() {
            continue;
        }
        let mut keys = Vec::new();
        for pair in labels.split(',') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            keys.push(key.to_owned());
            family
                .values
                .entry(key.to_owned())
                .or_default()
                .insert(value.trim_matches('"').to_owned());
        }
        if family.label_keys.is_empty() {
            family.label_keys = keys;
        }
    }
    families
}

/// Expected label keys per counter, from the compile-time allowlists.
fn allowlisted_labels(name: &str) -> Vec<&'static str> {
    match name {
        "two_bot_gateway_events_total" => vec!["event"],
        "two_bot_rest_requests_total" => vec!["route", "result"],
        "two_bot_job_runs_total" => vec!["job", "outcome"],
        "two_bot_voice_operations_total" => vec!["op", "outcome"],
        "two_bot_voice_reconcile_actions_total" => vec!["action"],
        "two_bot_voice_dead_letters_total" => vec!["action"],
        "two_bot_voice_join_occupancy_total" => vec!["occupancy"],
        "two_bot_db_errors_total" => vec!["op"],
        "two_bot_containment_store_errors_total" => vec!["op"],
        "two_bot_send_admissions_total" => vec!["outcome"],
        "two_bot_send_admission_blocked_total" => vec!["route_class"],
        "two_bot_gateway_prefix_trigger_refused_total" => vec!["reason"],
        "two_bot_voice_join_refused_total" => vec!["reason"],
        "two_bot_dispatch_drops_total" => vec!["lane"],
        "two_bot_interaction_outcomes_total" => vec!["kind", "command", "outcome"],
        "two_bot_raid_dropped_joins_total" => vec!["reason"],
        "two_bot_join_risk_dropped_joins_total" => vec!["reason"],
        "two_bot_voice_vote_kick_total" => vec!["outcome"],
        "two_bot_event_voice_tick_total" => vec!["outcome"],
        "two_bot_voice_names_total" => vec!["outcome"],
        "two_bot_internal_actions_total" => vec!["family", "outcome"],
        "two_bot_moderation_enforcements_total" => vec!["verb", "outcome"],
        "two_bot_community_facts_drain_failures_total" => vec!["reason"],
        "two_bot_gateway_checkpoint_failures_total" => vec!["stage"],
        "two_bot_drop_poison_total" => vec!["guard"],
        "two_bot_presence_capture_total" => vec!["outcome"],
        "two_bot_channel_activity_dropped_rows_total" => vec!["reason"],
        "two_bot_automod_decisions_total" => vec!["outcome"],
        PREVIEW_METRIC => vec!["result", "filter", "mode"],
        "two_bot_eventsub_classified_total" => vec!["kind"],
        "two_bot_eventsub_posts_total" => vec!["outcome"],
        "two_bot_eventsub_reconcile_passes_total" => vec!["outcome"],
        "two_bot_eventsub_reconcile_actions_total" => vec!["action"],
        "two_bot_eventsub_reconcile_errors_total" => vec!["error_class"],
        "two_bot_feed_fetches_total" => vec!["outcome"],
        "two_bot_feed_fetch_errors_total" => vec!["error_class"],
        "two_bot_ticket_lifecycle_total" => vec!["event", "outcome"],
        _ => Vec::new(),
    }
}

/// Every allowlisted value must render (exposition emits all series at zero).
fn expected_values(name: &str) -> Vec<(&'static str, Vec<&'static str>)> {
    match name {
        "two_bot_gateway_events_total" => vec![("event", EVENTS.to_vec())],
        "two_bot_rest_requests_total" => {
            vec![
                ("route", REST_ROUTES.to_vec()),
                ("result", RESULTS.to_vec()),
            ]
        }
        "two_bot_job_runs_total" => {
            vec![("job", JOBS.to_vec()), ("outcome", JOB_OUTCOMES.to_vec())]
        }
        "two_bot_voice_operations_total" => vec![
            ("op", VOICE_OPERATIONS.to_vec()),
            ("outcome", VOICE_OUTCOMES.to_vec()),
        ],
        "two_bot_voice_reconcile_actions_total" => {
            vec![("action", VOICE_RECONCILE_ACTIONS.to_vec())]
        }
        "two_bot_voice_dead_letters_total" => {
            vec![("action", VOICE_DEAD_ACTIONS.to_vec())]
        }
        "two_bot_voice_join_occupancy_total" => {
            vec![("occupancy", VOICE_JOIN_OCCUPANCY_BUCKETS.to_vec())]
        }
        "two_bot_db_errors_total" => vec![("op", DB_ERROR_OPS.to_vec())],
        "two_bot_containment_store_errors_total" => vec![("op", CONTAINMENT_STORE_OPS.to_vec())],
        "two_bot_send_admissions_total" => {
            vec![("outcome", SEND_ADMISSION_OUTCOMES.to_vec())]
        }
        "two_bot_send_admission_blocked_total" => {
            vec![("route_class", SEND_ADMISSION_BLOCKED_ROUTE_CLASSES.to_vec())]
        }
        "two_bot_gateway_prefix_trigger_refused_total" => {
            vec![("reason", PREFIX_TRIGGER_REFUSED_REASONS.to_vec())]
        }
        "two_bot_dispatch_drops_total" => vec![("lane", DISPATCH_LANES.to_vec())],
        "two_bot_interaction_outcomes_total" => vec![
            ("kind", vec!["slash", "component"]),
            ("command", vec!["other"]),
            ("outcome", vec!["handled", "errored", "missed_3s_deadline"]),
        ],
        "two_bot_raid_dropped_joins_total" => {
            vec![("reason", JOIN_QUEUE_DROP_REASON_VALUES.to_vec())]
        }
        "two_bot_join_risk_dropped_joins_total" => {
            vec![("reason", JOIN_QUEUE_DROP_REASON_VALUES.to_vec())]
        }
        "two_bot_voice_vote_kick_total" => {
            vec![("outcome", VOICE_VOTE_KICK_OUTCOMES.to_vec())]
        }
        "two_bot_event_voice_tick_total" => {
            vec![("outcome", EVENT_VOICE_TICK_OUTCOMES.to_vec())]
        }
        "two_bot_voice_names_total" => vec![("outcome", VOICE_NAME_OUTCOMES.to_vec())],
        "two_bot_voice_join_refused_total" => {
            vec![("reason", VOICE_JOIN_REFUSAL_REASONS.to_vec())]
        }
        "two_bot_internal_actions_total" => vec![
            ("family", INTERNAL_ACTION_FAMILIES.to_vec()),
            ("outcome", INTERNAL_ACTION_OUTCOMES.to_vec()),
        ],
        "two_bot_moderation_enforcements_total" => vec![
            ("verb", MODERATION_VERBS.to_vec()),
            ("outcome", MODERATION_ENFORCEMENT_OUTCOMES.to_vec()),
        ],
        "two_bot_community_facts_drain_failures_total" => {
            vec![("reason", COMMUNITY_FACTS_DRAIN_REASONS.to_vec())]
        }
        "two_bot_gateway_checkpoint_failures_total" => {
            vec![("stage", CHECKPOINT_FAILURE_STAGES.to_vec())]
        }
        "two_bot_drop_poison_total" => {
            vec![("guard", DROP_POISON_GUARDS.to_vec())]
        }
        "two_bot_presence_capture_total" => {
            vec![("outcome", PRESENCE_CAPTURE_OUTCOMES.to_vec())]
        }
        "two_bot_channel_activity_dropped_rows_total" => {
            vec![("reason", vec!["queue_full", "queue_closed", "write_failed"])]
        }
        "two_bot_automod_decisions_total" => {
            vec![("outcome", AUTOMOD_DECISION_OUTCOMES.to_vec())]
        }
        PREVIEW_METRIC => vec![
            ("result", PREVIEW_RESULTS.to_vec()),
            ("filter", PREVIEW_FILTERS.to_vec()),
            ("mode", PREVIEW_MODES.to_vec()),
        ],
        "two_bot_eventsub_classified_total" => {
            vec![("kind", EVENTSUB_DELIVERY_KINDS.to_vec())]
        }
        "two_bot_eventsub_posts_total" => {
            vec![("outcome", EVENTSUB_POST_OUTCOMES.to_vec())]
        }
        "two_bot_eventsub_reconcile_passes_total" => {
            vec![("outcome", EVENTSUB_RECONCILE_OUTCOMES.to_vec())]
        }
        "two_bot_eventsub_reconcile_actions_total" => {
            vec![("action", EVENTSUB_RECONCILE_ACTIONS.to_vec())]
        }
        "two_bot_eventsub_reconcile_errors_total" => {
            vec![("error_class", EVENTSUB_RECONCILE_ERROR_CLASSES.to_vec())]
        }
        "two_bot_feed_fetches_total" => {
            vec![("outcome", FEED_FETCH_OUTCOMES.to_vec())]
        }
        "two_bot_feed_fetch_errors_total" => {
            vec![("error_class", FEED_FETCH_ERROR_CLASSES.to_vec())]
        }
        "two_bot_ticket_lifecycle_total" => vec![
            ("event", TICKET_LIFECYCLE_EVENTS.to_vec()),
            ("outcome", TICKET_LIFECYCLE_OUTCOMES.to_vec()),
        ],
        _ => Vec::new(),
    }
}

/// Every counter this test knows. A new exposition counter must join this
/// list (with its labels and values below) as well as the docs, so neither
/// side can grow without the pin noticing.
const KNOWN_COUNTERS: &[&str] = &[
    "two_bot_gateway_events_total",
    "two_bot_gateway_reconnects_total",
    "two_bot_gateway_resumes_total",
    "two_bot_gateway_disconnects_total",
    "two_bot_gateway_missed_events_total",
    "two_bot_gateway_rsvp_refused_total",
    "two_bot_onboarding_start_opens_total",
    "two_bot_onboarding_start_completions_total",
    "two_bot_rest_requests_total",
    "two_bot_rest_guard_invalid_requests_total",
    "two_bot_rest_guard_rejected_requests_total",
    "two_bot_rest_guard_breaker_opens_total",
    "two_bot_rest_guard_breaker_closes_total",
    "two_bot_rest_guard_global_pauses_total",
    "two_bot_job_runs_total",
    "two_bot_voice_operations_total",
    "two_bot_voice_reconcile_actions_total",
    "two_bot_voice_dead_letters_total",
    "two_bot_voice_join_occupancy_total",
    "two_bot_voice_vote_kick_total",
    "two_bot_event_voice_tick_total",
    "two_bot_voice_names_total",
    "two_bot_voice_orphans_total",
    "two_bot_voice_joins_received_total",
    "two_bot_voice_join_refused_total",
    "two_bot_voice_global_backoff_capped_total",
    "two_bot_voice_dispatch_timeouts_total",
    "two_bot_voice_watchdog_stucks_total",
    "two_bot_voice_halt_recoveries_total",
    "two_bot_voice_actor_inbox_turns_total",
    "two_bot_voice_actor_dispatch_turns_total",
    "two_bot_voice_inbox_overflow_dropped_total",
    "two_bot_voice_queue_overflow_dropped_total",
    "two_bot_voice_live_self_heal_total",
    "two_bot_db_errors_total",
    "two_bot_containment_store_errors_total",
    "two_bot_send_admissions_total",
    "two_bot_send_admission_blocked_total",
    "two_bot_gateway_prefix_trigger_refused_total",
    "two_bot_dispatch_drops_total",
    "two_bot_interaction_outcomes_total",
    "two_bot_raid_dropped_joins_total",
    "two_bot_join_risk_dropped_joins_total",
    "two_bot_internal_actions_total",
    "two_bot_moderation_enforcements_total",
    "two_bot_community_facts_drain_failures_total",
    "two_bot_game_price_lookups_total",
    "two_bot_game_price_cache_hits_total",
    "two_bot_game_price_link_renders_total",
    "two_bot_gateway_checkpoint_failures_total",
    "two_bot_drop_poison_total",
    "two_bot_presence_capture_total",
    "two_bot_channel_activity_dropped_rows_total",
    "two_bot_automod_decisions_total",
    PREVIEW_METRIC,
    "two_bot_eventsub_received_total",
    "two_bot_eventsub_classified_total",
    "two_bot_eventsub_posts_total",
    "two_bot_eventsub_reconcile_passes_total",
    "two_bot_eventsub_reconcile_actions_total",
    "two_bot_eventsub_reconcile_errors_total",
    "two_bot_feed_fetches_total",
    "two_bot_feed_fetch_errors_total",
    "two_bot_retention_replay_needed_total",
    "two_bot_gateway_drain_skips_total",
    "two_bot_ticket_lifecycle_total",
    "two_bot_ticket_component_drops_total",
];

fn check_docs_against_exposition(doc: &str, exposition: &str) -> Result<(), String> {
    let doc_counters = parse_doc_counters(doc);
    let families = parse_exposition(exposition);
    let expo_counters: BTreeMap<String, &ExpoFamily> = families
        .iter()
        .filter(|(_, family)| family.kind == "counter")
        .map(|(name, family)| (name.clone(), family))
        .collect();

    for row in &doc_counters {
        let name = row.name.as_str();
        if !KNOWN_COUNTERS.contains(&name) {
            return Err(format!(
                "docs/metrics.md counter {name} is unknown to the conformance pin; extend KNOWN_COUNTERS"
            ));
        }
        let Some(family) = expo_counters.get(name) else {
            return Err(format!(
                "docs/metrics.md counter {name} has no counter family in the exposition"
            ));
        };
        let expected: Vec<String> = allowlisted_labels(name)
            .iter()
            .map(|s| s.to_string())
            .collect();
        if row.labels != expected {
            let doc_labels = row.labels.join(",");
            let want = expected.join(",");
            return Err(format!(
                "docs/metrics.md counter {name} documents labels {doc_labels} but the allowlist is {want}"
            ));
        }
        if family.label_keys != expected {
            let rendered = family.label_keys.join(",");
            let want = expected.join(",");
            return Err(format!(
                "exposition counter {name} renders labels {rendered} but the allowlist is {want}"
            ));
        }
    }
    for name in expo_counters.keys() {
        if !doc_counters
            .iter()
            .any(|row| row.name.as_str() == name.as_str())
        {
            return Err(format!(
                "exposition counter {name} has no row in docs/metrics.md"
            ));
        }
        if !KNOWN_COUNTERS.contains(&name.as_str()) {
            return Err(format!(
                "exposition counter {name} is unknown to the conformance pin; extend KNOWN_COUNTERS"
            ));
        }
    }

    for row in &doc_counters {
        let family = expo_counters[row.name.as_str()];
        for (key, allowed) in expected_values(&row.name) {
            let rendered = family.values.get(key).cloned().unwrap_or_default();
            for value in allowed {
                if !rendered.contains(value) {
                    let name = row.name.as_str();
                    return Err(format!(
                        "exposition counter {name} renders no series for allowlisted {key}=\"{value}\""
                    ));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn committed_metrics_docs_match_exposition() {
    let doc = std::fs::read_to_string(repository_root().join("docs/metrics.md")).unwrap();
    let exposition = Metrics::default().render(None);
    check_docs_against_exposition(&doc, &exposition).unwrap();
}

#[test]
fn job_error_class_docs_match_the_complete_fixed_gauge() {
    let doc = std::fs::read_to_string(repository_root().join("docs/metrics.md")).unwrap();
    let row = doc
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("| `two_bot_job_last_error_class"))
        .expect("job error-class metric doc row");
    assert_eq!(
        row.split('|').nth(1).unwrap().trim(),
        "`two_bot_job_last_error_class{job,class}`"
    );
    for class in JOB_ERROR_CLASSES {
        assert!(
            doc.contains(&format!("`{}`", class.as_str())),
            "missing documented class {}",
            class.as_str()
        );
    }

    let exposition = Metrics::default().render(None);
    assert!(exposition.contains("# TYPE two_bot_job_last_error_class gauge\n"));
    let mut rendered = BTreeSet::new();
    for line in exposition.lines() {
        let Some(sample) = line.strip_prefix("two_bot_job_last_error_class{") else {
            continue;
        };
        let (raw_labels, value) = sample.split_once('}').expect("job error-class labels");
        let labels: Vec<&str> = raw_labels.split(',').collect();
        let keys: Vec<&str> = labels
            .iter()
            .map(|label| label.split_once('=').expect("label value").0)
            .collect();
        assert_eq!(keys, vec!["job", "class"]);
        let job = labels[0].split_once('=').unwrap().1.trim_matches('"');
        let class = labels[1].split_once('=').unwrap().1.trim_matches('"');
        assert!(JOBS.contains(&job), "unbounded job label {job}");
        assert!(
            JOB_ERROR_CLASSES
                .iter()
                .any(|allowed| allowed.as_str() == class),
            "unbounded error-class label {class}"
        );
        assert_eq!(
            value.trim(),
            "0",
            "new registry should render zeroed classes"
        );
        assert!(
            rendered.insert((job.to_owned(), class.to_owned())),
            "duplicate series {job}/{class}"
        );
    }

    let expected: BTreeSet<(String, String)> = JOBS
        .iter()
        .flat_map(|job| {
            JOB_ERROR_CLASSES
                .iter()
                .map(move |class| ((*job).to_owned(), class.as_str().to_owned()))
        })
        .collect();
    assert_eq!(
        rendered, expected,
        "gauge must render exactly JOBS × ErrorClass"
    );
}

#[test]
fn rest_guard_fixture_and_all_doc_rows_match_live_renderer() {
    let doc = std::fs::read_to_string(repository_root().join("docs/metrics.md")).unwrap();
    let exposition = Metrics::default().render_with_rest_guard(
        None,
        two_bot_core::metrics::RestGuardSnapshot {
            invalid_requests_in_window: 3,
            invalid_requests_total: 12,
            rejected_requests_total: 4,
            breaker_opens_total: 2,
            breaker_closes_total: 1,
            global_pauses_total: 3,
            breaker_open: true,
            token_invalid: true,
            global_pause_remaining: std::time::Duration::from_millis(1250),
            pending_global_responses: 2,
        },
    );
    let guard_text = exposition
        .lines()
        .filter(|line| line.contains("two_bot_rest_guard_"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_eq!(guard_text, include_str!("fixtures/rest_guard_metrics.prom"));
    let families = parse_exposition(&guard_text);
    assert_eq!(families.len(), 11);
    let doc_names: BTreeSet<&str> = doc
        .lines()
        .filter(|line| line.starts_with("| `two_bot_rest_guard_"))
        .map(|line| line.split('`').nth(1).unwrap())
        .collect();
    assert_eq!(doc_names, families.keys().map(String::as_str).collect());
    for (name, family) in families {
        assert!(family.label_keys.is_empty(), "no guard labels: {name}");
        assert_eq!(
            family.kind,
            if name.ends_with("_total") {
                "counter"
            } else {
                "gauge"
            }
        );
    }
    check_docs_against_exposition(&doc, &exposition).unwrap();
}

#[test]
fn dispatch_drops_seed_case_renders_all_lanes() {
    let exposition = Metrics::default().render(None);
    for lane in DISPATCH_LANES {
        assert!(
            exposition.contains(&format!(
                "two_bot_dispatch_drops_total{{lane=\"{lane}\"}} 0\n"
            )),
            "missing lane {lane}"
        );
    }
    let doc = std::fs::read_to_string(repository_root().join("docs/metrics.md")).unwrap();
    let rows = parse_doc_counters(&doc);
    let row = rows
        .iter()
        .find(|row| row.name == "two_bot_dispatch_drops_total")
        .expect("dispatch-drops doc row");
    assert_eq!(row.labels, vec!["lane".to_owned()]);
}

#[test]
fn rejects_deliberate_drift_by_name() {
    let doc = std::fs::read_to_string(repository_root().join("docs/metrics.md")).unwrap();
    let exposition = Metrics::default().render(None);

    // Missing row: the #699 seed counter vanishes from the docs.
    let dropped: String = doc
        .lines()
        .filter(|line| !line.contains("two_bot_dispatch_drops_total{lane}"))
        .collect::<Vec<_>>()
        .join("\n");
    let error = check_docs_against_exposition(&dropped, &exposition).unwrap_err();
    assert!(
        error.contains("two_bot_dispatch_drops_total"),
        "unexpected error: {error}"
    );

    // Wrong labels: the doc row claims a label the allowlist never had.
    let relabeled = doc.replace(
        "two_bot_dispatch_drops_total{lane}",
        "two_bot_dispatch_drops_total{queue}",
    );
    let error = check_docs_against_exposition(&relabeled, &exposition).unwrap_err();
    assert!(
        error.contains("two_bot_dispatch_drops_total"),
        "unexpected error: {error}"
    );

    // Extra row: a documented counter the exposition never renders.
    let extended = format!("{doc}\n| `two_bot_fictional_total` | Never rendered |\n");
    let error = check_docs_against_exposition(&extended, &exposition).unwrap_err();
    assert!(
        error.contains("two_bot_fictional_total"),
        "unexpected error: {error}"
    );

    // Extra exposition family: a rendered counter with no doc row.
    let extended_expo = format!(
        "{exposition}# HELP two_bot_fictional_total Process-local health metric.\n# TYPE two_bot_fictional_total counter\ntwo_bot_fictional_total 0\n"
    );
    let error = check_docs_against_exposition(&doc, &extended_expo).unwrap_err();
    assert!(
        error.contains("two_bot_fictional_total"),
        "unexpected error: {error}"
    );

    // Sanity: the unmodified pair passes.
    check_docs_against_exposition(&doc, &exposition).unwrap();
}
