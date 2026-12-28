//! Scripted staff-message acceptance only. The store below is a sequential
//! fixture, NOT proof of PostgreSQL transactions, durable claims or concurrency.
//! No HTTP client, gateway, live database, guild or token is used.

use std::collections::HashMap;

use two_bot_core::{
    count_recent_join_risks, JoinRiskEvidence, JoinRiskInput, JoinRiskObservation, JoinRiskPolicy,
    MentionPolicy, RecordedJoinRisk, StaffAlertMessage,
};

#[derive(Default)]
struct MockDiscord {
    attempts: Vec<StaffAlertMessage>,
    fail: bool,
}

impl MockDiscord {
    fn post(&mut self, message: StaffAlertMessage) -> Result<(), &'static str> {
        assert_eq!(message.mentions, MentionPolicy::None);
        self.attempts.push(message);
        if self.fail {
            Err("scripted send failure")
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct ClaimedRowsFixture {
    evidence: HashMap<String, JoinRiskEvidence>,
    rows: Vec<RecordedJoinRisk>,
}

impl ClaimedRowsFixture {
    fn claim(
        &mut self,
        observation: JoinRiskObservation,
        now_ms: i64,
    ) -> Option<StaffAlertMessage> {
        if self.evidence.contains_key(&observation.event_id) {
            return None;
        }
        let prior = count_recent_join_risks(
            &self.rows,
            &observation.guild_id,
            now_ms,
            observation.window_seconds(),
        );
        let evidence = observation.score(prior);
        self.rows.push(RecordedJoinRisk {
            guild_id: evidence.observation.guild_id.clone(),
            created_at_ms: now_ms,
        });
        let message = evidence.staff_message(true);
        self.evidence
            .insert(evidence.observation.event_id.clone(), evidence);
        message
    }
}

fn policy(bulk_until: Option<i64>) -> JoinRiskPolicy {
    JoinRiskPolicy::new("g".into(), 60.0, 5.0, bulk_until).unwrap()
}

fn join(member_id: &str, joined_ms: i64, age_ms: i64) -> JoinRiskInput {
    JoinRiskInput {
        guild_id: "g".into(),
        member_id: member_id.into(),
        member_is_bot: false,
        account_created_at_ms: joined_ms - age_ms,
        joined_at_ms: Some(joined_ms),
        source: "unknown".into(),
    }
}

#[test]
fn duplicate_after_scorer_recreation_never_repairs_failed_announcement() {
    let input = join("young", 1_000_000_000, 1000);
    let mut store = ClaimedRowsFixture::default();
    let mut discord = MockDiscord {
        fail: true,
        ..Default::default()
    };
    let message = store
        .claim(policy(None).prepare(&input, 0).unwrap(), 1_000_000_000)
        .unwrap();
    assert!(discord.post(message).is_err());
    assert!(store
        .claim(policy(None).prepare(&input, 1).unwrap(), 1_000_000_001)
        .is_none());
    assert_eq!(store.rows.len(), 1);
    assert_eq!(discord.attempts.len(), 1);
    let rejoin = join("young", 1_000_000_001, 1000);
    assert!(store
        .claim(policy(None).prepare(&rejoin, 0).unwrap(), 1_000_000_002)
        .is_some());
    assert_eq!(store.rows.len(), 2);
}

#[test]
fn ignored_members_never_reach_the_claim_or_alert_fixture() {
    let scorer = policy(None);
    let mut store = ClaimedRowsFixture::default();
    let mut bot = join("bot", 1000, 1);
    bot.member_is_bot = true;
    let mut other_guild = join("other", 1000, 1);
    other_guild.guild_id = "other".into();
    for input in [bot, other_guild] {
        if let Some(observation) = scorer.prepare(&input, 0) {
            store.claim(observation, 1000);
        }
    }
    assert!(store.rows.is_empty());
    assert!(store.evidence.is_empty());
}

#[test]
fn a_join_one_minute_old_needs_a_window_strictly_longer_than_a_minute() {
    let now = 1_790_780_400_000;
    let rows = [RecordedJoinRisk {
        guild_id: "g".into(),
        created_at_ms: now - 60_000,
    }];
    assert_eq!(count_recent_join_risks(&rows, "g", now, 60.0), 0);
    assert_eq!(
        count_recent_join_risks(&rows, "g", now, 60.0_f64.next_up()),
        1
    );
    assert_eq!(
        count_recent_join_risks(&rows, "g", now + 1, 60.0_f64.next_up()),
        0
    );
}
