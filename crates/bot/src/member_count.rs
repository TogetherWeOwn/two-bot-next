//! Counts who would be a Member under the provisional voice rule. Counts only: no role
//! changes, no messages, nothing stored. The result is in memory and on the bearer-gated
//! `/ops/summary`. Off unless `TWO_MEMBER_COUNT=1`, and then for the home guild only.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use sqlx::PgPool;
use twilight_model::id::Id;
use two_bot_core::member_evidence::{
    compare_thresholds, may_show, pair_sessions, shared_days, ThresholdCounts, Unpaired,
    REQUIRED_DAYS, RULE_MINUTES,
};
use two_bot_core::{Config, RankKey};
use two_bot_cutover::{member_evidence as store, LIVE_GUILD_ID};
use two_bot_discord::{channel_access::guild_permissions, rsvp::ClassifierProvider, SharedCache};

use crate::jobs::{self, ErrorClass, Job};
use crate::voice_receipts::{self, CaptureReport};

pub const NAME: &str = "member_count";
const ENABLE: &str = "TWO_MEMBER_COUNT";
const CADENCE: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(45);
/// The rank job reads roles every 10 minutes. After three misses nobody's role is known.
const RANKS_FRESH_MS: i64 = 30 * 60_000;

static LATEST: RwLock<Option<Report>> = RwLock::new(None);

/// The last result. `None` while the count is off.
pub fn latest() -> Option<Report> {
    LATEST.read().expect("member count").clone()
}

fn publish(report: Report) {
    *LATEST.write().expect("member count") = Some(report);
}

fn allowed(guild: &str, switch: Option<&str>) -> bool {
    guild == LIVE_GUILD_ID && switch == Some("1")
}

pub fn enabled(guild: &str) -> bool {
    allowed(guild, std::env::var(ENABLE).ok().as_deref())
}

pub fn register(config: &Config, cache: Arc<SharedCache>) -> Option<Job> {
    let (_, url, guild) = crate::gateway_prerequisites(config).ok()?;
    if !enabled(&guild.to_string()) {
        return None;
    }
    let pool = crate::retention_jobs::pool_from_url(url).ok()?;
    publish(Report::without_result(Status::Waiting));
    Some(count_job(pool, guild, cache))
}

fn count_job(pool: PgPool, guild: u64, cache: Arc<SharedCache>) -> Job {
    Job {
        name: NAME,
        cadence: CADENCE,
        cadence_source: None,
        startup_jitter: jobs::startup_jitter(CADENCE, rand::random()),
        timeout: TIMEOUT,
        action: Arc::new(move || {
            let (pool, cache) = (pool.clone(), Arc::clone(&cache));
            Box::pin(async move {
                // A failed or cancelled pass must not leave an old result standing.
                publish(Report::without_result(Status::Waiting));
                let id = guild.to_string();
                let config = crate::community_classifier::LiveClassifier.config_for_guild(&id);
                let excluded = [
                    config.automation_actor_ids,
                    config.raid_actor_ids,
                    config.staging_actor_ids,
                    config.test_actor_ids,
                ];
                let excluded = excluded.iter().flatten();
                let excluded = excluded.filter_map(|id| id.parse().ok()).collect();
                let role = std::env::var(crate::website_jobs::HOME_RANK_ROLE_IDS).ok();
                let discord = Discord::read(&cache, guild, member_role(role.as_deref()));
                publish(
                    count(&pool, guild, &excluded, discord, voice_receipts::of(&id))
                        .await
                        .map_err(|_| ErrorClass::Database)?,
                );
                Ok(())
            })
        }),
    }
}

