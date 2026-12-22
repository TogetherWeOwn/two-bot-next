use std::{
    collections::BTreeSet,
    future::pending,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

use serde_json::Value;
use two_bot_core::router::replies::ReplyOperation;

use super::*;

const FIXTURES: &str = include_str!("../../tests/fixtures/staging_slash_smoke.json");

fn config() -> SmokeConfig<'static> {
    SmokeConfig {
        application_id: Some(STAGING_BOT_APPLICATION_ID),
        guild_id: Some(TWO_STAGING_GUILD_ID),
        ..Default::default()
    }
}

#[derive(Default)]
struct RecordingTransports {
    operations: Mutex<Vec<ReplyOperation>>,
    interaction_ids: Mutex<Vec<u64>>,
    acknowledged: Mutex<BTreeSet<u64>>,
    fail: bool,
    hang: bool,
    fail_rank: bool,
    hang_rank: bool,
}

struct ScopedTransport<'a> {
    owner: &'a RecordingTransports,
    interaction_id: u64,
}

impl SmokeTransports for RecordingTransports {
    fn for_interaction(&self, interaction_id: u64) -> impl ReplyTransport + '_ {
        self.interaction_ids.lock().unwrap().push(interaction_id);
        ScopedTransport {
            owner: self,
            interaction_id,
        }
    }
}

impl ReplyTransport for ScopedTransport<'_> {
    type Error = std::io::Error;

    async fn execute(&self, operation: ReplyOperation) -> Result<Option<u64>, Self::Error> {
        let initial = matches!(
            operation,
            ReplyOperation::Respond(_) | ReplyOperation::Defer { .. }
        );
        self.owner.operations.lock().unwrap().push(operation);
        if initial
            && !self
                .owner
                .acknowledged
                .lock()
                .unwrap()
                .insert(self.interaction_id)
        {
            return Err(std::io::Error::other("fixture-already-acknowledged"));
        }
        if self.owner.hang || (self.owner.hang_rank && self.interaction_id == 1) {
            pending::<()>().await;
        }
        if self.owner.fail || (self.owner.fail_rank && self.interaction_id == 1) {
            return Err(std::io::Error::other("fixture-remote-error-sensitive"));
        }
        Ok(None)
    }
}

struct RecordingFixtures {
    data: Value,
    calls: Mutex<Vec<SmokeStep>>,
    dropped: AtomicUsize,
    down: bool,
    hang: bool,
    wrong_shape: bool,
    wrong_guild: bool,
    profile_override: Option<LevelProfile>,
}

impl RecordingFixtures {
    fn new(case: &str) -> Self {
        let all: Value = serde_json::from_str(FIXTURES).unwrap();
        Self {
            data: all[case].clone(),
            calls: Mutex::new(Vec::new()),
            dropped: AtomicUsize::new(0),
            down: false,
            hang: false,
            wrong_shape: false,
            wrong_guild: false,
            profile_override: None,
        }
    }

    fn profile(&self) -> LevelProfile {
        if let Some(profile) = &self.profile_override {
            return profile.clone();
        }
        LevelProfile {
            guild_id: if self.wrong_guild {
                LIVE_GUILD_ID
            } else {
                TWO_STAGING_GUILD_ID
            }
            .into(),
            member_id: "7".into(),
            xp: self.data["xp"].as_u64().unwrap(),
            level: self.data["level"].as_u64().unwrap(),
            message_xp: 0,
            voice_xp: 0,
            imported_xp: 0,
            rank: self.data["rank"].as_u64(),
            member_count: self.data["member_count"].as_u64().unwrap(),
            next_level_xp: two_bot_core::leveling::total_xp_for_level(
                self.data["level"].as_u64().unwrap() + 1,
            ),
        }
    }

    fn entries(&self) -> Vec<LeaderboardEntry> {
        self.data["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| LeaderboardEntry {
                member_id: row["member_id"].as_str().unwrap().into(),
                xp: row["xp"].as_u64().unwrap(),
                level: row["level"].as_u64().unwrap(),
                rank: row["rank"].as_u64().unwrap(),
            })
            .collect()
    }
}

struct DropProbe<'a>(&'a AtomicUsize);
impl Drop for DropProbe<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl SmokeFixtures for RecordingFixtures {
    async fn load(&self, step: SmokeStep) -> Result<FixtureObservation, FixtureDown> {
        self.calls.lock().unwrap().push(step);
        let _probe = DropProbe(&self.dropped);
        if self.hang {
            pending::<()>().await;
        }
        if self.down {
            return Err(FixtureDown);
        }
        if self.wrong_shape {
            return Ok(FixtureObservation::Health {
                healthy: true,
                ready: true,
            });
        }
        Ok(match step {
            SmokeStep::Rank => FixtureObservation::Rank {
                profile: self.profile(),
                display_name: self.data["name"].as_str().unwrap().into(),
            },
            SmokeStep::Leaderboard => FixtureObservation::Leaderboard(self.entries()),
            SmokeStep::Health => FixtureObservation::Health {
                healthy: self.data["healthy"].as_bool().unwrap(),
                ready: self.data["ready"].as_bool().unwrap(),
            },
            _ => panic!("unsupported command must not load a fixture"),
        })
    }
}

#[tokio::test]
async fn live_guild_and_bad_configuration_refuse_before_all_calls() {
    let padded_guild = format!("{TWO_STAGING_GUILD_ID} ");
    let leading_zero_guild = format!("0{TWO_STAGING_GUILD_ID}");
    let mut cases = vec![
        (SmokeConfig::default(), Refusal::MissingApplication),
        (
            SmokeConfig {
                application_id: Some(STAGING_BOT_APPLICATION_ID),
                ..Default::default()
            },
            Refusal::MissingGuild,
        ),
        (
            SmokeConfig {
                guild_id: Some(LIVE_GUILD_ID),
                ..config()
            },
            Refusal::LiveGuild,
        ),
        (
            SmokeConfig {
                application_id: Some("0"),
                ..config()
            },
            Refusal::WrongApplication,
        ),
        (
            SmokeConfig {
                application_id: Some("fixture-config-sensitive"),
                ..config()
            },
            Refusal::WrongApplication,
        ),
        (
            SmokeConfig {
                live_execution: true,
                ..config()
            },
            Refusal::LiveExecutionDisabled,
        ),
        (
            SmokeConfig {
                step_timeout: Duration::ZERO,
                ..config()
            },
            Refusal::InvalidTimeout,
        ),
        (
            SmokeConfig {
                step_timeout: Duration::from_secs(6),
                ..config()
            },
            Refusal::InvalidTimeout,
        ),
    ];
    for guild in [
        "",
        "0",
        padded_guild.as_str(),
        leading_zero_guild.as_str(),
        "999",
        "fixture-config-sensitive",
    ] {
        cases.push((
            SmokeConfig {
                guild_id: Some(guild),
                ..config()
            },
            Refusal::WrongGuild,
        ));
    }
    for (config, expected) in cases {
        let source = RecordingFixtures::new("populated");
        let transport = RecordingTransports::default();
        let report = run_offline(&config, &source, &transport).await;
        assert_eq!(report.refusal, Some(expected));
        assert_eq!(report.verdict, OfflineVerdict::Refused);
        assert!(report.commands.is_empty());
        assert!(source.calls.lock().unwrap().is_empty());
        assert!(transport.operations.lock().unwrap().is_empty());
        assert!(transport.interaction_ids.lock().unwrap().is_empty());
        assert!(!serde_json::to_string(&report)
            .unwrap()
            .contains("fixture-config-sensitive"));
    }
}
