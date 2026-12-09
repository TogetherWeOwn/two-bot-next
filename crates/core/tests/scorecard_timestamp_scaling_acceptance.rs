//! Protected acceptance: timestamp garbage must not manufacture reply clocks,
//! and distinct actors must not turn either grouping into a nested scan.

use two_bot_core::community::{
    build_scorecard, FactRow, FirstHumanReply, Scorecard, ScorecardInputs, StreamCoverage,
    COMMUNITY_FACT_TYPES,
};

const START: &str = "2026-08-31T00:00:00.000Z";
const END: &str = "2026-09-07T00:00:00.000Z";

fn fact(id: i64, kind: &str, actor: &str, at: &str, metadata: Option<String>) -> FactRow {
    FactRow {
        id,
        guild_id: "acceptance-guild".into(),
        event_type: kind.into(),
        source_event_id: format!("event-{id}"),
        actor_id: Some(actor.into()),
        occurred_at: at.into(),
        source: "known".into(),
        classifier_version: "acceptance-v1".into(),
        classification: "eligible_human".into(),
        matched_rule: "fixture".into(),
        metadata,
        idempotency_key: format!("fact-{id}"),
    }
}

fn message(id: i64, actor: &str, at: &str) -> FactRow {
    fact(
        id,
        "message_created",
        actor,
        at,
        Some(r#"{"channelId":"welcome","channelClass":"welcome","contentLength":80}"#.into()),
    )
}

fn inputs(facts: Vec<FactRow>) -> ScorecardInputs {
    ScorecardInputs {
        guild_id: "acceptance-guild".into(),
        classifier_version: "acceptance-v1".into(),
        week_start: START.into(),
        week_end: END.into(),
        watermark: facts.iter().map(|f| f.id).max().unwrap_or(0),
        generated_at: "2026-09-07T06:15:00.000Z".into(),
        recommendations_enabled: true,
        correction_cycles: 0,
        facts,
        coverage: COMMUNITY_FACT_TYPES
            .iter()
            .map(|stream| StreamCoverage {
                stream: (*stream).into(),
                covered_from: START.into(),
                covered_through: END.into(),
            })
            .collect(),
        duplicate_source_ids: false,
        existing_revision_count: 0,
        existing_scorecard_json: None,
    }
}

fn clean_week() -> Vec<FactRow> {
    vec![
        fact(1, "member_joined", "a", "2026-09-01T10:00:00.000Z", None),
        message(2, "a", "2026-09-01T10:01:00.000Z"),
        message(3, "welcomer", "2026-09-01T10:10:00.000Z"),
        fact(4, "member_joined", "b", "2026-09-02T10:00:00.000Z", None),
        message(5, "b", "2026-09-02T10:02:00.000Z"),
        message(6, "welcomer", "2026-09-02T10:30:00.000Z"),
        fact(
            7,
            "member_joined",
            "breached",
            "2026-09-05T00:00:00.000Z",
            None,
        ),
        fact(
            8,
            "member_joined",
            "pending",
            "2026-09-06T12:00:00.000Z",
            None,
        ),
    ]
}

fn build(facts: Vec<FactRow>) -> Scorecard {
    build_scorecard(inputs(facts))
        .expect("valid configuration must build even when individual timestamps are bad")
        .scorecard
        .expect("fresh scorecard")
}

fn assert_honest_reply(scorecard: &Scorecard) {
    // Hand-derived: 10 and 30 minute replies, one 48h breach, one 12h wait.
    assert_eq!(
        scorecard.coverage_state, "complete",
        "do not null every valid sample"
    );
    assert_eq!(
        scorecard.first_human_reply,
        Some(FirstHumanReply {
            median_seconds: Some(1200.0),
            resolved_count: 2,
            eligible_join_count: 4,
            no_reply_within_24h_count: 1,
            pending_count: 1,
        }),
        "exclude only invalid clocks/messages; never substitute epoch, zero, or an infinite age"
    );
}

fn assert_invalid_timestamp_note(scorecard: &Scorecard) {
    assert!(
        scorecard
            .abuse_data_quality
            .iter()
            .any(|note| note.split(':').any(|part| part == "invalid_timestamp")),
        "dropped timestamp samples must be visible as an invalid_timestamp quality note: {:?}",
        scorecard.abuse_data_quality
    );
}

#[test]
fn malformed_join_clocks_are_not_resolved_breached_or_pending_samples() {
    let mut facts = clean_week();
    facts.extend([
        fact(
            9,
            "member_joined",
            "bad-resolved",
            "2026-09-03T10:00:xx.000Z",
            None,
        ),
        message(10, "bad-resolved", "2026-09-03T10:01:00.000Z"),
        message(11, "welcomer", "2026-09-03T10:10:00.000Z"),
        fact(
            12,
            "member_joined",
            "bad-unresolved",
            "2026-09-06T23:xx:00.000Z",
            None,
        ),
    ]);
    let card = build(facts);
    assert_honest_reply(&card);
    assert_invalid_timestamp_note(&card);
}

#[test]
fn invalid_reply_does_not_erase_a_real_pending_or_breach() {
    for (at, want_breaches, want_pending) in [
        ("2026-09-03T10:00:00.000Z", 1, 0),
        ("2026-09-06T10:00:00.000Z", 0, 1),
    ] {
        let day = &at[..10];
        let card = build(vec![
            fact(1, "member_joined", "joiner", at, None),
            message(2, "joiner", &format!("{day}T10:01:00.000Z")),
            message(3, "welcomer", &format!("{day}T10:02:xx.000Z")),
        ]);
        assert_eq!(
            card.first_human_reply,
            Some(FirstHumanReply {
                median_seconds: None,
                resolved_count: 0,
                eligible_join_count: 1,
                no_reply_within_24h_count: want_breaches,
                pending_count: want_pending,
            })
        );
        assert_invalid_timestamp_note(&card);
    }
}