fn member_role(configured: Option<&str>) -> Option<u64> {
    let ladder = crate::website_jobs::configured_home_rank_roles(configured?)?;
    let member = ladder.iter().find(|rung| rung.key == RankKey::Member)?;
    member.role_id.parse().ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ready,
    /// The first pass has not finished, or the last one failed.
    Waiting,
    /// Voice analytics are off, or the guild's data is queued for removal.
    Withheld,
    /// The AFK room is not known yet, and time in it must not count.
    AfkUnverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Afk {
    Excluded,
    None,
    Unverified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    Ok,
    Missing,
    /// Discord lets only its owner, an integration, give it.
    Managed,
    NotConfigured,
    Unverified,
}

/// What the bot's live view of the guild says about the AFK room and the Member role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Discord {
    afk: Afk,
    afk_room: Option<u64>,
    readiness: Readiness,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Readiness {
    pub member_role: MemberRole,
    /// `null` when the live guild or the role is not known.
    pub bot_above_member: Option<bool>,
    /// Manage Roles or Administrator from the bot's roles.
    pub manage_roles: Option<bool>,
}

impl Discord {
    fn read(cache: &SharedCache, guild: u64, member_role: Option<u64>) -> Self {
        cache
            .with_guild_snapshot(guild, |cache| {
                let guild_id = Id::new(guild);
                let afk_room = cache.guild(guild_id)?.afk_channel_id().map(Id::get);
                let mut read = Self {
                    afk: if afk_room.is_some() {
                        Afk::Excluded
                    } else {
                        Afk::None
                    },
                    afk_room,
                    ..Self::unverified(member_role)
                };
                let ids: Vec<_> = cache.guild_roles(guild_id)?.iter().copied().collect();
                let roles: Option<Vec<_>> = ids
                    .into_iter()
                    .map(|id| Some(cache.role(id)?.resource().clone()))
                    .collect();
                let Some(roles) = roles else {
                    return Some(read);
                };
                let member = member_role.map(|id| roles.iter().find(|role| role.id.get() == id));
                read.readiness.member_role = match member {
                    None => MemberRole::NotConfigured,
                    Some(None) => MemberRole::Missing,
                    Some(Some(role)) if role.managed => MemberRole::Managed,
                    Some(Some(_)) => MemberRole::Ok,
                };
                let held = cache
                    .current_user()
                    .and_then(|bot| Some(cache.member(guild_id, bot.id)?.roles().to_vec()));
                if let Some(held) = held {
                    use twilight_model::guild::Permissions;
                    let highest = roles
                        .iter()
                        .filter(|role| role.id == guild_id.cast() || held.contains(&role.id))
                        .max();
                    read.readiness.bot_above_member =
                        member.flatten().zip(highest).map(|(m, h)| m < h);
                    read.readiness.manage_roles = Some(
                        guild_permissions(guild, &held, &roles)
                            .intersects(Permissions::MANAGE_ROLES | Permissions::ADMINISTRATOR),
                    );
                }
                Some(read)
            })
            .flatten()
            .unwrap_or_else(|| Self::unverified(member_role))
    }

    fn unverified(member_role: Option<u64>) -> Self {
        Self {
            afk: Afk::Unverified,
            afk_room: None,
            readiness: Readiness {
                member_role: match member_role {
                    Some(_) => MemberRole::Unverified,
                    None => MemberRole::NotConfigured,
                },
                bot_above_member: None,
                manage_roles: None,
            },
        }
    }
}

/// Figures for the operator. No IDs, and nothing that describes one to four people:
/// such a figure is `null`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Report {
    pub status: Status,
    pub as_of_ms: Option<i64>,
    pub rule_minutes: i64,
    pub rule_dates: usize,
    /// Of the people in the guild whose voice may count.
    pub thresholds: Option<Vec<ThresholdCounts>>,
    /// Whether the split by role could use a recent role snapshot.
    pub roles_fresh: bool,
    /// Boundaries that did not become a session. Their time is not counted.
    pub unpaired: Option<UnpairedCounts>,
    /// The last day, or since the bot started when that is shorter.
    pub capture: Option<CaptureReport>,
    /// Always `null`. Nothing here proves that a day without voice was fully watched.
    pub clean_days: Option<u32>,
    pub afk: Afk,
    pub readiness: Readiness,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnpairedCounts {
    pub open: Option<usize>,
    pub unknown_start: Option<usize>,
    pub mismatched: Option<usize>,
}

impl UnpairedCounts {
    fn of(unpaired: &[(u64, Unpaired)]) -> Self {
        let mut by_reason: HashMap<Unpaired, (usize, HashSet<u64>)> = HashMap::new();
        for (member, reason) in unpaired {
            let (count, people) = by_reason.entry(*reason).or_default();
            *count += 1;
            people.insert(*member);
        }
        let shown = |reason| match by_reason.get(&reason) {
            None => Some(0),
            Some((count, people)) => may_show(people.len()).then_some(*count),
        };
        Self {
            open: shown(Unpaired::Open),
            unknown_start: shown(Unpaired::UnknownStart),
            mismatched: shown(Unpaired::Mismatched),
        }
    }
}

impl Report {
    fn without_result(status: Status) -> Self {
        Self::new(status, Discord::unverified(None))
    }

    fn new(status: Status, discord: Discord) -> Self {
        Self {
            status,
            as_of_ms: None,
            rule_minutes: RULE_MINUTES,
            rule_dates: REQUIRED_DAYS,
            thresholds: None,
            roles_fresh: false,
            unpaired: None,
            capture: None,
            clean_days: None,
            afk: discord.afk,
            readiness: discord.readiness,
        }
    }
}

async fn count(
    pool: &PgPool,
    guild: u64,
    excluded: &HashSet<u64>,
    discord: Discord,
    receipts: Option<&voice_receipts::VoiceReceipts>,
) -> Result<Report, sqlx::Error> {
    let now = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
    let mut evidence = store::read(pool, guild).await?;
    if evidence.withheld {
        return Ok(Report {
            as_of_ms: Some(now),
            ..Report::new(Status::Withheld, discord)
        });
    }
    evidence.people.retain(|id, _| !excluded.contains(id));
    let people = &evidence.people;
    evidence.rows.retain(|row| people.contains_key(&row.member));

    let paired = pair_sessions(evidence.rows.clone());
    let mut report = Report {
        as_of_ms: Some(now),
        unpaired: Some(UnpairedCounts::of(&paired.unpaired)),
        capture: receipts.map(|receipts| {
            let counts = |id, at| people.get(&id).is_some_and(|p| p.counts_at(at));
            receipts.compare(now, counts, &evidence.rows, &paired.sessions)
        }),
        ..Report::new(Status::Ready, discord)
    };
    if discord.afk == Afk::Unverified {
        report.status = Status::AfkUnverified;
        return Ok(report);
    }

    let here = people.iter().filter(|(_, person)| person.in_guild);
    let candidates = here.clone().map(|(id, _)| *id).collect();
    let members = here.filter(|(_, p)| p.is_member).map(|(id, _)| *id);
    let members: HashSet<u64> = members.collect();
    report.roles_fresh = evidence
        .ranks_at_ms
        .is_some_and(|at| (now - RANKS_FRESH_MS..=now + 60_000).contains(&at));
    let days = shared_days(&paired.sessions, discord.afk_room);
    report.thresholds =
        compare_thresholds(&candidates, &days, report.roles_fresh.then_some(&members));
    Ok(report)
}

#[cfg(test)]
#[path = "member_count_tests.rs"]
mod tests;
