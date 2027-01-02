//! One start and one end for each voice visit, however many bot processes saw it.
//!
//! A `Process` has its own pipeline, memory, Discord session and receipt times, and shares
//! only the database. It handles a frame in the order of `apply_dispatch`: voice XP, then
//! `community_facts`, then `events` with the checkpoint. Once a newer process began a
//! session, the older one goes on with `events` until the newer one has had its first list
//! for [`RECEIPT_SKEW_MS`].

use super::{checkpoint, TestDb, RESUME_URL};
use crate::gateway::{build_pipeline, GatewayPipeline, GatewayState};
use crate::voice_receipts::{Verdict, VoiceReceipts};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashSet;
use std::panic::{resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use tokio_websockets::{Message, ServerBuilder};
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;
use two_bot_core::gateway_funnel::{FunnelBatch, SnapshotWrite};
use two_bot_core::gateway_session::DispatchAction;
use two_bot_core::member_evidence::{VoiceRow, VoiceRowKind};
use two_bot_core::voice_visits::{LastRows, RECEIPT_SKEW_MS};
use two_bot_core::{format_iso_millis, parse_iso_millis};
use two_bot_cutover::gateway_session::{FunnelDispatch, GatewaySessionStore};
use two_bot_discord::MessageEligibility;

/// The receive loop takes no shorter ID.
const GUILD: &str = "350400000000000001";
/// Recent, because `open_voice_rooms` only looks back a day. A whole hour, so
/// that no visit crosses midnight.
static T0: LazyLock<i64> = LazyLock::new(|| {
    const HOUR: i64 = 3_600_000;
    let now = parse_iso_millis(&two_bot_core::now_iso()).unwrap();
    (now / HOUR - 1) * HOUR
});
/// How far apart the two processes stamp one frame.
const SKEW: i64 = 7;
/// How far behind one process can be: past a whole short visit and a rejoin.
const LATE: i64 = 300;
const EARLIER: i64 = -60_000;
const ONE: Option<u64> = Some(5001);
const TWO: Option<u64> = Some(5002);
/// The channel that makes a room, and the room the bot moves the member to.
const CREATOR: Option<u64> = Some(5003);
const OWN_ROOM: Option<u64> = Some(5004);

type Frame = (Option<u64>, i64);

struct Case {
    name: &'static str,
    frames: &'static [Frame],
    /// The channel, the start and the end of each real visit.
    visits: &'static [(Option<u64>, i64, Option<i64>)],
    xp: &'static [i64],
}

const CASES: &[Case] = &[
    Case {
        name: "joined",
        frames: &[(ONE, 0)],
        visits: &[(ONE, 0, None)],
        xp: &[],
    },
    Case {
        name: "left",
        frames: &[(ONE, 0), (None, 90_500)],
        visits: &[(ONE, 0, Some(90_500))],
        xp: &[5],
    },
    Case {
        name: "left at once",
        frames: &[(ONE, 0), (None, 1_500)],
        visits: &[(ONE, 0, Some(1_500))],
        xp: &[],
    },
    Case {
        name: "moved",
        frames: &[(ONE, 0), (TWO, 90_500), (None, 181_000)],
        visits: &[(ONE, 0, Some(90_500)), (TWO, 90_500, Some(181_000))],
        xp: &[5, 5],
    },
    Case {
        name: "own room",
        frames: &[(CREATOR, 0), (OWN_ROOM, 400), (None, 90_900)],
        visits: &[(CREATOR, 0, Some(400)), (OWN_ROOM, 400, Some(90_900))],
        xp: &[5],
    },
    Case {
        name: "genuine repeat",
        frames: &[(ONE, 0), (None, 90_500), (ONE, 95_000), (None, 185_500)],
        visits: &[(ONE, 0, Some(90_500)), (ONE, 95_000, Some(185_500))],
        xp: &[5, 5],
    },
    Case {
        name: "genuine repeat at once",
        frames: &[(ONE, 0), (None, 900), (ONE, 1_800), (None, 92_300)],
        visits: &[(ONE, 0, Some(900)), (ONE, 1_800, Some(92_300))],
        xp: &[5],
    },
    Case {
        name: "moved away and back",
        frames: &[(ONE, 0), (TWO, 10_000), (ONE, 20_000), (None, 120_500)],
        visits: &[
            (ONE, 0, Some(10_000)),
            (TWO, 10_000, Some(20_000)),
            (ONE, 20_000, Some(120_500)),
        ],
        xp: &[5],
    },
];

const QUICK_CASES: &[Case] = &[
    Case {
        name: "short visit",
        frames: &[(ONE, 0), (None, 100)],
        visits: &[(ONE, 0, Some(100))],
        xp: &[],
    },
    Case {
        name: "back in voice before the late copy",
        frames: &[(ONE, 0), (None, 100), (ONE, 200), (None, 90_500)],
        visits: &[(ONE, 0, Some(100)), (ONE, 200, Some(90_500))],
        xp: &[5],
    },
    Case {
        name: "back in voice twice before the late copy",
        frames: &[
            (ONE, 0),
            (None, 50),
            (ONE, 100),
            (None, 150),
            (ONE, 200),
            (None, 90_500),
        ],
        visits: &[
            (ONE, 0, Some(50)),
            (ONE, 100, Some(150)),
            (ONE, 200, Some(90_500)),
        ],
        xp: &[5],
    },
    Case {
        name: "back in voice after a long visit",
        frames: &[(ONE, 0), (None, 90_500), (ONE, 90_600), (None, 90_700)],
        visits: &[(ONE, 0, Some(90_500)), (ONE, 90_600, Some(90_700))],
        xp: &[5],
    },
    Case {
        name: "moved away and back before the late copy",
        frames: &[(ONE, 0), (TWO, 100), (ONE, 200), (None, 90_500)],
        visits: &[
            (ONE, 0, Some(100)),
            (TWO, 100, Some(200)),
            (ONE, 200, Some(90_500)),
        ],
        xp: &[5],
    },
];

#[derive(Clone, Copy, Debug)]
enum Commit {
    /// With other work of the dispatch, so not as a group.
    Dispatch,
    Group,
    Backlog,
}
const COMMITS: [Commit; 3] = [Commit::Dispatch, Commit::Group, Commit::Backlog];

thread_local! {
    /// Reaches nothing, so the processes of a test share it. It loads the root
    /// certificates, and that took most of the time of these tests.
    static OFFLINE: std::sync::Arc<two_bot_discord::ActionExecutor> = {
        let nowhere = Some("http://127.0.0.1:1".into());
        let executor = two_bot_discord::ActionExecutor::with_proxy("mock-token".into(), nowhere);
        std::sync::Arc::new(executor.expect("offline executor"))
    };
}

struct Process {
    pipeline: GatewayPipeline,
    store: GatewaySessionStore,
    session: String,
    sequence: u64,
    commit: Commit,
    late_ms: i64,
    backlog: Vec<FunnelDispatch>,
    /// What was stored when it asked for its next session. `None` reads it then.
    asked: Option<LastRows>,
    receipts: VoiceReceipts,
}

impl Process {
    async fn start(pool: &PgPool, late_ms: i64, commit: Commit) -> Self {
        sqlx::query("DELETE FROM gateway_sessions")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM backfill_cursors")
            .execute(pool)
            .await
            .unwrap();
        let mut process = Self::boot_with(pool, late_ms, commit, false).await;
        process.identify(EARLIER).await;
        process
    }

    async fn connect(pool: &PgPool, at_ms: i64, late_ms: i64, commit: Commit) -> Self {
        let mut process = Self::boot(pool, late_ms, commit).await;
        process.identify(at_ms).await;
        process
    }

    async fn resume(self, pool: &PgPool) -> Self {
        let process = Self::boot(pool, self.late_ms, self.commit).await;
        assert_eq!(process.session, self.session);
        let within = std::time::Duration::from_secs(5);
        let rooms = process.store.open_voice_rooms(within).await.unwrap();
        process.receipts.resume(&rooms);
        process
    }

    /// As `load_boot_session` and `build_persistent_pipeline` prepare it.
    async fn boot(pool: &PgPool, late_ms: i64, commit: Commit) -> Self {
        Self::boot_with(pool, late_ms, commit, true).await
    }

    async fn boot_with(pool: &PgPool, late_ms: i64, commit: Commit, restore_rooms: bool) -> Self {
        let guild = GUILD.parse().unwrap();
        let leveling = two_bot_discord::LevelingRuntime::new(
            pool.clone(),
            OFFLINE.with(std::sync::Arc::clone),
            guild,
            two_bot_core::OnboardingGates {
                mode: two_bot_core::OnboardingMode::Legacy,
                dry_run: true,
            },
        );
        let pipeline = build_pipeline(vec![], Some(leveling));
        pipeline.enable_community_facts(pool.clone()).unwrap();
        let store = GatewaySessionStore::new(pool.clone(), GUILD.into(), 0);
        let (session, sequence) = if restore_rooms {
            let (saved, _) = store.load_for_boot().await.unwrap();
            let within = std::time::Duration::from_secs(5);
            let rooms = store.open_voice_rooms(within).await.unwrap();
            pipeline.restore_voice_rooms(guild, rooms);
            saved.map_or_else(Default::default, |saved| (saved.session_id, saved.sequence))
        } else {
            Default::default()
        };
        Self {
            pipeline,
            store,
            session,
            sequence,
            commit,
            late_ms,
            backlog: Vec::new(),
            asked: None,
            receipts: VoiceReceipts::new(guild),
        }
    }

    async fn identify(&mut self, at_ms: i64) {
        static SESSIONS: AtomicU64 = AtomicU64::new(0);
        self.commit_backlog().await;
        self.store.clear().await.unwrap();
        self.session = format!("session-{}", SESSIONS.fetch_add(1, Ordering::Relaxed));
        self.sequence = 0;
        let rows = match self.asked.take() {
            Some(rows) => rows,
            None => self.store.last_rows().await.unwrap(),
        };
        self.receipts.follow(rows);
        self.handle(&ready(&self.session), at_ms).await;
        self.pipeline.voice_session_follows(rows);
        self.commit_backlog().await;
    }

    async fn receive(&mut self, member: u64, (channel, at_ms): Frame) {
        self.handle(&voice(member, channel), at_ms).await;
    }

    /// Whether this process stored the frame in `events` (still the newest bot).
    /// After a newer bot takes over (#3802), an older bot either advances its moved
    /// checkpoint while dropping voice events or is refused once the newest bot stops.
    async fn saves(&mut self, member: u64, (channel, at_ms): Frame) -> bool {
        let saved = match self.try_handle(&voice(member, channel), at_ms).await {
            Ok(()) => self.try_commit_backlog().await,
            failed => failed,
        };
        match saved {
            Err(refused) => {
                let refused = refused.to_string();
                assert!(refused.contains("record changed from outside"), "{refused}");
                false
            }
            Ok(()) => self.store.saved_as_newest().await,
        }
    }

    async fn ends_refused(mut self, member: u64, frame: Frame) {
        assert!(!self.saves(member, frame).await, "the save is refused");
    }
    async fn handle(&mut self, event: &Event, at_ms: i64) {
        self.try_handle(event, at_ms).await.unwrap();
    }

    async fn try_handle(&mut self, event: &Event, at_ms: i64) -> Result<(), sqlx::Error> {
        let observed_at = format_iso_millis(*T0 + at_ms + self.late_ms);
        self.receipts.observe(event, &observed_at);
        let requests = self
            .pipeline
            .collect_at(event, &observed_at, MessageEligibility::default())
            .unwrap();
        self.pipeline.drain(requests).await.unwrap();
        self.pipeline.drain_facts().await.unwrap();
        self.sequence += 1;
        let mut session = checkpoint(&self.session, self.sequence, RESUME_URL);
        session.updated_at_ms = *T0 + at_ms + self.late_ms;
        let mut batch = self.pipeline.handlers().store().take_batch();
        batch.is_server_list = crate::gateway::is_list_of(event, GUILD);
        // The gateway groups only messages and voice.
        if batch.is_server_list {
            self.try_commit_backlog().await?;
        }
        if batch.is_server_list || matches!(self.commit, Commit::Dispatch) {
            add_other_work(&mut batch);
            let action = self.store.commit_dispatch(&session, batch).await?;
            assert_eq!(action, DispatchAction::Apply);
            return Ok(());
        }
        self.backlog.push(FunnelDispatch { session, batch });
        if matches!(self.commit, Commit::Group) {
            self.try_commit_backlog().await?;
        }
        Ok(())
    }

    /// A running bot saves its checkpoint also when nothing happens.
    async fn saves_nothing(&mut self, at_ms: i64) {
        self.commit_backlog().await;
        self.sequence += 1;
        let mut session = checkpoint(&self.session, self.sequence, RESUME_URL);
        session.updated_at_ms = *T0 + at_ms + self.late_ms;
        let nothing = FunnelBatch::default();
        let action = self.store.commit_dispatch(&session, nothing).await;
        assert_eq!(action.unwrap(), DispatchAction::Apply);
    }

    fn verdict(&self, rows: &[VoiceRow]) -> Verdict {
        let later = *T0 + 900_000;
        (self.receipts.compare(later, |_, _| true, rows, &[])).verdict
    }

    /// `None` is an unavailable server.
    async fn snapshot(&mut self, voice: Option<&[(u64, Option<u64>)]>, at_ms: i64) {
        let generation = self.pipeline.shared_cache().voice_generation();
        self.handle(&guild(voice), at_ms).await;
        self.pipeline
            .shared_cache()
            .confirm_voice_snapshot(GUILD.parse().unwrap(), generation);
    }

    async fn commit_backlog(&mut self) {
        self.try_commit_backlog().await.unwrap();
    }

    async fn try_commit_backlog(&mut self) -> Result<(), sqlx::Error> {
        while !self.backlog.is_empty() {
            let count = self.backlog.len().min(FunnelDispatch::MAX_GROUP_SIZE);
            let writes = self.backlog.drain(..count).collect();
            let actions = self.store.commit_funnel_group(writes).await?;
            assert_eq!(actions, vec![DispatchAction::Apply; count]);
        }
        Ok(())
    }
}

fn add_other_work(batch: &mut FunnelBatch) {
    let guild = GUILD.parse().unwrap();
    batch.snapshots = vec![SnapshotWrite::DeleteMissing(guild, HashSet::new())];
    assert!(!FunnelDispatch::compatible(batch));
}

fn ready(session: &str) -> Event {
    let ready = json!({"v":10,"user":{"id":"9001","username":"fixture-bot","discriminator":"0",
        "bot":true,"mfa_enabled":false},"session_id":session,"resume_gateway_url":RESUME_URL,
        "guilds":[{"id":GUILD,"unavailable":true}],"application":{"id":"9002","flags":0}});
    Event::Ready(serde_json::from_value(ready).unwrap())
}

fn voice(member: u64, channel: Option<u64>) -> Event {
    let state = voice_state(member, channel);
    Event::VoiceStateUpdate(Box::new(serde_json::from_value(state).unwrap()))
}

fn voice_state(member: u64, channel: Option<u64>) -> Value {
    let id = member.to_string();
    json!({"guild_id":GUILD,"channel_id":channel.map(|c| c.to_string()),"user_id":id,
        "session_id":"voice","deaf":false,"mute":false,"self_deaf":false,"self_mute":false,
        "self_stream":false,"self_video":false,"suppress":false,
        "member":{"user":{"id":id,"username":"fixture-member","discriminator":"0","avatar":null,
            "bot":false},"roles":[],"joined_at":null,"deaf":false,"mute":false,"pending":false,
            "flags":0}})
}

fn guild(voice: Option<&[(u64, Option<u64>)]>) -> Event {
    Event::GuildCreate(Box::new(match voice {
        None => GuildCreate::Unavailable(unavailable()),
        Some(voice) => GuildCreate::Available(serde_json::from_value(guild_with(voice)).unwrap()),
    }))
}

fn guild_with(voice: &[(u64, Option<u64>)]) -> Value {
    let fixture = include_str!("../../tests/fixtures/voice_guild.json");
    let mut guild: Value = serde_json::from_str(fixture).unwrap();
    guild["id"] = GUILD.into();
    guild["roles"][0]["id"] = GUILD.into();
    guild["voice_states"] = voice
        .iter()
        .map(|(member, channel)| voice_state(*member, *channel))
        .collect();
    guild
}

fn unavailable<T: serde::de::DeserializeOwned>() -> T {
    serde_json::from_value(json!({"id":GUILD,"unavailable":true})).unwrap()
}

#[derive(Debug)]
struct Row {
    is_start: bool,
    channel: String,
    at_ms: i64,
    metadata: Option<Value>,
    visit: Option<String>,
}

type Stored = (String, String, String, Option<String>, Option<String>);

async fn stored(pool: &PgPool, member: u64, table: &str) -> Vec<Stored> {
    let sql = match table {
        "events" => {
            r#"SELECT event_type, source,
               to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
               metadata, NULL::text FROM events
               WHERE member_id = $1 AND event_type LIKE 'voice_session%' ORDER BY id"#
        }
        _ => {
            "SELECT event_type, source, occurred_at, metadata, source_event_id
               FROM community_facts
               WHERE actor_id = $1 AND event_type LIKE 'voice_session%' ORDER BY id"
        }
    };
    sqlx::query_as(sql)
        .bind(member.to_string())
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn rows(pool: &PgPool, member: u64, table: &str) -> Vec<Row> {
    stored(pool, member, table)
        .await
        .into_iter()
        .map(|(kind, channel, at, metadata, visit)| Row {
            is_start: kind.starts_with("voice_session_start"),
            channel,
            at_ms: parse_iso_millis(&at).unwrap() - *T0,
            metadata: metadata.map(|text| serde_json::from_str(&text).unwrap()),
            visit,
        })
        .collect()
}

async fn saved_rows(pool: &PgPool, member: u64) -> Vec<VoiceRow> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM events
         WHERE member_id = $1 AND event_type LIKE 'voice_session%' ORDER BY id",
    )
    .bind(member.to_string())
    .fetch_all(pool)
    .await
    .unwrap();
    ids.into_iter()
        .zip(rows(pool, member, "events").await)
        .map(|(id, row)| VoiceRow {
            id,
            member,
            room: Some(
                row.channel
                    .strip_prefix("channel:")
                    .unwrap()
                    .parse()
                    .unwrap(),
            ),
            at_ms: *T0 + row.at_ms,
            kind: if row.is_start {
                VoiceRowKind::Start
            } else {
                VoiceRowKind::End(None)
            },
        })
        .collect()
}

const END_KEYS: [&str; 5] = [
    "startKnown",
    "startedAt",
    "durationSeconds",
    "sessionKey",
    "channelId",
];

#[derive(Clone, Debug, Default)]
struct Expected {
    /// The channel, the start and the end of each visit.
    visits: Vec<(Option<u64>, i64, Option<i64>)>,
    loose_ends: Vec<Frame>,
    /// The duration of these visits, if a start has the stamp of another process.
    /// Then it is what the process that saw both halves measured.
    seconds: Option<i64>,
}

const TABLES: [&str; 2] = ["community_facts", "events"];

/// A stamp may be `late` from the real time.
async fn wrong_rows(
    pool: &PgPool,
    member: u64,
    report: &Report,
    expected: &[Expected; 2],
    earned: &[i64],
) -> Vec<String> {
    let late = report.late;
    let mut wrong = Vec::new();
    for (table, case) in TABLES.into_iter().zip(expected) {
        let (starts, mut ends): (Vec<_>, Vec<_>) = rows(pool, member, table)
            .await
            .into_iter()
            .partition(|row| row.is_start);
        for end in &ends {
            let metadata = end.metadata.as_ref().unwrap().as_object().unwrap();
            if !metadata.keys().all(|key| END_KEYS.contains(&key.as_str())) {
                wrong.push(format!("{table}: metadata {metadata:?}"));
            }
        }
        let mut pairs: Vec<(String, i64, Option<i64>)> = Vec::new();
        let mut seconds = std::collections::HashMap::new();
        for start in starts {
            let started = format_iso_millis(*T0 + start.at_ms);
            let end = ends
                .iter()
                .position(|end| {
                    let metadata = end.metadata.as_ref().unwrap();
                    end.channel == start.channel && metadata["startedAt"] == started
                })
                .map(|index| ends.remove(index));
            if let Some(end) = &end {
                let metadata = end.metadata.as_ref().unwrap();
                let measured = metadata["durationSeconds"].as_i64();
                seconds.insert((start.channel.clone(), start.at_ms), measured);
                if metadata["startKnown"] != true
                    || measured.is_none()
                    || start.visit != end.visit
                    || (table == "community_facts"
                        && metadata["sessionKey"].as_str() != end.visit.as_deref())
                {
                    wrong.push(format!("{table}: the halves differ: {start:?} {end:?}"));
                }
            }
            pairs.push((start.channel, start.at_ms, end.map(|end| end.at_ms)));
        }
        let stored = format!("stored {pairs:?}");
        for (channel, at_ms) in &case.loose_ends {
            let channel = format!("channel:{}", channel.unwrap());
            let found = ends.iter().position(|end| {
                end.channel == channel
                    && (end.at_ms - at_ms).abs() <= late
                    && end.metadata.as_ref().unwrap()["startKnown"] == false
            });
            match found {
                Some(index) => drop(ends.remove(index)),
                None => wrong.push(format!("{table}: no end at {at_ms}; {stored}")),
            }
        }
        for (channel, from, to) in &case.visits {
            let channel = format!("channel:{}", channel.unwrap());
            let distance = |pair: &(String, i64, Option<i64>)| {
                let end = match (pair.2, *to) {
                    (Some(end), Some(to)) => (end - to).abs(),
                    (None, None) => 0,
                    _ => return None,
                };
                let start = (pair.1 - from).abs();
                (pair.0 == channel && start <= late && end <= late).then_some(start + end)
            };
            let nearest = (0..pairs.len())
                .filter_map(|index| Some((distance(&pairs[index])?, index)))
                .min();
            match nearest {
                Some((_, index)) => {
                    let (channel, start, _) = pairs.remove(index);
                    let measured = seconds.get(&(channel, start)).copied().flatten();
                    let really = to.map(|to| case.seconds.unwrap_or((to - from) / 1000));
                    if measured != really {
                        wrong.push(format!(
                            "{table}: {measured:?} s for {from}..{to:?}; {stored}"
                        ));
                    }
                }
                None => wrong.push(format!("{table}: no row pair for {from}..{to:?}; {stored}")),
            }
        }
        if report.may_repeat_ms > 0 {
            let is_copy = |channel: &str, from: Option<i64>, to: Option<i64>| {
                let near = |copy: Option<i64>, real: Option<i64>| {
                    copy.is_none_or(|copy| real.is_some_and(|real| (copy - real).abs() <= late))
                };
                report
                    .frames
                    .iter()
                    .enumerate()
                    .any(|(index, (room, start))| {
                        let end = report.frames.get(index + 1).map(|frame| frame.1);
                        let length = end.map_or(i64::MAX, |end| end - start);
                        room.is_some_and(|room| channel == format!("channel:{room}"))
                            && length <= report.may_repeat_ms
                            && near(from, Some(*start))
                            && near(to, end)
                    })
            };
            pairs.retain(|(channel, from, to)| !is_copy(channel, Some(*from), *to));
            ends.retain(|end| !is_copy(&end.channel, None, Some(end.at_ms)));
        }
        if !ends.is_empty() {
            wrong.push(format!(
                "{table}: {} ends without a start; {stored}",
                ends.len()
            ));
        }
        if !pairs.is_empty() {
            wrong.push(format!("{table}: extra visits {pairs:?}; {stored}"));
        }
    }
    let xp: Vec<i64> = sqlx::query_scalar(
        "SELECT xp::bigint FROM xp_awards WHERE member_id = $1 AND source = 'voice' ORDER BY id",
    )
    .bind(member.to_string())
    .fetch_all(pool)
    .await
    .unwrap();
    if xp != earned {
        wrong.push(format!("xp_awards: {xp:?}, not {earned:?}"));
    }
    wrong
}

async fn with_db(body: impl AsyncFnOnce(&TestDb)) {
    let db = TestDb::new().await;
    let result = AssertUnwindSafe(body(&db)).catch_unwind().await;
    db.close().await;
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

struct Report {
    late: i64,
    /// The longest visit of `frames` that may be stored twice.
    may_repeat_ms: i64,
    frames: &'static [Frame],
    /// The ends of which no process can know the start.
    loose_ends: &'static [Frame],
    member: u64,
    wrong: Vec<String>,
}

impl Report {
    fn new(late: i64) -> Self {
        Self {
            late,
            may_repeat_ms: 0,
            frames: &[],
            loose_ends: &[],
            member: 0,
            wrong: Vec::new(),
        }
    }

    fn next_member(&mut self) -> u64 {
        self.member += 1;
        700_000 + self.member
    }

    async fn check(&mut self, pool: &PgPool, case: &Case, run: String) {
        let expected = Expected {
            visits: case.visits.to_vec(),
            loose_ends: self.loose_ends.to_vec(),
            seconds: None,
        };
        let run = format!("{} | {run}", case.name);
        self.check_tables(pool, &[expected.clone(), expected], case.xp, run)
            .await;
    }

    async fn check_tables(
        &mut self,
        pool: &PgPool,
        expected: &[Expected; 2],
        xp: &[i64],
        run: String,
    ) {
        let member = 700_000 + self.member;
        for wrong in wrong_rows(pool, member, self, expected, xp).await {
            self.wrong.push(format!("{run} | {wrong}"));
        }
    }

    fn finish(self) {
        assert!(
            self.wrong.is_empty(),
            "{} runs, {} problems:\n{}",
            self.member,
            self.wrong.len(),
            self.wrong.join("\n")
        );
    }
}

#[tokio::test]
async fn one_process_stores_each_visit_once() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for case in CASES {
            for commit in COMMITS {
                let member = report.next_member();
                let mut bot = Process::start(&db.pool, 0, commit).await;
                for frame in case.frames {
                    bot.receive(member, *frame).await;
                }
                bot.commit_backlog().await;
                report.check(&db.pool, case, format!("{commit:?}")).await;
            }
        }
        report.finish();
    })
    .await;
}

/// The new process connected after some of the frames that the old one stored. Only a
/// process that saw the start of a visit can measure it.
fn after_takeover(case: &Case, by_old: usize, connected: usize) -> Expected {
    let mut expected = Expected::default();
    for (channel, from, to) in case.visits {
        let end = to.filter(|to| number(case, *to) < by_old || connected <= number(case, *from));
        expected.visits.push((*channel, *from, end));
        if end.is_none() {
            expected.loose_ends.extend(to.map(|to| (*channel, to)));
        }
    }
    expected
}

fn number(case: &Case, at_ms: i64) -> usize {
    let is_it = |frame: &Frame| frame.1 == at_ms;
    case.frames.iter().position(is_it).unwrap()
}

/// The XP of each visit of a minute or more that one of the two measured.
fn earned_by_both(case: &Case, by_old: usize, connected: usize) -> Vec<i64> {
    let measured = after_takeover(case, by_old, connected).visits;
    let is_long =
        |(_, from, to): &&(Option<u64>, i64, Option<i64>)| to.is_some_and(|to| to - from >= 60_000);
    vec![5; measured.iter().filter(is_long).count()]
}

/// Whether the old process gets that frame soon enough after the list of the new one, see
/// [`connect_after`].
fn is_shared(case: &Case, connected: usize, frame: usize, late: [i64; 2]) -> bool {
    let list_ms = match connected {
        0 => EARLIER,
        _ => case.frames[connected - 1].1,
    } + 1;
    case.frames[frame].1 + late[0] <= list_ms + late[1] + RECEIPT_SKEW_MS
}

async fn connect_after(new: &mut Process, member: u64, case: &Case, connected: usize) {
    let (channel, at_ms) = match connected {
        0 => (None, EARLIER),
        _ => case.frames[connected - 1],
    };
    let list = channel.map(|_| (member, channel));
    new.identify(at_ms + 1).await;
    new.snapshot(Some(list.as_slice()), at_ms + 1).await;
}

/// The old process stores the first frames. Then the new one begins its session, and both
/// get the next frame. The new one gets the others. A visit shorter than the delay can be stored twice.
async fn a_takeover(commit: Commit) {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        let quick = QUICK_CASES.iter().map(|case| (case, LATE));
        for (case, late) in (CASES.iter().chain(QUICK_CASES).map(|case| (case, SKEW))).chain(quick)
        {
            report.late = late;
            report.frames = case.frames;
            for taken in 0..case.frames.len() {
                for connected in std::collections::BTreeSet::from([0, taken.max(1) - 1, taken]) {
                    // A list from such a gap has everyone with the stamps of the new
                    // process, so also a long visit can look like another one.
                    report.may_repeat_ms = match (late, connected) {
                        (SKEW, _) => 0,
                        (_, 0) => LATE,
                        _ => i64::MAX,
                    };
                    for (late, old_first) in [
                        ([0, late], true),
                        ([0, late], false),
                        ([late, 0], true),
                        ([late, 0], false),
                    ] {
                        let member = report.next_member();
                        let mut old = Process::start(&db.pool, late[0], commit).await;
                        old.snapshot(Some(&[]), EARLIER).await;
                        for frame in &case.frames[..connected] {
                            old.receive(member, *frame).await;
                        }
                        old.commit_backlog().await;
                        let asked = old.store.last_rows().await.unwrap();
                        for frame in &case.frames[connected..taken] {
                            old.receive(member, *frame).await;
                        }
                        old.commit_backlog().await;
                        let before = stored(&db.pool, member, "events").await;

                        let mut new = Process::boot(&db.pool, late[1], commit).await;
                        new.asked = Some(asked);
                        connect_after(&mut new, member, case, connected).await;
                        for frame in &case.frames[connected..taken] {
                            new.receive(member, *frame).await;
                        }
                        let connected_ms = match connected {
                            0 => EARLIER,
                            _ => case.frames[connected - 1].1,
                        } + 1
                            + late[1];
                        if old_first {
                            new.commit_backlog().await;
                            if case.frames[taken].1 + late[0] - connected_ms >= 100_000 {
                                new.saves_nothing(case.frames[taken].1).await;
                            }
                            old.receive(member, case.frames[taken]).await;
                            old.commit_backlog().await;
                            new.receive(member, case.frames[taken]).await;
                        } else {
                            new.receive(member, case.frames[taken]).await;
                            new.commit_backlog().await;
                            old.receive(member, case.frames[taken]).await;
                            old.commit_backlog().await;
                        }
                        for frame in &case.frames[taken + 1..] {
                            new.receive(member, *frame).await;
                        }
                        new.commit_backlog().await;

                        let run = format!(
                            "{}, connected after {connected}, taken over after {taken}, \
                             late {late:?}, old first {old_first}",
                            case.name
                        );
                        let facts = after_takeover(case, taken + 1, connected);
                        // `events` keeps the first end as it is.
                        let visit_ms = (case.visits.iter())
                            .find(|visit| visit.2 == Some(case.frames[taken].1))
                            .map(|visit| visit.2.unwrap() - visit.1);
                        // Its own end of that visit is no copy if the new process had one
                        // before the old one had the start.
                        let is_late = visit_ms.is_some_and(|ms| ms < late[0] - late[1]);
                        let old_saves =
                            (old_first || is_late) && is_shared(case, connected, taken, late);
                        let by_old = taken + usize::from(old_saves);
                        let events = after_takeover(case, by_old, connected);
                        let xp = earned_by_both(case, taken + 1, connected);
                        report
                            .check_tables(&db.pool, &[facts, events], &xp, run.clone())
                            .await;
                        let after = stored(&db.pool, member, "events").await;
                        assert_eq!(after[..before.len()], before, "{run}");
                        let saved = new.store.load().await.unwrap().unwrap();
                        let owner = (saved.session_id, saved.sequence);
                        assert_eq!(owner, (new.session, new.sequence), "{run}");
                    }
                }
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn a_takeover_stores_each_visit_once() {
    a_takeover(Commit::Dispatch).await;
}

#[tokio::test]
async fn a_takeover_stores_each_visit_once_in_a_group() {
    a_takeover(Commit::Group).await;
}

#[tokio::test]
async fn a_takeover_stores_each_visit_once_in_a_backlog() {
    a_takeover(Commit::Backlog).await;
}

/// The old process is done before a frame that comes seconds later. If not, the XP of a
/// later visit could be stored first, and then the earlier one gets none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_takeover_at_the_same_moment_stores_each_visit_once() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        let pools = [db.independent_pool(2).await, db.independent_pool(2).await];
        for (late, is_taken) in [
            ([0, SKEW], true),
            ([SKEW, 0], true),
            ([0, SKEW], false),
            ([SKEW, 0], false),
        ] {
            for case in CASES {
                for commit in COMMITS {
                    for taken in 0..case.frames.len() {
                        let member = report.next_member();
                        let mut old = Process::start(&pools[0], late[0], commit).await;
                        old.snapshot(Some(&[]), EARLIER).await;
                        for frame in &case.frames[..taken] {
                            old.receive(member, *frame).await;
                        }
                        old.commit_backlog().await;
                        let mut new = Process::boot(&pools[1], late[1], commit).await;
                        if is_taken {
                            connect_after(&mut new, member, case, taken).await;
                        } else {
                            new.asked = Some(new.store.last_rows().await.unwrap());
                        }

                        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
                        let old_gate = gate.clone();
                        let old = tokio::spawn(async move {
                            old_gate.wait().await;
                            old.receive(member, case.frames[taken]).await;
                            old.commit_backlog().await;
                            old_gate.wait().await;
                        });
                        let new = tokio::spawn(async move {
                            gate.wait().await;
                            if !is_taken {
                                connect_after(&mut new, member, case, taken).await;
                            }
                            let frames = &case.frames[taken..];
                            let is_soon = |frame: &Frame| frame.1 - frames[0].1 <= RECEIPT_SKEW_MS;
                            let (soon, later) = frames.split_at(frames.partition_point(is_soon));
                            for frame in soon {
                                new.receive(member, *frame).await;
                            }
                            new.commit_backlog().await;
                            gate.wait().await;
                            for frame in later {
                                new.receive(member, *frame).await;
                            }
                            new.commit_backlog().await;
                        });
                        old.await.unwrap();
                        new.await.unwrap();
                        let facts = after_takeover(case, taken + 1, taken);
                        let xp = earned_by_both(case, taken + 1, taken);
                        // Either can save the frame first. After the list, only the new one
                        // may do so.
                        let old_saves = !is_taken || is_shared(case, taken, taken, late);
                        let mut wrong = Vec::new();
                        for by_old in [taken, taken + usize::from(old_saves)] {
                            let events = after_takeover(case, by_old, taken);
                            let expected = [facts.clone(), events];
                            wrong.push(wrong_rows(&db.pool, member, &report, &expected, &xp).await);
                        }
                        if wrong.iter().all(|wrong| !wrong.is_empty()) {
                            report.wrong.push(format!(
                                "{}, {commit:?}, late {late:?}, taken over after {taken}: \
                                 {is_taken} | {wrong:?}",
                                case.name
                            ));
                        }
                    }
                }
            }
        }
        report.finish();
        for pool in pools {
            pool.close().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_half_that_another_process_stored_is_not_missing() {
    with_db(async |db| {
        let mut wrong = Vec::new();
        for (index, case) in QUICK_CASES.iter().chain(CASES).enumerate() {
            let member = 700_001 + index as u64;
            let writer_late = [0, SKEW][index % 2];
            let mut writer = Process::start(&db.pool, writer_late, Commit::Group).await;
            let receivers = [0, SKEW].map(|late| {
                let received = VoiceReceipts::new(GUILD.parse().unwrap());
                received.observe(&guild(Some(&[])), &format_iso_millis(*T0 + EARLIER));
                (late, received)
            });
            for (channel, at_ms) in case.frames {
                for (late, received) in &receivers {
                    let at = format_iso_millis(*T0 + at_ms + late);
                    received.observe(&voice(member, *channel), &at);
                }
                writer.receive(member, (*channel, *at_ms)).await;
            }
            let mut saved = saved_rows(&db.pool, member).await;
            let mut check = |saved: &[VoiceRow], all_saved: bool, what: String| {
                for (late, received) in &receivers {
                    let later = *T0 + 600_000;
                    let found = received.compare(later, |_, _| true, saved, &[]).verdict;
                    if (found == Verdict::AllSaved) != all_saved {
                        wrong.push(format!("{} | late {late}, {what}: {found:?}", case.name));
                    }
                }
            };
            check(&saved, true, "all rows".into());
            for lost in 0..saved.len() {
                let mut rest = saved.clone();
                rest.remove(lost);
                check(&rest, false, format!("without row {lost}"));
            }
            saved
                .iter_mut()
                .for_each(|row| row.at_ms += RECEIPT_SKEW_MS + SKEW + 1);
            check(&saved, false, "all rows too far away".into());
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    })
    .await;
}

/// The steps are in the order of [`hand_over`].
struct Split {
    late: [i64; 2],
    steps: &'static [(usize, Step)],
    case: Case,
}

const SPLITS: &[Split] = &[
    Split {
        late: [LATE, 0],
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 100)),
            (1, Restart(450)),
            (1, Voice(ONE, 500)),
            (1, Voice(None, 61_500)),
        ],
        case: Case {
            name: "the new process connects in the gap and only it sees the return",
            frames: &[],
            visits: &[(ONE, 0, Some(100)), (ONE, 500, Some(61_500))],
            xp: &[5],
        },
    },
    Split {
        late: [LATE, 0],
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(150)),
            (0, Voice(None, 100)),
            (1, Voice(ONE, 500)),
            (1, Voice(None, 61_500)),
        ],
        case: Case {
            name: "the same, and the old one stores the leave after that",
            frames: &[],
            visits: &[(ONE, 0, Some(100)), (ONE, 500, Some(61_500))],
            xp: &[5],
        },
    },
    Split {
        late: [LATE, 0],
        steps: &[
            (1, Restart(-100)),
            (0, Voice(ONE, 0)),
            (0, Voice(None, 100)),
            (1, Voice(ONE, 500)),
            (1, Voice(None, 61_500)),
        ],
        case: Case {
            name: "each process misses the visit that the other one sees",
            frames: &[],
            visits: &[(ONE, 0, Some(100)), (ONE, 500, Some(61_500))],
            xp: &[5],
        },
    },
    Split {
        late: [0, LATE],
        steps: &[
            (1, Restart(-100)),
            (0, Voice(ONE, 0)),
            (0, Voice(None, 100)),
            (1, Voice(ONE, 150)),
            (1, Voice(None, 61_150)),
        ],
        case: Case {
            name: "the same, and the process that sees the return is the late one",
            frames: &[],
            visits: &[(ONE, 0, Some(100)), (ONE, 150, Some(61_150))],
            xp: &[5],
        },
    },
    Split {
        late: [0, SKEW],
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Voice(ONE, 0)),
            (0, Voice(None, 100)),
            (0, Voice(ONE, 200)),
            (0, Voice(None, 300)),
            (1, Ready(400)),
            (1, Snapshot(None, 450)),
            (1, Voice(ONE, 500)),
            (1, Voice(None, 90_800)),
        ],
        case: Case {
            name: "the new process missed two short visits",
            frames: &[],
            visits: &[
                (ONE, 0, Some(100)),
                (ONE, 200, Some(300)),
                (ONE, 500, Some(90_800)),
            ],
            xp: &[5],
        },
    },
    Split {
        late: [0, 0],
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Voice(ONE, 61_500)),
            (1, Voice(None, 152_000)),
        ],
        case: Case {
            name: "nobody saw the leave",
            frames: &[],
            visits: &[(ONE, 0, None), (ONE, 61_500, Some(152_000))],
            xp: &[5],
        },
    },
];

#[tokio::test]
async fn a_visit_that_only_one_process_sees_is_kept() {
    with_db(async |db| {
        let mut report = Report::new(LATE);
        for split in SPLITS {
            for commit in COMMITS {
                let member = report.next_member();
                let steps = split.steps.iter().copied();
                hand_over(&db.pool, split.late, commit, member, steps).await;
                report
                    .check(&db.pool, &split.case, format!("{commit:?}"))
                    .await;
            }
        }
        report.finish();
    })
    .await;
}

/// The new process has begun its session, and only the old one gets the next frame.
struct OnlyOld {
    name: &'static str,
    late: [i64; 2],
    stored: &'static [Frame],
    /// What the new process gets before the old one gets its frame, and after.
    before: &'static [Step],
    late_frame: Frame,
    after: &'static [Step],
    facts: OneTable,
    /// `None` is the same as the facts.
    events: Option<OneTable>,
    seconds: Option<i64>,
    xp: &'static [i64],
}

type OneTable = (&'static [(Option<u64>, i64, Option<i64>)], &'static [Frame]);

const ONLY_OLD: &[OnlyOld] = &[
    OnlyOld {
        name: "a leave",
        late: [0, 0],
        stored: &[(ONE, 0)],
        before: &[Ready(60_100)],
        late_frame: (None, 60_500),
        after: &[Snapshot(None, 61_000)],
        facts: (&[(ONE, 0, Some(60_500))], &[]),
        events: None,
        seconds: None,
        xp: &[5],
    },
    OnlyOld {
        name: "a join",
        late: [0, 0],
        stored: &[],
        before: &[Ready(-400)],
        late_frame: (ONE, 0),
        after: &[Snapshot(ONE, 600), Voice(None, 90_500)],
        facts: (&[(ONE, 0, None)], &[(ONE, 90_500)]),
        events: None,
        seconds: None,
        xp: &[],
    },
    OnlyOld {
        name: "a move",
        late: [0, 0],
        stored: &[(ONE, 0)],
        before: &[Ready(60_100)],
        late_frame: (TWO, 60_500),
        after: &[Snapshot(TWO, 61_000), Voice(None, 150_500)],
        facts: (
            &[(ONE, 0, Some(60_500)), (TWO, 60_500, None)],
            &[(TWO, 150_500)],
        ),
        events: None,
        seconds: None,
        xp: &[5],
    },
    OnlyOld {
        name: "a leave after which the new process saw a return",
        late: [LATE, 0],
        stored: &[(ONE, 0)],
        before: &[Ready(150), Snapshot(None, 160), Voice(ONE, 350)],
        late_frame: (None, 100),
        after: &[Voice(None, 61_350)],
        facts: (&[(ONE, 0, Some(100)), (ONE, 350, Some(61_350))], &[]),
        events: None,
        seconds: None,
        xp: &[5],
    },
    OnlyOld {
        name: "the same after a long visit",
        late: [LATE, 0],
        stored: &[(ONE, 0)],
        before: &[Ready(90_100), Snapshot(None, 90_110), Voice(ONE, 90_200)],
        late_frame: (None, 90_000),
        after: &[Voice(None, 180_200)],
        facts: (&[(ONE, 0, Some(90_000)), (ONE, 90_200, Some(180_200))], &[]),
        events: None,
        seconds: None,
        xp: &[5, 5],
    },
    // The start that the old process stores is a second stamp of the return, or a late one of
    // the visit before it.
    OnlyOld {
        name: "a join, and the new process saw that visit and the return",
        late: [1_500, 0],
        stored: &[],
        before: &[
            Ready(-2),
            Snapshot(None, -1),
            Voice(ONE, 0),
            Voice(None, 60),
        ],
        late_frame: (ONE, 0),
        after: &[Voice(ONE, 3_060), Voice(TWO, 3_120)],
        facts: (
            &[
                (ONE, 0, Some(60)),
                (ONE, 1_500, Some(3_120)),
                (TWO, 3_120, None),
            ],
            &[],
        ),
        events: None,
        seconds: Some(0),
        xp: &[],
    },
    OnlyOld {
        name: "the return, and the new process saw that and the visit before",
        late: [-1_560, 0],
        stored: &[],
        before: &[
            Ready(-2),
            Snapshot(None, -1),
            Voice(ONE, 0),
            Voice(None, 60),
        ],
        late_frame: (ONE, 3_060),
        after: &[Voice(ONE, 3_060), Voice(TWO, 3_120)],
        facts: (
            &[
                (ONE, 0, Some(60)),
                (ONE, 1_500, Some(3_120)),
                (TWO, 3_120, None),
            ],
            &[],
        ),
        events: None,
        seconds: Some(0),
        xp: &[],
    },
    OnlyOld {
        name: "the join of a visit that the new process saw end",
        late: [0, 0],
        stored: &[],
        before: &[
            Ready(898),
            Snapshot(TWO, 899),
            Voice(None, 900),
            Voice(TWO, 1_350),
            Voice(ONE, 1_800),
        ],
        late_frame: (TWO, 0),
        after: &[],
        facts: (
            &[
                (TWO, 0, None),
                (TWO, 1_350, Some(1_800)),
                (ONE, 1_800, None),
            ],
            &[(TWO, 900)],
        ),
        events: None,
        seconds: None,
        xp: &[],
    },
    OnlyOld {
        name: "the return after a visit that the new process saw end",
        late: [-350, 0],
        stored: &[],
        before: &[
            Ready(898),
            Snapshot(TWO, 899),
            Voice(None, 900),
            Voice(TWO, 1_350),
            Voice(ONE, 1_800),
        ],
        late_frame: (TWO, 1_350),
        after: &[],
        facts: (
            &[(TWO, 1_350, Some(1_800)), (ONE, 1_800, None)],
            &[(TWO, 900)],
        ),
        events: None,
        seconds: None,
        xp: &[],
    },
    OnlyOld {
        name: "the leave of a visit that goes on, or not",
        late: [0, LATE],
        stored: &[(ONE, 0)],
        before: &[Ready(508), Voice(ONE, 510), Voice(None, 570)],
        late_frame: (None, 450),
        after: &[Snapshot(None, 1_570), Voice(TWO, 3_570)],
        facts: (&[(ONE, 0, Some(570)), (TWO, 3_570, None)], &[]),
        // `events` keeps the first end as it is.
        events: Some((&[(ONE, 0, None), (TWO, 3_570, None)], &[(ONE, 570)])),
        seconds: Some(0),
        xp: &[],
    },
    OnlyOld {
        name: "the leave before the first list of the new process",
        late: [0, LATE],
        stored: &[(ONE, 0)],
        before: &[
            Ready(508),
            Snapshot(None, 509),
            Voice(ONE, 510),
            Voice(None, 570),
        ],
        late_frame: (None, 450),
        after: &[Voice(TWO, 3_570)],
        facts: (
            &[
                (ONE, 0, Some(450)),
                (ONE, 510, Some(570)),
                (TWO, 3_570, None),
            ],
            &[],
        ),
        events: None,
        seconds: None,
        xp: &[],
    },
    // That leave can be the first half of the move, and the old process is about to store the
    // other half. So it counts as a copy, also if the member was back in between.
    OnlyOld {
        name: "the leave, and the new process gets a move from the same channel",
        late: [7, 0],
        stored: &[(ONE, 0)],
        before: &[Ready(9_658)],
        late_frame: (None, 4_800),
        after: &[Snapshot(ONE, 9_659), Voice(TWO, 9_660)],
        facts: (&[(ONE, 0, Some(4_800)), (TWO, 9_660, None)], &[]),
        events: None,
        seconds: None,
        xp: &[],
    },
];

/// Discord has begun the session of the new process, but makes the list only after some of
/// the frames. The old process gets all of them, and the new one those after the list.
#[tokio::test]
async fn the_old_process_stores_the_visits_until_the_list_of_the_new_one() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for case in CASES.iter().chain(QUICK_CASES) {
            for commit in COMMITS {
                for listed in 0..=case.frames.len() {
                    for old_first in [true, false] {
                        let member = report.next_member();
                        let mut old = Process::start(&db.pool, 0, commit).await;
                        old.snapshot(Some(&[]), EARLIER).await;
                        old.commit_backlog().await;
                        let mut new = Process::connect(&db.pool, -500, SKEW, commit).await;
                        let mut new_at = -500 + SKEW;
                        for frame in &case.frames[..listed] {
                            if frame.1 - new_at >= 100_000 {
                                new.saves_nothing(frame.1).await;
                                new_at = frame.1 + SKEW;
                            }
                            old.receive(member, *frame).await;
                            old.commit_backlog().await;
                        }
                        let (room, at_ms) = match listed {
                            0 => (None, -400),
                            _ => case.frames[listed - 1],
                        };
                        let list = room.map(|_| (member, room));
                        new.snapshot(Some(list.as_slice()), at_ms + 1).await;
                        new.commit_backlog().await;
                        for frame in &case.frames[listed..] {
                            let order = match old_first {
                                true => [&mut old, &mut new],
                                false => [&mut new, &mut old],
                            };
                            for process in order {
                                process.receive(member, *frame).await;
                                process.commit_backlog().await;
                            }
                        }
                        let in_time =
                            |frame: &&Frame| frame.1 <= at_ms + 1 + SKEW + RECEIPT_SKEW_MS;
                        // `events` keeps the first end as it is.
                        let by_old = match old_first {
                            true => case.frames.iter().filter(in_time).count().max(listed),
                            false => listed,
                        };
                        let facts = after_takeover(case, case.frames.len(), listed);
                        let events = after_takeover(case, by_old, listed);
                        let xp = earned_by_both(case, case.frames.len(), listed);
                        let run = format!(
                            "{} | {commit:?}, list after {listed}, old first {old_first}",
                            case.name
                        );
                        report
                            .check_tables(&db.pool, &[facts, events], &xp, run)
                            .await;
                    }
                }
            }
        }
        report.finish();
    })
    .await;
}

/// Before the new process has its list, the old one stores nothing for a member who opted
/// out, and goes on with other members.
#[tokio::test]
async fn an_opt_out_holds_for_voice_before_the_list() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for commit in COMMITS {
            let [member, other] = [report.next_member(), report.next_member()];
            let mut old = Process::start(&db.pool, 0, commit).await;
            old.snapshot(Some(&[]), EARLIER).await;
            old.commit_backlog().await;
            let _new = Process::connect(&db.pool, -500, SKEW, commit).await;
            sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
                .bind(GUILD)
                .bind(member.to_string())
                .execute(&db.pool)
                .await
                .unwrap();
            for frame in [(ONE, 0), (None, 90_500)] {
                old.receive(member, frame).await;
                old.receive(other, frame).await;
            }
            old.commit_backlog().await;
            assert!(stored(&db.pool, member, "events").await.is_empty());
            assert_eq!(
                stored(&db.pool, other, "events").await.len(),
                2,
                "{commit:?}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn a_frame_that_only_the_old_process_gets_is_stored() {
    with_db(async |db| {
        let mut report = Report::new(LATE);
        for row in ONLY_OLD {
            for commit in COMMITS {
                let member = report.next_member();
                let mut old = Process::start(&db.pool, row.late[0], commit).await;
                old.snapshot(Some(&[]), EARLIER).await;
                for frame in row.stored {
                    old.receive(member, *frame).await;
                }
                old.commit_backlog().await;
                let new = Process::boot(&db.pool, row.late[1], commit).await;
                let mut new = run_steps(&db.pool, new, member, row.before).await;
                new.commit_backlog().await;
                old.receive(member, row.late_frame).await;
                old.commit_backlog().await;
                let mut new = run_steps(&db.pool, new, member, row.after).await;
                new.commit_backlog().await;

                let tables = [row.facts, row.events.unwrap_or(row.facts)];
                let expected = tables.map(|(visits, loose_ends)| Expected {
                    visits: visits.to_vec(),
                    loose_ends: loose_ends.to_vec(),
                    seconds: row.seconds,
                });
                let run = format!("{} | {commit:?}", row.name);
                report.check_tables(&db.pool, &expected, row.xp, run).await;
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn a_return_after_a_leave_that_nobody_saw() {
    const BACK: &Case = &Case {
        name: "nobody saw the leave",
        frames: &[(ONE, 61_500), (None, 152_000)],
        visits: &[(ONE, 0, None), (ONE, 61_500, Some(152_000))],
        xp: &[5],
    };
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for next in ["new process", "new session"] {
            for commit in COMMITS {
                let member = report.next_member();
                let mut old = Process::start(&db.pool, 0, commit).await;
                old.receive(member, (ONE, 0)).await;
                old.commit_backlog().await;
                let mut bot = match next {
                    "new process" => Process::connect(&db.pool, 61_000, 0, commit).await,
                    _ => {
                        old.identify(61_000).await;
                        old.pipeline.cache().clear();
                        old
                    }
                };
                for frame in BACK.frames {
                    bot.receive(member, *frame).await;
                }
                bot.commit_backlog().await;
                report
                    .check(&db.pool, BACK, format!("{commit:?}, {next}"))
                    .await;
            }
        }
        report.finish();
    })
    .await;
}

#[derive(Clone, Copy)]
enum Step {
    /// The bot stops and a new one gets READY.
    Restart(i64),
    /// The bot stops and a new one resumes its session.
    Resume,
    /// READY in the same process: RESUME was refused.
    Ready(i64),
    Resumed(i64),
    Outage(i64),
    SequenceGap,
    /// A complete server, and the channel the member is in.
    Snapshot(Option<u64>, i64),
    /// The server is still unavailable after READY.
    NoSnapshot(i64),
    /// A join, a move or a leave. The same channel again is a mute.
    Voice(Option<u64>, i64),
    Mute(Option<u64>, i64),
    ServerLeave(i64),
    /// When they joined the server, and when the frame came. Discord can send it
    /// for someone who was a member already.
    ServerJoin(Option<i64>, i64),
    /// Someone else joins. After an outage, Twilight then has a list of the
    /// server, and this member is not in it.
    SomeoneElse(i64),
}
use Step::{
    Mute, NoSnapshot, Outage, Ready, Restart, Resume, Resumed, SequenceGap, ServerJoin,
    ServerLeave, Snapshot, SomeoneElse, Voice,
};

/// The member joins at 0.
struct Unseen {
    steps: &'static [Step],
    case: Case,
    loose_ends: &'static [Frame],
}

const STAYED: Case = Case {
    name: "in the snapshot",
    frames: &[],
    visits: &[(ONE, 0, None)],
    xp: &[],
};
const RETURNED: Case = Case {
    name: "left unseen and returned",
    frames: &[],
    visits: &[(ONE, 0, None), (ONE, 345_000, Some(435_500))],
    xp: &[5],
};
/// Voice XP starts again after RESUMED, whatever the rows say.
const RESUMED: Case = Case {
    name: "resumed",
    frames: &[],
    visits: &[(ONE, 0, Some(400_500))],
    xp: &[],
};
const LEAVE: Step = Voice(None, 400_500);
const LEFT_ONE: &[Frame] = &[(ONE, 400_500)];
const BACK: Step = Voice(ONE, 345_000);
const LEAVE_AGAIN: Step = Voice(None, 435_500);
const LEFT_AGAIN: &[Frame] = &[(ONE, 435_500)];

const UNSEEN: &[Unseen] = &[
    // The member is in the snapshot. Nothing tells a member who stayed from one
    // who left and came back before it, so both get the same rows.
    Unseen {
        steps: &[Restart(330_000), Snapshot(ONE, 330_100), LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[Restart(20_000), Snapshot(ONE, 20_100), LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[
            Restart(330_000),
            Snapshot(ONE, 330_100),
            Voice(ONE, 340_000),
            LEAVE,
        ],
        case: Case {
            name: "in the snapshot, and a mute",
            ..STAYED
        },
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[
            Restart(330_000),
            Snapshot(ONE, 330_100),
            Voice(TWO, 345_000),
            LEAVE_AGAIN,
        ],
        case: Case {
            name: "in the snapshot, and moved later",
            visits: &[(ONE, 0, None), (TWO, 345_000, Some(435_500))],
            ..RETURNED
        },
        loose_ends: &[(ONE, 345_000)],
    },
    Unseen {
        steps: &[Restart(330_000), Snapshot(TWO, 330_100), LEAVE],
        case: Case {
            name: "moved unseen",
            ..STAYED
        },
        loose_ends: &[(TWO, 400_500)],
    },
    Unseen {
        steps: &[Ready(330_000), Snapshot(ONE, 330_100), LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[Outage(320_000), Snapshot(ONE, 330_100), LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[
            Voice(None, 90_500),
            Voice(ONE, 90_900),
            Restart(91_000),
            Snapshot(ONE, 91_100),
            Voice(None, 92_000),
        ],
        case: Case {
            name: "back before the snapshot, and left at once",
            visits: &[(ONE, 0, Some(90_500)), (ONE, 90_900, None)],
            ..RETURNED
        },
        loose_ends: &[(ONE, 92_000)],
    },
    Unseen {
        steps: &[Restart(330_000), Snapshot(None, 330_100), BACK, LEAVE_AGAIN],
        case: RETURNED,
        loose_ends: &[],
    },
    Unseen {
        steps: &[Ready(330_000), Snapshot(None, 330_100), BACK, LEAVE_AGAIN],
        case: RETURNED,
        loose_ends: &[],
    },
    Unseen {
        steps: &[Outage(320_000), Snapshot(None, 330_100), BACK, LEAVE_AGAIN],
        case: RETURNED,
        loose_ends: &[],
    },
    Unseen {
        steps: &[
            Restart(330_000),
            Snapshot(None, 330_100),
            BACK,
            Restart(700_000),
            Snapshot(ONE, 700_100),
            Voice(None, 800_500),
        ],
        case: Case {
            name: "left unseen, returned and still there after another restart",
            visits: &[(ONE, 0, None), (ONE, 345_000, None)],
            xp: &[],
            ..RETURNED
        },
        loose_ends: &[(ONE, 800_500)],
    },
    Unseen {
        steps: &[
            Voice(None, 90_500),
            Restart(330_000),
            Snapshot(ONE, 330_100),
            LEAVE,
        ],
        case: Case {
            name: "left, and the next join was not seen",
            visits: &[(ONE, 0, Some(90_500))],
            ..RETURNED
        },
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[Resumed(330_000), LEAVE],
        case: RESUMED,
        loose_ends: &[],
    },
    Unseen {
        steps: &[Resumed(330_000), Voice(ONE, 340_000), LEAVE],
        case: Case {
            name: "resumed, and a mute",
            ..RESUMED
        },
        loose_ends: &[],
    },
    Unseen {
        steps: &[Resumed(330_000), Resumed(340_000), LEAVE],
        case: Case {
            name: "resumed twice",
            ..RESUMED
        },
        loose_ends: &[],
    },
    Unseen {
        steps: &[Resumed(330_000), Voice(TWO, 345_000), LEAVE_AGAIN],
        case: Case {
            name: "resumed, and moved later",
            visits: &[(ONE, 0, Some(345_000)), (TWO, 345_000, Some(435_500))],
            xp: &[5],
            ..RESUMED
        },
        loose_ends: &[],
    },
    Unseen {
        steps: &[SequenceGap, Resumed(330_000), LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[Resumed(330_000), SequenceGap, LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[Resumed(330_000), SequenceGap, Snapshot(ONE, 330_100), LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[
            Resumed(330_000),
            Ready(331_000),
            Snapshot(ONE, 331_100),
            LEAVE,
        ],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[
            Resumed(330_000),
            Outage(331_000),
            Snapshot(ONE, 332_000),
            LEAVE,
        ],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    // The frame of a return and that of a mute are the same. So a process that knows no
    // channel takes it for a new visit, and one that does for a mute.
    Unseen {
        steps: &[Outage(320_000), NoSnapshot(330_100), BACK, LEAVE_AGAIN],
        case: STAYED,
        loose_ends: LEFT_AGAIN,
    },
    Unseen {
        steps: &[Ready(330_000), NoSnapshot(330_100), LEAVE],
        case: STAYED,
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[Restart(330_000), NoSnapshot(330_100), BACK, LEAVE_AGAIN],
        case: RETURNED,
        loose_ends: &[],
    },
    // Discord sends the missed frames of a resumed session before RESUMED.
    Unseen {
        steps: &[
            Resume,
            Voice(ONE, 20_100),
            Resumed(20_200),
            Ready(21_000),
            Snapshot(ONE, 21_100),
            LEAVE,
        ],
        case: Case {
            name: "muted during a resumed restart",
            ..STAYED
        },
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[Resume, Voice(None, 20_100), Resumed(20_200)],
        case: Case {
            name: "left during a resumed restart",
            ..STAYED
        },
        loose_ends: &[(ONE, 20_100)],
    },
    Unseen {
        steps: &[
            Resume,
            Voice(ONE, 20_100),
            Voice(None, 20_110),
            Voice(ONE, 20_120),
            Resumed(20_200),
            Ready(21_000),
            Snapshot(ONE, 21_100),
            LEAVE,
        ],
        case: Case {
            name: "muted, left and returned during a resumed restart",
            visits: &[(ONE, 0, None), (ONE, 20_120, None)],
            ..STAYED
        },
        loose_ends: &[(ONE, 20_110), (ONE, 400_500)],
    },
    Unseen {
        steps: &[
            Resume,
            Voice(TWO, 20_100),
            Resumed(20_200),
            Ready(21_000),
            Snapshot(TWO, 21_100),
            LEAVE,
        ],
        case: Case {
            name: "moved during a resumed restart",
            visits: &[(ONE, 0, None), (TWO, 20_100, None)],
            ..STAYED
        },
        loose_ends: &[(ONE, 20_100), (TWO, 400_500)],
    },
    Unseen {
        steps: &[Resume, Voice(TWO, 20_100), Voice(None, 110_600)],
        case: Case {
            name: "moved and left during a resumed restart",
            visits: &[(ONE, 0, None), (TWO, 20_100, Some(110_600))],
            xp: &[5],
            ..STAYED
        },
        loose_ends: &[(ONE, 20_100)],
    },
    Unseen {
        steps: &[
            Voice(None, 10_000),
            Resume,
            Voice(ONE, 20_100),
            Resumed(20_200),
            Ready(21_000),
            Snapshot(ONE, 21_100),
            LEAVE,
        ],
        case: Case {
            name: "joined again during a resumed restart",
            visits: &[(ONE, 0, Some(10_000)), (ONE, 20_100, None)],
            ..STAYED
        },
        loose_ends: LEFT_ONE,
    },
    Unseen {
        steps: &[
            Resume,
            Resumed(20_200),
            Ready(21_000),
            Snapshot(None, 21_100),
            BACK,
            LEAVE_AGAIN,
        ],
        case: RETURNED,
        loose_ends: &[],
    },
    // The old process knew that the member was not in ONE any more, but no row says so. So the
    // start of the return is lost, and the leave from TWO ends the visit in ONE.
    Unseen {
        steps: &[
            Restart(330_000),
            Snapshot(None, 330_100),
            Resume,
            BACK,
            Resumed(345_100),
            Ready(346_000),
            Snapshot(ONE, 346_100),
            LEAVE_AGAIN,
        ],
        case: Case {
            name: "left unseen and returned during a resumed restart",
            ..STAYED
        },
        loose_ends: LEFT_AGAIN,
    },
    Unseen {
        steps: &[
            Restart(330_000),
            Snapshot(TWO, 330_100),
            Resume,
            Voice(None, 345_000),
        ],
        case: Case {
            name: "moved unseen and left during a resumed restart",
            ..STAYED
        },
        loose_ends: &[(ONE, 345_000)],
    },
    Unseen {
        steps: &[Resume, Snapshot(None, 330_100), BACK, LEAVE_AGAIN],
        case: RETURNED,
        loose_ends: &[],
    },
    Unseen {
        steps: &[Resume, Ready(330_050), BACK, LEAVE_AGAIN],
        case: RETURNED,
        loose_ends: &[],
    },
];

async fn run_steps(pool: &PgPool, bot: Process, member: u64, steps: &[Step]) -> Process {
    let mut bot = bot;
    for step in steps {
        match *step {
            Restart(at_ms) => {
                bot.commit_backlog().await;
                let asked = bot.asked.take();
                bot = Process::boot(pool, bot.late_ms, bot.commit).await;
                bot.asked = asked;
                bot.identify(at_ms).await;
            }
            Resume => {
                bot.commit_backlog().await;
                bot = bot.resume(pool).await;
            }
            Ready(at_ms) => bot.identify(at_ms).await,
            Resumed(at_ms) => bot.handle(&Event::Resumed, at_ms).await,
            Outage(at_ms) => {
                bot.handle(&Event::GuildDelete(unavailable()), at_ms).await;
            }
            SequenceGap => bot.pipeline.shared_cache().break_voice_continuity(),
            Snapshot(channel, at_ms) => {
                let voice: Vec<_> = channel.map(|_| (member, channel)).into_iter().collect();
                bot.snapshot(Some(&voice), at_ms).await;
            }
            NoSnapshot(at_ms) => bot.snapshot(None, at_ms).await,
            Voice(channel, at_ms) => bot.receive(member, (channel, at_ms)).await,
            Mute(channel, at_ms) => {
                let mut muted = voice_state(member, channel);
                muted["self_mute"] = true.into();
                let muted = Box::new(serde_json::from_value(muted).unwrap());
                bot.handle(&Event::VoiceStateUpdate(muted), at_ms).await;
            }
            SomeoneElse(at_ms) => bot.receive(1, (TWO, at_ms)).await,
            ServerLeave(at_ms) => {
                let mut left = voice_state(member, None)["member"].take();
                left["guild_id"] = GUILD.into();
                let left = Event::MemberRemove(serde_json::from_value(left).unwrap());
                bot.handle(&left, at_ms).await;
            }
            ServerJoin(joined_ms, at_ms) => {
                let mut joined = voice_state(member, None)["member"].take();
                joined["guild_id"] = GUILD.into();
                let joined_at = joined_ms.map(|ms| format_iso_millis(*T0 + ms));
                joined["joined_at"] = joined_at.map(|at| at.replace('Z', "000+00:00")).into();
                let joined = Event::MemberAdd(serde_json::from_value(joined).unwrap());
                bot.handle(&joined, at_ms).await;
            }
        }
    }
    bot
}

/// Bot 0 stores what it gets. Bot 1 is connected too, but saves nothing yet. Then it takes
/// the saved session and stores what it got, and bot 0 gets nothing any more. The steps are
/// in the order in which bot 0 stores and bot 1 asks for a session.
async fn hand_over(
    pool: &PgPool,
    late: [i64; 2],
    commit: Commit,
    member: u64,
    steps: impl IntoIterator<Item = (usize, Step)>,
) -> Process {
    let mut old = Process::start(pool, late[0], commit).await;
    let mut waiting = Vec::new();
    for (bot, step) in std::iter::once((1, Ready(EARLIER))).chain(steps) {
        if bot == 0 {
            old = run_steps(pool, old, member, &[step]).await;
            old.commit_backlog().await;
        } else {
            let asked = old.store.last_rows().await.unwrap();
            let asks = matches!(step, Ready(_) | Restart(_));
            waiting.push((step, asks.then_some(asked)));
        }
    }
    drop(old);
    let mut new = Process::boot(pool, late[1], commit).await;
    for (step, asked) in waiting {
        new.asked = asked;
        new = run_steps(pool, new, member, &[step]).await;
        new.commit_backlog().await;
    }
    new
}

/// Nobody is in voice before the steps.
async fn run_in_each(
    pool: &PgPool,
    late: &[i64],
    commit: Commit,
    member: u64,
    steps: impl IntoIterator<Item = Step>,
) {
    let steps = std::iter::once(Snapshot(None, EARLIER)).chain(steps);
    match *late {
        [late] => {
            let mut bot = Process::start(pool, late, commit).await;
            for step in steps {
                bot = run_steps(pool, bot, member, &[step]).await;
                bot.commit_backlog().await;
            }
        }
        [old, new] => {
            let both = steps.flat_map(|step| [(0, step), (1, step)]);
            drop(hand_over(pool, [old, new], commit, member, both).await);
        }
        _ => unreachable!("one or two bots"),
    }
}

#[tokio::test]
async fn a_member_who_leaves_the_server_has_one_end() {
    const LEFT_SERVER: Case = Case {
        name: "",
        frames: &[],
        visits: &[(ONE, 0, Some(90_500))],
        xp: &[5],
    };
    const JOIN: Step = Voice(ONE, 0);
    const GONE: Step = ServerLeave(90_500);
    const EMPTY: Step = Voice(None, 90_501);
    const ROWS: &[Unseen] = &[
        Unseen {
            steps: &[JOIN, GONE, EMPTY],
            case: Case {
                name: "the empty channel comes after it",
                ..LEFT_SERVER
            },
            loose_ends: &[],
        },
        Unseen {
            steps: &[JOIN, Voice(None, 90_500), ServerLeave(90_501)],
            case: Case {
                name: "the empty channel comes before it",
                ..LEFT_SERVER
            },
            loose_ends: &[],
        },
        Unseen {
            steps: &[JOIN, Resumed(1_000), GONE, EMPTY],
            case: Case {
                name: "after RESUMED",
                xp: &[],
                ..LEFT_SERVER
            },
            loose_ends: &[],
        },
        Unseen {
            steps: &[JOIN, GONE, Resumed(90_500), EMPTY],
            case: Case {
                name: "RESUMED in between",
                ..LEFT_SERVER
            },
            loose_ends: &[],
        },
        Unseen {
            steps: &[
                Restart(-500),
                JOIN,
                GONE,
                SomeoneElse(90_500),
                Voice(None, 90_501),
            ],
            case: Case {
                name: "before the first list",
                ..LEFT_SERVER
            },
            loose_ends: &[],
        },
        Unseen {
            steps: &[JOIN, Restart(80_000), Snapshot(ONE, 80_100), GONE, EMPTY],
            case: Case {
                name: "the bot did not see the start",
                visits: &[(ONE, 0, None)],
                xp: &[],
                ..LEFT_SERVER
            },
            loose_ends: &[(ONE, 90_501)],
        },
        Unseen {
            steps: &[
                JOIN,
                GONE,
                EMPTY,
                ServerJoin(Some(92_000), 92_000),
                Voice(ONE, 93_000),
                Voice(None, 155_000),
            ],
            case: Case {
                name: "they joined it again",
                visits: &[(ONE, 0, Some(90_500)), (ONE, 93_000, Some(155_000))],
                xp: &[5, 5],
                ..LEFT_SERVER
            },
            loose_ends: &[],
        },
        Unseen {
            steps: &[
                JOIN,
                GONE,
                Outage(91_000),
                Snapshot(ONE, 92_000),
                Voice(None, 93_000),
            ],
            case: Case {
                name: "they were back after an outage",
                ..LEFT_SERVER
            },
            loose_ends: &[(ONE, 93_000)],
        },
        Unseen {
            steps: &[
                JOIN,
                GONE,
                Ready(91_000),
                Snapshot(ONE, 92_000),
                Voice(None, 93_000),
            ],
            case: Case {
                name: "they were back in a new session",
                ..LEFT_SERVER
            },
            loose_ends: &[(ONE, 93_000)],
        },
        Unseen {
            steps: &[JOIN, GONE, SequenceGap, Voice(None, 93_000)],
            case: Case {
                name: "a frame is missing",
                ..LEFT_SERVER
            },
            loose_ends: &[(ONE, 93_000)],
        },
    ];
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for row in ROWS {
            for commit in COMMITS {
                for late in [&[0][..], &[0, SKEW], &[SKEW, 0]] {
                    let member = report.next_member();
                    let steps = row.steps.iter().copied();
                    run_in_each(&db.pool, late, commit, member, steps).await;
                    report.loose_ends = row.loose_ends;
                    let run = format!("{commit:?}, late {late:?}");
                    report.check(&db.pool, &row.case, run).await;
                }
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn a_visit_is_measured_only_while_no_frame_can_be_missing() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for (number, unseen) in UNSEEN.iter().enumerate() {
            for commit in COMMITS {
                let member = report.next_member();
                let mut bot = Process::start(&db.pool, 0, commit).await;
                bot.snapshot(Some(&[]), EARLIER).await;
                bot.receive(member, (ONE, 0)).await;
                let mut bot = run_steps(&db.pool, bot, member, unseen.steps).await;
                bot.commit_backlog().await;
                report.loose_ends = unseen.loose_ends;
                report
                    .check(&db.pool, &unseen.case, format!("{commit:?}, row {number}"))
                    .await;
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn a_member_who_was_not_in_the_snapshot_came_back() {
    struct Back {
        join_ms: i64,
        proven: &'static [(Option<u64>, i64, Option<i64>)],
        unproven: &'static [(Option<u64>, i64, Option<i64>)],
    }
    const RETURNS: [Back; 3] = [
        Back {
            join_ms: 3_000,
            proven: &[(ONE, 0, None), (ONE, 3_000, Some(93_900))],
            unproven: &[(ONE, 0, None)],
        },
        Back {
            join_ms: 5_000,
            proven: &[(ONE, 0, None), (ONE, 5_000, Some(95_900))],
            unproven: &[(ONE, 0, None)],
        },
        Back {
            join_ms: 5_001,
            proven: &[(ONE, 0, None), (ONE, 5_001, Some(95_901))],
            unproven: &[(ONE, 0, None), (ONE, 5_001, Some(95_901))],
        },
    ];
    const GAPS: [(&str, &[Step], bool); 6] = [
        ("outage", &[Outage(1_000), Snapshot(None, 2_000)], true),
        ("new session", &[Ready(1_000), Snapshot(None, 2_000)], true),
        ("restart", &[Restart(1_000), Snapshot(None, 2_000)], true),
        (
            "elsewhere in the snapshot",
            &[Restart(1_000), Snapshot(TWO, 2_000)],
            true,
        ),
        (
            "unavailable after READY",
            &[Restart(1_000), NoSnapshot(2_000)],
            false,
        ),
        (
            "a snapshot, then unavailable",
            &[Restart(1_000), Snapshot(None, 1_500), Outage(2_000)],
            true,
        ),
    ];
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for Back {
            join_ms,
            proven,
            unproven,
        } in RETURNS
        {
            for (gap, steps, is_proof) in GAPS {
                for commit in COMMITS {
                    // Exactly at the skew, two bots without proof cannot agree.
                    for bots in 1..=1 + usize::from(is_proof) {
                        let member = report.next_member();
                        let back = [Voice(ONE, join_ms), Voice(None, join_ms + 90_900)];
                        let steps = [Voice(ONE, 0)].iter().chain(steps).copied().chain(back);
                        run_in_each(&db.pool, &[0, SKEW][..bots], commit, member, steps).await;
                        let case = Case {
                            name: "back within seconds",
                            frames: &[],
                            visits: if is_proof { proven } else { unproven },
                            xp: &[5],
                        };
                        report.loose_ends = match (gap, join_ms) {
                            ("elsewhere in the snapshot", 3_000) => &[(TWO, 3_000)],
                            ("elsewhere in the snapshot", 5_000) => &[(TWO, 5_000)],
                            ("elsewhere in the snapshot", _) => &[(TWO, 5_001)],
                            (_, 3_000) if !is_proof => &[(ONE, 93_900)],
                            (_, 5_000) if !is_proof => &[(ONE, 95_900)],
                            _ => &[],
                        };
                        let run = format!("{commit:?}, {gap}, back at {join_ms}, {bots} bots");
                        report.check(&db.pool, &case, run).await;
                    }
                }
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn a_restart_that_gets_a_frame_again_stores_each_visit_once() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for case in CASES {
            for commit in COMMITS {
                for last in 0..case.frames.len() {
                    let member = report.next_member();
                    let mut old = Process::start(&db.pool, 0, commit).await;
                    for frame in &case.frames[..=last] {
                        old.receive(member, *frame).await;
                    }
                    old.commit_backlog().await;
                    drop(old);

                    let (channel, at_ms) = case.frames[last];
                    let next = case.frames.get(last + 1).map_or(i64::MAX, |frame| frame.1);
                    let again = at_ms + 3_000.min((next - at_ms) / 2);
                    let mut new = Process::connect(&db.pool, again, 0, commit).await;
                    new.receive(member, (channel, again)).await;
                    for frame in &case.frames[last + 1..] {
                        new.receive(member, *frame).await;
                    }
                    new.commit_backlog().await;
                    let run = format!("{}, {commit:?}, restart after {last}", case.name);
                    let mut expected = Expected {
                        visits: case.visits.to_vec(),
                        loose_ends: vec![],
                        seconds: None,
                    };
                    for (room, from, to) in &mut expected.visits {
                        if (*room, *from) == case.frames[last] {
                            expected.loose_ends.extend(to.take().map(|to| (*room, to)));
                        }
                    }
                    report
                        .check_tables(&db.pool, &[expected.clone(), expected], case.xp, run)
                        .await;
                }
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn an_old_leave_does_not_make_the_next_join_a_return() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for commit in COMMITS {
            let member = report.next_member();
            let mut old = Process::start(&db.pool, 0, commit).await;
            old.snapshot(Some(&[]), EARLIER).await;
            old.commit_backlog().await;
            // So long ago that only `community_facts` gets the join from the old one.
            let mut new = Process::connect(&db.pool, -9_000, 0, commit).await;
            new.snapshot(Some(&[]), -8_900).await;
            new.commit_backlog().await;
            old.receive(member, (ONE, 0)).await;
            old.commit_backlog().await;

            let mut new = new.resume(&db.pool).await;
            for frame in [(None, 1_000), (ONE, 1_001), (None, 62_001)] {
                new.receive(member, frame).await;
            }
            new.commit_backlog().await;
            let [facts, events] = [0, 1_001].map(|from| Expected {
                visits: vec![(ONE, from, Some(62_001))],
                loose_ends: vec![],
                seconds: Some(61),
            });
            let run = format!("{commit:?}");
            report
                .check_tables(&db.pool, &[facts, events], &[5], run)
                .await;
        }
        report.finish();
    })
    .await;
}

/// Discord sends the same frame for a mute and for a return after a leave that no bot got.
#[tokio::test]
async fn a_first_frame_can_be_a_mute_or_a_return() {
    const RETURN: Step = Voice(ONE, 3_000);
    const MUTED: Step = Mute(ONE, 3_000);
    const LIST: Step = Snapshot(ONE, 3_100);
    const ONE_VISIT: OneTable = (&[(ONE, 0, None)], &[(ONE, 64_000)]);
    const TWO_VISITS: OneTable = (&[(ONE, 0, None), (ONE, 3_000, Some(64_000))], &[]);
    // XP needs a start that the process saw. The same process still knows the channel
    // from its session before, so there that frame starts nothing.
    type Case = (
        &'static str,
        [Step; 2],
        OneTable,
        Verdict,
        [&'static [i64]; 2],
    );
    let cases: &[Case] = &[
        (
            "a return",
            [RETURN, LIST],
            ONE_VISIT,
            Verdict::Unclear,
            [&[5], &[]],
        ),
        (
            "a mute",
            [MUTED, LIST],
            ONE_VISIT,
            Verdict::Unclear,
            [&[5], &[]],
        ),
        (
            "a return after the list",
            [Snapshot(None, 1_100), RETURN],
            TWO_VISITS,
            Verdict::AllSaved,
            [&[5], &[5]],
        ),
        (
            "a mute after the list",
            [Snapshot(ONE, 1_100), MUTED],
            ONE_VISIT,
            Verdict::AllSaved,
            [&[], &[]],
        ),
    ];
    with_db(async |db| {
        let mut report = Report::new(0);
        for (name, steps, (visits, loose_ends), verdict, earned) in cases {
            for (session, xp) in [Restart(1_000), Ready(1_000)].into_iter().zip(earned) {
                for commit in COMMITS {
                    let member = report.next_member();
                    let mut bot = Process::start(&db.pool, 0, commit).await;
                    let before = [Snapshot(None, EARLIER), Voice(ONE, 0), session];
                    for step in before.iter().chain(steps).chain(&[Voice(None, 64_000)]) {
                        bot = run_steps(&db.pool, bot, member, &[*step]).await;
                        bot.commit_backlog().await;
                    }
                    let expected = Expected {
                        visits: visits.to_vec(),
                        loose_ends: loose_ends.to_vec(),
                        seconds: None,
                    };
                    let is_new = matches!(session, Restart(_));
                    let run = format!("{name}, {commit:?}, new process {is_new}");
                    report
                        .check_tables(&db.pool, &[expected.clone(), expected], xp, run.clone())
                        .await;
                    let saved = saved_rows(&db.pool, member).await;
                    let found = bot.verdict(&saved);
                    if found != *verdict {
                        report.wrong.push(format!("{run}: {found:?}"));
                    }
                    for lost in saved.iter().filter(|row| row.at_ms > *T0 + 1_000) {
                        let mut rest = saved.clone();
                        rest.retain(|row| row != lost);
                        if bot.verdict(&rest) == Verdict::AllSaved {
                            report
                                .wrong
                                .push(format!("{run}: all saved, without {lost:?}"));
                        }
                    }
                }
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn an_end_that_the_old_process_stored_is_not_stored_again() {
    const STEPS: &[(usize, Step)] = &[
        (1, Snapshot(None, EARLIER)),
        (1, Voice(ONE, 0)),
        (0, Snapshot(ONE, 1_000)),
        (0, Voice(None, 3_000)),
        (1, Voice(None, 3_000)),
    ];
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for commit in COMMITS {
            for late in [[0, SKEW], [SKEW, 0]] {
                let member = report.next_member();
                hand_over(&db.pool, late, commit, member, STEPS.iter().copied()).await;
                let facts = Expected {
                    visits: vec![(ONE, 0, Some(3_000))],
                    loose_ends: vec![],
                    seconds: None,
                };
                let events = Expected {
                    visits: vec![(ONE, 0, None)],
                    loose_ends: vec![(ONE, 3_000)],
                    seconds: None,
                };
                let run = format!("{commit:?}, late {late:?}");
                report
                    .check_tables(&db.pool, &[facts, events], &[], run)
                    .await;
            }
        }
        report.finish();
    })
    .await;
}

/// The old process knows the member only from its list, and stamps the leave after the
/// return that the new one saw.
#[tokio::test]
async fn a_return_after_an_end_without_a_start_is_kept() {
    const FRAMES: [Frame; 3] = [(None, 1_500), (ONE, 1_700), (None, 4_000)];
    with_db(async |db| {
        let mut report = Report::new(LATE);
        for commit in COMMITS {
            for by_old in 1..=FRAMES.len() {
                let mut steps = vec![
                    (1, Snapshot(None, EARLIER)),
                    (1, Voice(ONE, 0)),
                    (0, Snapshot(ONE, 1_000)),
                ];
                for (index, (channel, at_ms)) in FRAMES.into_iter().enumerate() {
                    if index < by_old {
                        steps.push((0, Voice(channel, at_ms)));
                    }
                    steps.push((1, Voice(channel, at_ms)));
                }
                let member = report.next_member();
                hand_over(&db.pool, [LATE, 0], commit, member, steps).await;
                let returned = (ONE, 1_700, Some(4_000));
                let facts = Expected {
                    visits: vec![(ONE, 0, Some(1_500)), returned],
                    loose_ends: vec![],
                    seconds: None,
                };
                let events = Expected {
                    visits: vec![(ONE, 0, None), returned],
                    loose_ends: vec![(ONE, 1_500)],
                    seconds: None,
                };
                let run = format!("{commit:?}, the old process saved {by_old}");
                report
                    .check_tables(&db.pool, &[facts, events], &[], run)
                    .await;
            }
        }
        report.finish();
    })
    .await;
}

/// To measure an end is a write like any other, so not for a member who opted out.
#[tokio::test]
async fn a_stored_end_stays_as_it_is_without_consent() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        for commit in COMMITS {
            let member = report.next_member();
            let mut old = Process::start(&db.pool, 0, commit).await;
            old.snapshot(Some(&[]), EARLIER).await;
            old.receive(member, (ONE, 0)).await;
            old.commit_backlog().await;
            let mut new = Process::connect(&db.pool, 80_000, SKEW, commit).await;
            new.snapshot(Some(&[(member, ONE)]), 80_100).await;
            new.receive(member, (None, 90_500)).await;
            new.commit_backlog().await;
            sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
                .bind(GUILD)
                .bind(member.to_string())
                .execute(&db.pool)
                .await
                .unwrap();
            let before = stored(&db.pool, member, "community_facts").await;
            assert_eq!(before.len(), 2);
            old.receive(member, (None, 90_500)).await;
            old.commit_backlog().await;
            let after = stored(&db.pool, member, "community_facts").await;
            assert_eq!(after, before, "{commit:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn independent_snapshot_between_leaves() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        let mut wrong = vec![];
        for commit in COMMITS {
            for gap in [5_001, 5_000, 3_000] {
                let member = report.next_member();
                let bot = Process::start(&db.pool, 0, commit).await;
                let mut bot = run_steps(
                    &db.pool,
                    bot,
                    member,
                    &[
                        Snapshot(None, -50_000),
                        Voice(ONE, 0),
                        Voice(None, 60_000),
                        Outage(60_500),
                        Snapshot(ONE, 62_000),
                        Voice(None, 60_000 + gap),
                    ],
                )
                .await;
                bot.commit_backlog().await;
                for table in ["events", "community_facts"] {
                    let ends: Vec<_> = rows(&db.pool, member, table)
                        .await
                        .into_iter()
                        .filter(|r| !r.is_start)
                        .map(|r| r.at_ms)
                        .collect();
                    if ends != [60_000, 60_000 + gap] {
                        wrong.push(format!("{commit:?} {table} gap {gap} saw {ends:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    })
    .await;
}

const LEFT_TWICE: &[Unseen] = &[
    Unseen {
        steps: &[
            Voice(None, 60_000),
            Outage(60_500),
            Snapshot(ONE, 62_000),
            Voice(None, 63_000),
        ],
        case: Case {
            name: "left, returned in an outage and left",
            visits: &[(ONE, 0, Some(60_000))],
            xp: &[5],
            ..STAYED
        },
        loose_ends: &[(ONE, 63_000)],
    },
    Unseen {
        steps: &[
            Voice(TWO, 60_000),
            Outage(60_500),
            Snapshot(ONE, 62_000),
            Voice(None, 65_000),
        ],
        case: Case {
            name: "moved, returned in an outage and left",
            visits: &[(ONE, 0, Some(60_000)), (TWO, 60_000, None)],
            xp: &[5],
            ..STAYED
        },
        loose_ends: &[(ONE, 65_000)],
    },
    Unseen {
        steps: &[
            Voice(None, 60_000),
            Outage(60_100),
            Snapshot(ONE, 61_000),
            Voice(None, 61_500),
            Outage(61_600),
            Snapshot(ONE, 62_500),
            Voice(None, 63_000),
        ],
        case: Case {
            name: "returned in two outages",
            visits: &[(ONE, 0, Some(60_000))],
            xp: &[5],
            ..STAYED
        },
        loose_ends: &[(ONE, 61_500), (ONE, 63_000)],
    },
    Unseen {
        steps: &[
            Voice(None, 60_000),
            Voice(ONE, 61_000),
            Ready(61_500),
            Voice(None, 63_000),
        ],
        case: Case {
            name: "left, returned, new session and left",
            visits: &[(ONE, 0, Some(60_000)), (ONE, 61_000, None)],
            xp: &[5],
            ..STAYED
        },
        loose_ends: &[(ONE, 63_000)],
    },
    Unseen {
        steps: &[
            Restart(30_000),
            Snapshot(ONE, 30_100),
            Voice(None, 60_000),
            Outage(60_500),
            Snapshot(ONE, 62_000),
            Voice(None, 63_000),
        ],
        case: STAYED,
        loose_ends: &[(ONE, 60_000), (ONE, 63_000)],
    },
    Unseen {
        steps: &[
            Ready(500),
            Voice(None, 2_000),
            Voice(ONE, 3_000),
            Ready(3_500),
            Voice(None, 5_000),
        ],
        case: Case {
            name: "two short visits with a new session in each",
            visits: &[(ONE, 0, None), (ONE, 3_000, None)],
            ..STAYED
        },
        loose_ends: &[(ONE, 2_000), (ONE, 5_000)],
    },
    Unseen {
        steps: &[
            Ready(400),
            Snapshot(TWO, 500),
            Ready(600),
            Voice(ONE, 3_000),
            Voice(None, 4_500),
        ],
        case: ELSEWHERE,
        loose_ends: &[(TWO, 3_000)],
    },
    Unseen {
        steps: &[
            Ready(400),
            Snapshot(TWO, 500),
            Ready(600),
            NoSnapshot(700),
            Voice(ONE, 3_000),
            Voice(None, 4_500),
        ],
        case: ELSEWHERE,
        loose_ends: &[(TWO, 3_000)],
    },
    Unseen {
        steps: &[
            Ready(400),
            Snapshot(TWO, 500),
            Outage(600),
            Voice(ONE, 3_000),
            Voice(None, 4_500),
        ],
        case: ELSEWHERE,
        loose_ends: &[(TWO, 3_000)],
    },
];
const ELSEWHERE: Case = Case {
    name: "elsewhere in the snapshot, then a gap, then back",
    visits: &[(ONE, 0, None), (ONE, 3_000, Some(4_500))],
    ..STAYED
};

#[tokio::test]
async fn what_a_bot_saw_itself_is_in_order() {
    with_db(async |db| {
        let mut report = Report::new(LATE);
        for (number, unseen) in LEFT_TWICE.iter().enumerate() {
            for commit in COMMITS {
                for late in [&[0][..], &[0, SKEW], &[SKEW, 0], &[0, LATE], &[LATE, 0]] {
                    let member = report.next_member();
                    let steps = [Voice(ONE, 0)].iter().chain(unseen.steps).copied();
                    run_in_each(&db.pool, late, commit, member, steps).await;
                    report.loose_ends = unseen.loose_ends;
                    let run = format!("{commit:?}, late {late:?}, row {number}");
                    report.check(&db.pool, &unseen.case, run).await;
                }
            }
        }
        report.finish();
    })
    .await;
}

/// A leave is stored at 60 s. A bot has the member in its list at 62 s and then sees a
/// leave. The steps are in the order of [`hand_over`], whatever the clocks say.
struct Competing {
    name: &'static str,
    /// Before the last leave.
    steps: &'static [(usize, Step)],
    /// The stored leaves before that.
    before: &'static [i64],
    /// Whether that is another leave.
    is_left_again: bool,
}

const COMPETING: &[Competing] = &[
    Competing {
        name: "the bot was connected before the leave",
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: false,
    },
    Competing {
        name: "a new process connects after the leave is stored",
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Restart(60_500)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
    Competing {
        name: "a new session of a running process",
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Ready(60_500)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
    Competing {
        name: "a new session of a running process, without a list",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Ready(60_500)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
    Competing {
        name: "a new process sees them back, then gets a new session",
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Restart(60_500)),
            (1, Voice(ONE, 62_000)),
            (1, Ready(62_500)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
    // Both could be true, and nothing that this bot can read says which.
    Competing {
        name: "a new process connects just before the leave is stored",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(60_500)),
            (0, Voice(None, 60_000)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: false,
    },
    Competing {
        name: "the session goes on after a lost connection",
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Outage(60_500)),
            (1, Snapshot(ONE, 62_000)),
            (1, Resumed(62_100)),
        ],
        before: &[60_000],
        is_left_again: false,
    },
    Competing {
        name: "a new process resumes the session",
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Resume),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
    Competing {
        name: "a new process resumes the session, then gets a new one",
        steps: &[
            (0, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Resume),
            (1, Resumed(60_400)),
            (1, Ready(60_500)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
    Competing {
        name: "the bot saw the leave before the stored one",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Voice(ONE, 0)),
            (0, Voice(None, 57_000)),
            (1, Voice(None, 57_000)),
            (1, Outage(57_500)),
            (0, Voice(ONE, 58_000)),
            (0, Voice(None, 60_000)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[57_000, 60_000],
        is_left_again: false,
    },
    Competing {
        name: "the bot saw the stored leave before its first list",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(59_000)),
            (0, Voice(None, 60_000)),
            (1, Voice(None, 60_300)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
    Competing {
        name: "the bot saw the stored leave itself",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Voice(ONE, 0)),
            (0, Voice(None, 60_000)),
            (1, Voice(None, 60_000)),
            (1, Outage(60_500)),
            (1, Snapshot(ONE, 62_000)),
        ],
        before: &[60_000],
        is_left_again: true,
    },
];

#[tokio::test]
async fn a_leave_is_a_copy_only_of_one_stored_after_the_session_began() {
    with_db(async |db| {
        let mut wrong = Vec::new();
        let mut report = Report::new(SKEW);
        for commit in COMMITS {
            for again_ms in [63_000, 65_000] {
                for competing in COMPETING {
                    let member = report.next_member();
                    let nobody = Snapshot(None, EARLIER);
                    let steps = [(0, nobody), (1, nobody)].into_iter();
                    let steps = steps.chain(competing.steps.iter().copied());
                    let steps = steps.chain([(1, Voice(None, again_ms))]);
                    hand_over(&db.pool, [0, 0], commit, member, steps).await;
                    let again = competing.is_left_again.then_some(again_ms);
                    let ends: Vec<_> = competing.before.iter().copied().chain(again).collect();
                    for table in ["events", "community_facts"] {
                        let rows = rows(&db.pool, member, table).await;
                        let stored = rows.iter().filter(|row| !row.is_start);
                        let stored: Vec<_> = stored.map(|row| row.at_ms).collect();
                        if stored != ends {
                            wrong.push(format!(
                                "{commit:?} {table}, {}: {stored:?}, not {ends:?}",
                                competing.name
                            ));
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    })
    .await;
}

#[tokio::test]
async fn a_new_session_needs_no_equal_clocks() {
    struct Next {
        /// Whether the first bot saw the join at 0, or had the member in its list.
        saw_join: bool,
        /// The next bot connects 0.5 s after this leave.
        left_ms: i64,
        /// Where its list has the member. It gets none before the frames if this
        /// is empty.
        list: &'static [Option<u64>],
        frames: &'static [Frame],
        case: Case,
        loose_ends: &'static [Frame],
    }
    const NEXT: [Next; 5] = [
        Next {
            saw_join: true,
            left_ms: 60_000,
            list: &[ONE],
            frames: &[(None, 63_100)],
            case: Case {
                name: "back in the list, and left again",
                frames: &[],
                visits: &[(ONE, 0, Some(60_000))],
                xp: &[5],
            },
            loose_ends: &[(ONE, 63_100)],
        },
        Next {
            saw_join: true,
            left_ms: 2_000,
            list: &[None],
            frames: &[(ONE, 3_500), (None, 9_100)],
            case: Case {
                name: "not in the list, back and left again",
                frames: &[],
                visits: &[(ONE, 0, Some(2_000)), (ONE, 3_500, Some(9_100))],
                xp: &[],
            },
            loose_ends: &[],
        },
        Next {
            saw_join: false,
            left_ms: 2_000,
            list: &[None],
            frames: &[(ONE, 3_500), (None, 6_500)],
            case: Case {
                name: "back and left again, after an end without a start",
                frames: &[],
                visits: &[(ONE, 3_500, Some(6_500))],
                xp: &[],
            },
            loose_ends: &[(ONE, 2_000)],
        },
        Next {
            saw_join: true,
            left_ms: 2_000,
            list: &[],
            frames: &[(ONE, 3_500), (None, 9_100)],
            case: Case {
                name: "back and left again before the list",
                frames: &[],
                visits: &[(ONE, 0, Some(2_000)), (ONE, 3_500, Some(9_100))],
                xp: &[],
            },
            loose_ends: &[],
        },
        Next {
            saw_join: false,
            left_ms: 2_000,
            list: &[],
            frames: &[(ONE, 3_500), (None, 6_500)],
            case: Case {
                name: "the same after an end without a start",
                frames: &[],
                visits: &[(ONE, 3_500, Some(6_500))],
                xp: &[],
            },
            loose_ends: &[(ONE, 2_000)],
        },
    ];
    with_db(async |db| {
        // `check` allows this much between a stamp and the real time.
        let mut report = Report::new(4_000);
        for next in &NEXT {
            for commit in COMMITS {
                for late_ms in [-4_000, -300, 0, 7, 300, 4_000] {
                    let member = report.next_member();
                    let mut old = Process::start(&db.pool, late_ms, commit).await;
                    if next.saw_join {
                        old.snapshot(Some(&[]), EARLIER).await;
                        old.receive(member, (ONE, 0)).await;
                    } else {
                        old.snapshot(Some(&[(member, ONE)]), EARLIER).await;
                    }
                    old.receive(member, (None, next.left_ms)).await;
                    old.commit_backlog().await;
                    let asked_ms = next.left_ms + 500;
                    let mut new = Process::connect(&db.pool, asked_ms, 0, commit).await;
                    for channel in next.list {
                        let list = channel.map(|channel| (member, Some(channel)));
                        new.snapshot(Some(list.as_slice()), asked_ms + 500).await;
                    }
                    for frame in next.frames {
                        new.receive(member, *frame).await;
                    }
                    new.commit_backlog().await;
                    report.loose_ends = next.loose_ends;
                    let run = format!("{commit:?}, the first bot {late_ms} ms late");
                    report.check(&db.pool, &next.case, run).await;
                }
            }
        }
        report.finish();
    })
    .await;
}

/// Another bot in voice has rows in `community_facts` only.
#[tokio::test]
async fn a_new_session_keeps_the_leaves_of_another_bot() {
    let frame = |member, channel| {
        let mut state = voice_state(member, channel);
        state["member"]["user"]["bot"] = true.into();
        Event::VoiceStateUpdate(Box::new(serde_json::from_value(state).unwrap()))
    };
    with_db(async |db| {
        for (number, commit) in (0..).zip(COMMITS) {
            let member = 1_000 + number;
            let mut old = Process::start(&db.pool, 0, commit).await;
            old.snapshot(Some(&[]), EARLIER).await;
            for (channel, at_ms) in [(ONE, 0), (None, 800)] {
                old.handle(&frame(member, channel), at_ms).await;
            }
            old.commit_backlog().await;
            let mut new = Process::connect(&db.pool, 1_000, 0, commit).await;
            for (channel, at_ms) in [(ONE, 4_200), (TWO, 4_600), (None, 5_000)] {
                new.handle(&frame(member, channel), at_ms).await;
            }
            new.commit_backlog().await;
            let facts = rows(&db.pool, member, "community_facts").await;
            let ends = facts.iter().filter(|row| !row.is_start);
            let ends: Vec<_> = ends.map(|row| (row.channel.as_str(), row.at_ms)).collect();
            let left = [
                ("channel:5001", 800),
                ("channel:5001", 4_600),
                ("channel:5002", 5_000),
            ];
            assert_eq!(ends, left, "{commit:?}");
        }
    })
    .await;
}

/// Bot 0 stores a visit that starts at 0, and stops. Then bot 1 gets a frame with the member
/// in that channel, 3 or 5 s after that start, and a leave 61 s later. The steps are in the
/// order of [`hand_over`].
struct Between {
    name: &'static str,
    steps: &'static [(usize, Step)],
    /// All that is stored before the frame, also in other channels.
    before: &'static [(Option<u64>, i64, Option<i64>)],
    /// The channels that they left for the return, of a visit without a start.
    loose_ends: &'static [Option<u64>],
    is_return: bool,
    /// Bot 1 saw them elsewhere before, so the frame is no mute.
    is_join: bool,
    /// Bot 1 asked for its session after bot 0 stored the start.
    asked_after: bool,
}

const OPEN: &[(Option<u64>, i64, Option<i64>)] = &[(ONE, 0, None)];
const MONTHS_AGO: i64 = -90 * 24 * 60 * 60 * 1_000;
const RETURN: Between = Between {
    name: "",
    steps: &[],
    before: OPEN,
    loose_ends: &[],
    is_return: true,
    is_join: true,
    asked_after: true,
};
const MUTE: Between = Between {
    is_return: false,
    is_join: false,
    asked_after: false,
    ..RETURN
};
const BETWEEN: &[Between] = &[
    Between {
        name: "in no channel",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, Voice(None, 1_000)),
        ],
        ..RETURN
    },
    Between {
        name: "in no channel, after a visit that ended just before",
        steps: &[
            (0, Voice(ONE, -3_000)),
            (0, Voice(None, -1_000)),
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, Voice(None, 1_000)),
        ],
        before: &[(ONE, -3_000, Some(-1_000)), (ONE, 0, None)],
        ..RETURN
    },
    Between {
        name: "in no channel, then a new session",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, Voice(None, 1_000)),
            (1, Ready(1_500)),
            (1, NoSnapshot(1_600)),
        ],
        ..RETURN
    },
    Between {
        name: "in no channel, twice",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, Voice(None, 1_000)),
            (1, Voice(None, 1_100)),
        ],
        ..RETURN
    },
    Between {
        name: "in another channel",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, Voice(TWO, 1_000)),
            (1, Voice(None, 1_200)),
        ],
        before: &[(ONE, 0, None), (TWO, 1_000, Some(1_200))],
        ..RETURN
    },
    Between {
        name: "not on the server any more",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, ServerLeave(1_000)),
        ],
        ..RETURN
    },
    Between {
        name: "not on the server any more, then two old server joins",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, ServerLeave(1_000)),
            (1, ServerJoin(None, 1_100)),
            (1, ServerJoin(Some(MONTHS_AGO), 1_200)),
        ],
        ..RETURN
    },
    Between {
        name: "in no channel, then an old server join",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, Voice(None, 1_000)),
            (1, ServerJoin(Some(MONTHS_AGO), 1_100)),
        ],
        ..RETURN
    },
    Between {
        name: "on the server again",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, ServerJoin(Some(900), 1_000)),
        ],
        ..RETURN
    },
    Between {
        name: "in another channel, where bot 1 saw them last",
        steps: &[
            (0, Voice(TWO, -60_000)),
            (1, Voice(TWO, -60_000)),
            (0, Voice(ONE, 0)),
            (1, Ready(500)),
            (1, Voice(TWO, 1_000)),
        ],
        before: &[(TWO, -60_000, Some(0)), (ONE, 0, None)],
        loose_ends: &[TWO],
        ..RETURN
    },
    Between {
        name: "in no channel, and bot 0 stores late",
        steps: &[
            (1, Restart(100)),
            (0, Voice(ONE, 0)),
            (1, Voice(None, 1_000)),
        ],
        asked_after: false,
        ..RETURN
    },
    Between {
        name: "in no channel, and bot 1 missed the join",
        steps: &[
            (1, Snapshot(None, -30_000)),
            (0, Voice(ONE, 0)),
            (1, Voice(None, 1_000)),
        ],
        asked_after: false,
        ..RETURN
    },
    Between {
        name: "in no channel, and bot 0 stores a move late",
        steps: &[
            (0, Voice(CREATOR, -400)),
            (1, Restart(100)),
            (0, Voice(ONE, 0)),
            (1, Voice(None, 1_000)),
        ],
        before: &[(CREATOR, -400, Some(0)), (ONE, 0, None)],
        asked_after: false,
        ..RETURN
    },
    Between {
        name: "late, after a leave from the same channel",
        steps: &[
            (0, Voice(ONE, -60_000)),
            (1, Restart(-10_000)),
            (0, Voice(None, -1_000)),
            (0, Voice(ONE, 0)),
            (1, Voice(None, 1_000)),
        ],
        before: &[(ONE, -60_000, Some(-1_000)), (ONE, 0, None)],
        is_join: true,
        ..MUTE
    },
    Between {
        name: "late, after a leave from another channel",
        steps: &[
            (0, Voice(TWO, -60_000)),
            (1, Restart(-10_000)),
            (0, Voice(None, -3_900)),
            (0, Voice(ONE, 0)),
            (1, Voice(None, 1_000)),
        ],
        before: &[(TWO, -60_000, Some(-3_900)), (ONE, 0, None)],
        is_join: true,
        ..MUTE
    },
    Between {
        name: "a repeat of a leave that both bots saw",
        steps: &[
            (0, Voice(ONE, -70_000)),
            (1, Voice(ONE, -70_000)),
            (0, Voice(None, -100)),
            (0, Voice(ONE, 0)),
            (1, Voice(None, 200)),
            (1, Voice(None, 201)),
        ],
        before: &[(ONE, -70_000, Some(-100)), (ONE, 0, None)],
        is_join: true,
        ..MUTE
    },
    Between {
        name: "an old server join",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, ServerJoin(Some(MONTHS_AGO), 1_000)),
        ],
        ..MUTE
    },
    Between {
        name: "a server join without a time",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, ServerJoin(None, 1_000)),
        ],
        ..MUTE
    },
    Between {
        name: "a server join from just before that visit",
        steps: &[
            (0, ServerJoin(Some(-900), -800)),
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, ServerJoin(Some(-900), 1_000)),
        ],
        ..MUTE
    },
    Between {
        name: "a server join that both bots got before that visit",
        steps: &[
            (1, Restart(-2_000)),
            (0, ServerJoin(Some(-900), -800)),
            (1, ServerJoin(Some(-900), -700)),
            (0, Voice(ONE, 0)),
        ],
        is_join: true,
        ..MUTE
    },
    Between {
        name: "nothing",
        steps: &[(0, Voice(ONE, 0)), (1, Restart(500))],
        ..MUTE
    },
    Between {
        name: "an unavailable server",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, NoSnapshot(600)),
            (1, Outage(1_000)),
        ],
        ..MUTE
    },
    Between {
        name: "in that channel in the list, then an outage",
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Restart(500)),
            (1, Snapshot(ONE, 600)),
            (1, Outage(700)),
            (1, SomeoneElse(800)),
        ],
        ..MUTE
    },
    Between {
        name: "a move that bot 1 missed",
        steps: &[
            (0, Voice(TWO, -60_000)),
            (1, Voice(TWO, -60_000)),
            (0, Voice(ONE, 0)),
            (1, Ready(500)),
        ],
        before: &[(TWO, -60_000, Some(0)), (ONE, 0, None)],
        ..MUTE
    },
];

#[tokio::test]
async fn a_member_who_was_seen_elsewhere_came_back() {
    seen_elsewhere(Commit::Dispatch).await;
}

#[tokio::test]
async fn a_member_who_was_seen_elsewhere_came_back_in_a_group() {
    seen_elsewhere(Commit::Group).await;
}

#[tokio::test]
async fn a_member_who_was_seen_elsewhere_came_back_in_a_backlog() {
    seen_elsewhere(Commit::Backlog).await;
}

async fn seen_elsewhere(commit: Commit) {
    with_db(async |db| {
        let mut wrong = Vec::new();
        let mut report = Report::new(SKEW);
        for between in BETWEEN {
            let clocks: &[i64] = if between.asked_after {
                &[0, -4_000, 4_000]
            } else {
                &[0]
            };
            for (late_ms, back_ms) in
                (clocks.iter()).flat_map(|late| [3_000, 5_000].map(|back_ms| (*late, back_ms)))
            {
                let member = report.next_member();
                let left_ms = back_ms + 61_000;
                let steps = between.steps.iter().copied();
                let steps = steps.chain([(1, Voice(ONE, back_ms)), (1, Voice(None, left_ms))]);
                hand_over(&db.pool, [late_ms, 0], commit, member, steps).await;

                // Only bot 0 has another clock. What it stored came before 500 ms.
                let late = |at_ms| if at_ms < 500 { at_ms + late_ms } else { at_ms };
                let mut visits: Vec<_> = (between.before.iter())
                    .map(|(channel, from, to)| (channel.unwrap(), late(*from), to.map(late)))
                    .collect();
                if between.is_return {
                    visits.push((ONE.unwrap(), back_ms, Some(left_ms)));
                } else if between.is_join {
                    visits.last_mut().unwrap().2 = Some(left_ms);
                }
                visits.sort_unstable_by_key(|(_, from, _)| *from);
                let sources = between.loose_ends.iter();
                let sources = sources.map(|channel| format!("channel:{}", channel.unwrap()));
                let sources: Vec<_> = sources.collect();
                let mut loose_ends: Vec<_> = sources.iter().map(|s| (&**s, back_ms)).collect();
                if !between.is_join {
                    loose_ends.push(("channel:5001", left_ms));
                }
                let run = format!(
                    "{}, {commit:?}, back at {back_ms}, clock {late_ms}",
                    between.name
                );
                for table in ["events", "community_facts"] {
                    let (starts, mut ends): (Vec<_>, Vec<_>) = rows(&db.pool, member, table)
                        .await
                        .into_iter()
                        .partition(|row| row.is_start);
                    let mut stored = Vec::new();
                    for start in starts {
                        let end = ends.iter().position(|end| {
                            let metadata = end.metadata.as_ref().unwrap();
                            let is_last = end.at_ms == left_ms;
                            let from = if is_last { back_ms } else { start.at_ms };
                            end.channel == start.channel
                                && metadata["startedAt"] == format_iso_millis(*T0 + start.at_ms)
                                && metadata["durationSeconds"] == (end.at_ms - from) / 1_000
                        });
                        let end = end.map(|index| ends.remove(index).at_ms);
                        let channel = start.channel.strip_prefix("channel:").unwrap();
                        stored.push((channel.parse().unwrap(), start.at_ms, end));
                    }
                    stored.sort_unstable_by_key(|(_, from, _)| *from);
                    let ends: Vec<_> = ends.iter().map(|end| (&*end.channel, end.at_ms)).collect();
                    if stored != visits || ends != loose_ends {
                        wrong.push(format!(
                            "{run}, {table}: {stored:?} and {ends:?}, not {visits:?}"
                        ));
                    }
                }
                let xp: Vec<i64> = sqlx::query_scalar(
                    "SELECT xp::bigint FROM xp_awards WHERE member_id = $1 AND source = 'voice'",
                )
                .bind(member.to_string())
                .fetch_all(&db.pool)
                .await
                .unwrap();
                let before = between.before.iter();
                let minutes =
                    before.filter(|(_, from, to)| to.is_some_and(|to| to - from >= 60_000));
                let earned = vec![5; 1 + minutes.count()];
                if xp != earned {
                    wrong.push(format!("{run}: xp {xp:?}, not {earned:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    })
    .await;
}

#[tokio::test]
async fn a_bot_that_stores_late_keeps_the_start_of_a_return() {
    const STEPS: &[(usize, Step)] = &[
        (0, Voice(ONE, 0)),
        (1, Voice(ONE, 0)),
        (1, Ready(1_200)),
        (0, Outage(2_000)),
        (0, Snapshot(ONE, 6_000)),
        (0, Voice(None, 8_300)),
        (1, Snapshot(ONE, 2_700)),
        (1, Voice(None, 3_000)),
        (1, Voice(ONE, 3_400)),
    ];
    with_db(async |db| {
        let mut wrong = Vec::new();
        let mut report = Report::new(SKEW);
        for commit in COMMITS {
            let member = report.next_member();
            let nobody = Snapshot(None, EARLIER);
            let before = [(0, nobody), (1, nobody)];
            let steps = before.iter().chain(STEPS).copied();
            hand_over(&db.pool, [0, 0], commit, member, steps).await;
            for table in ["events", "community_facts"] {
                let rows = rows(&db.pool, member, table).await;
                let mut stored: Vec<_> = rows.iter().map(|row| (row.is_start, row.at_ms)).collect();
                stored.sort_unstable();
                if stored != [(false, 3_000), (false, 8_300), (true, 0), (true, 3_400)] {
                    wrong.push(format!("{commit:?} {table}: {stored:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    })
    .await;
}

/// All until the return is saved. Then the bot restarts, and Discord sends the next process
/// the rest.
struct Restarted {
    name: &'static str,
    /// What the old process gets after the return. Its save fails.
    ahead: &'static [Frame],
    after: &'static [Step],
    /// In both tables. The return at 601 s is in `events` without an end.
    visits: &'static [(Option<u64>, i64, Option<i64>)],
    loose_ends: &'static [Frame],
    /// The same in `community_facts`, if that is different.
    facts: Option<OneTable>,
}

const FIRST: (Option<u64>, i64, Option<i64>) = (ONE, 0, Some(600_000));
const SECOND: (Option<u64>, i64, Option<i64>) = (ONE, 601_000, None);

const RESTARTED: &[Restarted] = &[
    Restarted {
        name: "left 2 s after the leave before",
        ahead: &[],
        after: &[Voice(None, 602_000), Resumed(602_001)],
        visits: &[FIRST, SECOND],
        loose_ends: &[(ONE, 602_000)],
        facts: None,
    },
    Restarted {
        name: "left 5 s after the leave before",
        ahead: &[],
        after: &[Voice(None, 605_000), Resumed(605_001)],
        visits: &[FIRST, SECOND],
        loose_ends: &[(ONE, 605_000)],
        facts: None,
    },
    Restarted {
        name: "left more than 5 s after the leave before",
        ahead: &[],
        after: &[Voice(None, 605_100), Resumed(605_101)],
        visits: &[FIRST, SECOND],
        loose_ends: &[(ONE, 605_100)],
        facts: None,
    },
    Restarted {
        name: "moved 2 s after the leave before",
        ahead: &[],
        after: &[Voice(TWO, 602_000), Resumed(602_001), Voice(None, 663_000)],
        visits: &[FIRST, SECOND, (TWO, 602_000, None)],
        loose_ends: &[(ONE, 602_000), (TWO, 663_000)],
        facts: None,
    },
    Restarted {
        name: "moved more than 5 s after the leave before",
        ahead: &[],
        after: &[Voice(TWO, 605_100), Resumed(605_101), Voice(None, 663_000)],
        visits: &[FIRST, SECOND, (TWO, 605_100, None)],
        loose_ends: &[(ONE, 605_100), (TWO, 663_000)],
        facts: None,
    },
    Restarted {
        name: "left, returned and left",
        ahead: &[],
        after: &[
            Voice(None, 602_000),
            Voice(ONE, 603_000),
            Resumed(603_001),
            Voice(None, 604_000),
        ],
        visits: &[FIRST, SECOND, (ONE, 603_000, None)],
        loose_ends: &[(ONE, 602_000), (ONE, 604_000)],
        facts: None,
    },
    Restarted {
        name: "left, then a new session with the member",
        ahead: &[],
        after: &[
            Voice(None, 602_000),
            Resumed(602_001),
            Ready(602_100),
            Snapshot(ONE, 602_200),
            Voice(None, 603_000),
        ],
        visits: &[FIRST, SECOND],
        loose_ends: &[(ONE, 602_000), (ONE, 603_000)],
        facts: None,
    },
    Restarted {
        name: "the leave is ahead of the checkpoint",
        ahead: &[(None, 602_000)],
        after: &[Voice(None, 603_000), Resumed(603_001)],
        visits: &[FIRST, SECOND],
        loose_ends: &[(ONE, 603_000)],
        facts: Some((&[FIRST, (ONE, 601_000, Some(602_000))], &[])),
    },
    Restarted {
        name: "the leave and the next join are ahead of the checkpoint",
        ahead: &[(None, 602_000), (ONE, 602_500)],
        after: &[
            Voice(None, 603_800),
            Voice(ONE, 603_900),
            Resumed(603_901),
            Voice(None, 665_000),
        ],
        visits: &[FIRST, SECOND, (ONE, 603_900, None)],
        loose_ends: &[(ONE, 603_800), (ONE, 665_000)],
        facts: Some((
            &[FIRST, (ONE, 601_000, Some(602_000)), (ONE, 602_500, None)],
            &[(ONE, 665_000)],
        )),
    },
];

#[tokio::test]
async fn a_restart_keeps_the_leave_of_a_quick_return() {
    with_db(async |db| {
        let mut report = Report::new(0);
        for restarted in RESTARTED {
            for commit in COMMITS {
                let member = report.next_member();
                let mut old = Process::start(&db.pool, 0, commit).await;
                old.snapshot(Some(&[]), EARLIER).await;
                for frame in [(ONE, 0), (None, 600_000), (ONE, 601_000)] {
                    old.receive(member, frame).await;
                }
                old.commit_backlog().await;
                old.commit = Commit::Backlog;
                for frame in restarted.ahead {
                    old.receive(member, *frame).await;
                }
                old.commit = commit;
                old.backlog.clear();
                let mut new = old.resume(&db.pool).await;
                new = run_steps(&db.pool, new, member, restarted.after).await;
                new.commit_backlog().await;

                let run = format!("{}, {commit:?}", restarted.name);
                let expected = |(visits, loose_ends): OneTable| Expected {
                    visits: visits.to_vec(),
                    loose_ends: loose_ends.to_vec(),
                    seconds: None,
                };
                let events = (restarted.visits, restarted.loose_ends);
                let tables = [restarted.facts.unwrap_or(events), events].map(expected);
                report
                    .check_tables(&db.pool, &tables, &[50], run.clone())
                    .await;

                let saved = saved_rows(&db.pool, member).await;
                if new.verdict(&saved) != Verdict::Unclear {
                    let found = new.verdict(&saved);
                    report.wrong.push(format!("{run}: {found:?}"));
                }
                for lost in saved.iter().filter(|row| row.at_ms > *T0 + 601_000) {
                    let mut rest = saved.clone();
                    rest.retain(|row| row != lost);
                    if !is_a_loss(new.verdict(&rest)) {
                        report
                            .wrong
                            .push(format!("{run}: no loss without {lost:?}"));
                    }
                }
            }
        }
        report.finish();
    })
    .await;
}

fn is_a_loss(verdict: Verdict) -> bool {
    matches!(verdict, Verdict::SomeMissing | Verdict::NoneSaved)
}

/// A bot got a list with the member, and stopped before it stored anything about them.
/// The next one resumes, so it takes the room from the last row.
struct Inferred {
    name: &'static str,
    before: &'static [Frame],
    /// Where the list has the member. The first room is not in the rows.
    rooms: [Option<u64>; 2],
    after: &'static [Frame],
    /// In both tables, whichever room it was.
    visits: &'static [(Option<u64>, i64, Option<i64>)],
    loose_ends: &'static [Frame],
    /// The end that has no row, if it was the first room.
    lost: Frame,
}

const INFERRED: &[Inferred] = &[
    Inferred {
        name: "left",
        before: &[(ONE, 0)],
        rooms: [TWO, ONE],
        after: &[(None, 64_000)],
        visits: &[(ONE, 0, None)],
        loose_ends: &[(ONE, 64_000)],
        lost: (TWO, 64_000),
    },
    Inferred {
        name: "moved",
        before: &[(ONE, 0)],
        rooms: [TWO, ONE],
        after: &[(OWN_ROOM, 10_633)],
        visits: &[(ONE, 0, None), (OWN_ROOM, 10_633, None)],
        loose_ends: &[(ONE, 10_633)],
        lost: (TWO, 10_633),
    },
    Inferred {
        name: "moved, and the last row is a leave",
        before: &[(ONE, 0), (None, 1_800)],
        rooms: [TWO, None],
        after: &[(ONE, 97_158), (None, 97_493)],
        visits: &[(ONE, 0, Some(1_800)), (ONE, 97_158, Some(97_493))],
        loose_ends: &[],
        lost: (TWO, 97_158),
    },
    Inferred {
        name: "the same, and all of it came at once",
        before: &[(ONE, 62_001), (None, 62_001)],
        rooms: [TWO, None],
        after: &[(ONE, 161_698), (None, 161_698), (TWO, 162_698)],
        visits: &[
            (ONE, 62_001, Some(62_001)),
            (ONE, 161_698, Some(161_698)),
            (TWO, 162_698, None),
        ],
        loose_ends: &[],
        lost: (TWO, 161_698),
    },
    Inferred {
        name: "moved back to the room of the last row",
        before: &[(ONE, 0)],
        rooms: [TWO, ONE],
        after: &[(ONE, 10_000), (None, 64_000)],
        visits: &[(ONE, 0, None)],
        loose_ends: &[(ONE, 64_000)],
        lost: (TWO, 10_000),
    },
];

/// The next bot gets the same rows and frames for both rooms, so it stores the same.
#[tokio::test]
async fn a_bot_that_resumes_does_not_vouch_for_the_room_of_a_row() {
    with_db(async |db| {
        let mut report = Report::new(0);
        for inferred in INFERRED {
            let listed = inferred.after[0].1 - 300;
            for (commit, has_list) in COMMITS.into_iter().flat_map(|c| [(c, false), (c, true)]) {
                let mut inputs = Vec::new();
                for (index, room) in inferred.rooms.into_iter().enumerate() {
                    let run = format!("{} from {room:?}, {commit:?}", inferred.name);
                    let member = report.next_member();
                    let bot = Process::start(&db.pool, 0, commit).await;
                    let frames = |frames: &'static [Frame]| frames.iter().map(|f| Voice(f.0, f.1));
                    let mut steps = vec![Snapshot(None, EARLIER)];
                    steps.extend(frames(inferred.before));
                    steps.extend([Restart(listed), Snapshot(room, listed + 100), Resume]);
                    let bot = run_steps(&db.pool, bot, member, &steps).await;
                    let mut input = Vec::new();
                    for table in TABLES {
                        input.push(stored(&db.pool, member, table).await);
                    }
                    let id = member.to_string();
                    inputs.push(format!("{input:?}").replace(&id, "the member"));

                    let mut steps = Vec::new();
                    // What the real bot does next, unless Discord held the frames back.
                    if has_list {
                        let list = Snapshot(room, listed + 200);
                        steps.extend([Resumed(listed + 150), Ready(listed + 160), list]);
                    }
                    steps.extend(frames(inferred.after));
                    let mut bot = run_steps(&db.pool, bot, member, &steps).await;
                    bot.commit_backlog().await;

                    let saved = saved_rows(&db.pool, member).await;
                    let is_lost = |row: &VoiceRow| {
                        row.kind != VoiceRowKind::Start
                            && (row.room, row.at_ms) == (inferred.lost.0, *T0 + inferred.lost.1)
                    };
                    let expected = if has_list {
                        Verdict::AllSaved
                    } else {
                        Verdict::Unclear
                    };
                    let found = bot.verdict(&saved);
                    if found != expected || (index == 0 && saved.iter().any(is_lost) != has_list) {
                        report
                            .wrong
                            .push(format!("{run}, list {has_list}: {found:?} {saved:?}"));
                    }
                    let can_be_mute = |row: &VoiceRow| {
                        let first = *T0 + inferred.after[0].1;
                        let is_start = row.kind == VoiceRowKind::Start && row.at_ms == first;
                        !has_list && inferred.rooms[1].is_none() && is_start
                    };
                    for (n, row) in saved.iter().enumerate() {
                        if row.at_ms < *T0 + listed {
                            continue;
                        }
                        let mut rest = saved.clone();
                        rest.remove(n);
                        if is_a_loss(bot.verdict(&rest)) == can_be_mute(row) {
                            report
                                .wrong
                                .push(format!("{run}, list {has_list}: without {row:?}"));
                        }
                        if has_list || row.kind == VoiceRowKind::Start {
                            let mut wrong = saved.clone();
                            wrong[n].room = Some(5_009);
                            if is_a_loss(bot.verdict(&wrong)) == can_be_mute(row) {
                                report
                                    .wrong
                                    .push(format!("{run}, list {has_list}: moved {row:?}"));
                            }
                        }
                    }
                    if !has_list {
                        let expected = Expected {
                            visits: inferred.visits.to_vec(),
                            loose_ends: inferred.loose_ends.to_vec(),
                            seconds: None,
                        };
                        let tables = [expected.clone(), expected];
                        report.check_tables(&db.pool, &tables, &[], run).await;
                    }
                }
                assert_eq!(inputs[0], inputs[1], "{}", inferred.name);
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn only_the_rows_of_its_own_checkpoint_are_older() {
    with_db(async |db| {
        let within = std::time::Duration::from_secs(5);
        let mut old = Process::start(&db.pool, 0, Commit::Dispatch).await;
        old.snapshot(Some(&[]), EARLIER).await;
        old.receive(1, (ONE, 0)).await;
        let next = GatewaySessionStore::new(db.pool.clone(), GUILD.into(), 0);
        let rows = async || next.open_voice_rooms(within).await.unwrap().rows;
        assert_eq!(rows().await, LastRows::default(), "no checkpoint yet");
        next.load_for_boot().await.unwrap();
        assert_eq!(rows().await, next.last_rows().await.unwrap());

        old.receive(1, (None, 60_000)).await;
        assert_eq!(rows().await, LastRows::default(), "the old one saved");
        next.load_for_boot().await.unwrap();
        assert_eq!(rows().await, next.last_rows().await.unwrap());

        // As an erasure, a restore or an import does.
        sqlx::query("UPDATE gateway_sessions SET verified_checkpoint = NULL")
            .execute(&db.pool)
            .await
            .unwrap();
        next.load_for_boot().await.unwrap();
        assert_eq!(rows().await, LastRows::default(), "changed from outside");
    })
    .await;
}

/// Discord sends frames again after a lost connection, so two can have one stamp.
#[tokio::test]
async fn a_return_in_the_same_millisecond_keeps_its_leave() {
    with_db(async |db| {
        let mut report = Report::new(0);
        for commit in COMMITS {
            for gap_ms in [0, 1] {
                for through in [None, TWO] {
                    let back_ms = 600_000 + gap_ms;
                    let member = report.next_member();
                    let mut bot = Process::start(&db.pool, 0, commit).await;
                    bot.snapshot(Some(&[(member, ONE)]), EARLIER).await;
                    for frame in [(through, 600_000), (ONE, back_ms), (None, 603_000)] {
                        bot.receive(member, frame).await;
                    }
                    bot.commit_backlog().await;
                    let mut visits = vec![(ONE, back_ms, Some(603_000))];
                    visits.extend(through.map(|_| (through, 600_000, Some(back_ms))));
                    let expected = Expected {
                        visits,
                        loose_ends: vec![(ONE, 600_000)],
                        seconds: None,
                    };
                    let run = format!("{commit:?}, back after {gap_ms} ms, through {through:?}");
                    report
                        .check_tables(&db.pool, &[expected.clone(), expected], &[], run)
                        .await;
                }
            }
        }
        report.finish();
    })
    .await;
}

struct Overlap {
    name: &'static str,
    late: [i64; 2],
    /// In the order of [`hand_over`].
    steps: &'static [(usize, Step)],
    visits: &'static [(Option<u64>, i64, Option<i64>)],
    loose_ends: &'static [Frame],
    /// Whether `events` has what the new bot saw.
    verdict: Verdict,
    xp: &'static [i64],
}

const OVERLAPS: &[Overlap] = &[
    Overlap {
        name: "back after a visit that both saw start",
        late: [1_500, 0],
        steps: &[
            (1, Ready(-300)),
            (0, Voice(ONE, 0)),
            (1, Snapshot(None, -200)),
            (1, Voice(ONE, 0)),
            (1, Voice(None, 900)),
            (1, Voice(ONE, 3_900)),
            (1, Voice(None, 65_000)),
        ],
        // The first visit is shorter than the delay, so it is there twice.
        visits: &[
            (ONE, 1_500, None),
            (ONE, 0, Some(900)),
            (ONE, 3_900, Some(65_000)),
        ],
        loose_ends: &[],
        verdict: Verdict::AllSaved,
        xp: &[5],
    },
    Overlap {
        name: "back for a few seconds after a visit that both saw",
        late: [1_500, 0],
        steps: &[
            (1, Ready(-300)),
            (0, Voice(ONE, 0)),
            (0, Voice(None, 450)),
            (1, Snapshot(None, -200)),
            (1, Voice(ONE, 0)),
            (1, Voice(None, 450)),
            (1, Voice(ONE, 900)),
            (1, Voice(None, 5_700)),
        ],
        visits: &[
            (ONE, 1_500, Some(1_950)),
            (ONE, 0, Some(450)),
            (ONE, 900, Some(5_700)),
        ],
        loose_ends: &[],
        verdict: Verdict::AllSaved,
        xp: &[],
    },
    Overlap {
        name: "back for a moment, and the old bot stored the return",
        late: [1_500, 0],
        steps: &[
            (1, Ready(-300)),
            (0, Voice(ONE, 0)),
            (0, Voice(None, 3_000)),
            (0, Voice(ONE, 3_200)),
            (1, Snapshot(None, -200)),
            (1, Voice(ONE, 0)),
            (1, Voice(None, 3_000)),
            (1, Voice(ONE, 3_200)),
            (1, Voice(None, 3_260)),
        ],
        visits: &[
            (ONE, 1_500, Some(4_500)),
            (ONE, 4_700, None),
            (ONE, 3_200, Some(3_260)),
        ],
        loose_ends: &[],
        verdict: Verdict::AllSaved,
        xp: &[],
    },
    Overlap {
        name: "back after a visit whose start the new bot missed",
        late: [1_500, 0],
        steps: &[
            (1, Ready(1)),
            (0, Voice(ONE, 0)),
            (1, Snapshot(ONE, 20)),
            (1, Voice(None, 450)),
            (1, Voice(ONE, 3_450)),
            (1, Voice(None, 64_500)),
        ],
        visits: &[(ONE, 1_500, None), (ONE, 3_450, Some(64_500))],
        loose_ends: &[(ONE, 450)],
        verdict: Verdict::AllSaved,
        xp: &[5],
    },
    Overlap {
        name: "back before the first list of the new bot",
        late: [1_500, 0],
        steps: &[
            (1, Ready(1)),
            (0, Voice(ONE, 0)),
            (1, Voice(None, 60)),
            (1, Voice(ONE, 1_860)),
            (1, Snapshot(ONE, 1_870)),
            (1, Voice(None, 63_000)),
        ],
        visits: &[(ONE, 1_500, None), (ONE, 1_860, Some(63_000))],
        loose_ends: &[],
        verdict: Verdict::SomeMissing,
        xp: &[5],
    },
    Overlap {
        name: "left voice after a move that the old bot stored",
        late: [1_500, 0],
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Ready(150)),
            (0, Voice(TWO, 200)),
            (1, Snapshot(ONE, 5_520)),
            (1, Voice(None, 5_950)),
        ],
        visits: &[(ONE, 1_500, Some(1_700)), (TWO, 1_700, None)],
        loose_ends: &[(ONE, 5_950)],
        verdict: Verdict::AllSaved,
        xp: &[],
    },
    // That leave is of the return, or it is late and the return comes next.
    Overlap {
        name: "left after a return with a later stamp",
        late: [1_500, 0],
        steps: &[
            (0, Voice(ONE, 120)),
            (1, Ready(5_270)),
            (0, Voice(None, 320)),
            (0, Voice(ONE, 5_120)),
            (1, Snapshot(ONE, 5_290)),
            (1, Voice(None, 5_570)),
        ],
        visits: &[(ONE, 1_620, Some(1_820)), (ONE, 6_620, None)],
        loose_ends: &[],
        verdict: Verdict::NoneSaved,
        xp: &[],
    },
    Overlap {
        name: "the new bot gets the leave later, and then the return",
        late: [0, 400],
        steps: &[
            (0, Voice(ONE, 120)),
            (1, Ready(200)),
            (0, Voice(None, 320)),
            (0, Voice(ONE, 5_120)),
            (1, Snapshot(ONE, 220)),
            (1, Voice(None, 320)),
            (1, Voice(ONE, 5_120)),
            (1, Voice(None, 66_120)),
        ],
        visits: &[(ONE, 120, Some(320)), (ONE, 5_120, Some(66_520))],
        loose_ends: &[],
        verdict: Verdict::AllSaved,
        xp: &[5],
    },
    Overlap {
        name: "the new bot gets the move later",
        late: [0, 1_500],
        steps: &[
            (0, Voice(ONE, 0)),
            (1, Ready(1)),
            (0, Voice(TWO, 3_000)),
            (1, Snapshot(ONE, 2)),
            (1, Voice(TWO, 3_000)),
        ],
        visits: &[(ONE, 0, Some(3_000)), (TWO, 3_000, None)],
        loose_ends: &[],
        verdict: Verdict::AllSaved,
        xp: &[],
    },
];

#[tokio::test]
async fn a_late_start_of_the_visit_before_hides_no_return() {
    with_db(async |db| {
        let mut report = Report::new(0);
        for overlap in OVERLAPS {
            for commit in COMMITS {
                let member = report.next_member();
                let nobody = Snapshot(None, EARLIER);
                let steps = [(0, nobody), (1, nobody)].into_iter();
                let steps = steps.chain(overlap.steps.iter().copied());
                let new = hand_over(&db.pool, overlap.late, commit, member, steps).await;
                let expected = Expected {
                    visits: overlap.visits.to_vec(),
                    loose_ends: overlap.loose_ends.to_vec(),
                    seconds: None,
                };
                let run = format!("{}, {commit:?}", overlap.name);
                let found = new.verdict(&saved_rows(&db.pool, member).await);
                if found != overlap.verdict {
                    report.wrong.push(format!("{run}: {found:?}"));
                }
                report
                    .check_tables(&db.pool, &[expected.clone(), expected], overlap.xp, run)
                    .await;
            }
        }
        report.finish();
    })
    .await;
}

/// A member who left and came back, and whose leave no bot got, gives the new bot the same
/// list, the same frame and the same rows. So both starts are kept.
#[tokio::test]
async fn a_join_just_before_the_list_looks_like_a_return() {
    const JOINED: (usize, Step) = (0, Voice(ONE, 0));
    const ASKED: (usize, Step) = (1, Ready(-300));
    const WITHOUT: (usize, Step) = (1, Snapshot(None, 50));
    const JOIN: (usize, Step) = (1, Voice(ONE, 100));
    const LEFT: (usize, Step) = (1, Voice(None, 61_500));
    const RETURN: (Option<u64>, i64, Option<i64>) = (ONE, 100, Some(61_500));
    let cases: &[(&str, &[_], OneTable, &[i64])] = &[
        (
            "the same join, or a return after a leave that nobody got",
            &[ASKED, JOINED, WITHOUT, JOIN, LEFT],
            (&[(ONE, 0, None), RETURN], &[]),
            &[5],
        ),
        (
            "a return, and the old bot got the leave",
            &[ASKED, JOINED, (0, Voice(None, 40)), WITHOUT, JOIN, LEFT],
            (&[(ONE, 0, Some(40)), RETURN], &[]),
            &[5],
        ),
        (
            "a return, and the join was stored before the new bot asked",
            &[JOINED, ASKED, WITHOUT, JOIN, LEFT],
            (&[(ONE, 0, None), RETURN], &[]),
            &[5],
        ),
        (
            "the same join, and the list is from after it",
            &[ASKED, JOINED, (1, Snapshot(ONE, 50)), LEFT],
            (&[(ONE, 0, None)], &[(ONE, 61_500)]),
            &[],
        ),
        (
            "the same join, and the list is from before it",
            &[ASKED, JOINED, (1, Snapshot(None, -50)), JOIN, LEFT],
            (&[(ONE, 0, Some(61_500))], &[]),
            &[5],
        ),
    ];
    with_db(async |db| {
        let mut report = Report::new(0);
        for (name, steps, (visits, loose_ends), xp) in cases {
            for commit in COMMITS {
                let member = report.next_member();
                let nobody = Snapshot(None, EARLIER);
                let steps = [(0, nobody), (1, nobody)]
                    .into_iter()
                    .chain(steps.iter().copied());
                hand_over(&db.pool, [0, 0], commit, member, steps).await;
                let expected = Expected {
                    visits: visits.to_vec(),
                    loose_ends: loose_ends.to_vec(),
                    seconds: None,
                };
                let mut tables = [expected.clone(), expected];
                // `events` knows that the old bot saved until the list. It would have saved
                // the leave of a return.
                if name.starts_with("the same join, or") {
                    tables[1].visits = vec![(ONE, 0, Some(61_500))];
                }
                let run = format!("{name}, {commit:?}");
                report.check_tables(&db.pool, &tables, xp, run).await;
            }
        }
        report.finish();
    })
    .await;
}

#[tokio::test]
async fn the_bot_reads_the_last_rows_before_it_identifies() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Stored {
        BeforeTheBotStarts,
        AfterIdentify,
        /// The bot resumes from a later checkpoint, so it gets only later frames.
        BeforeResume,
        /// In `community_facts` only. The bot resumes from the checkpoint before
        /// it, so Discord sends that same leave again.
        AheadOfTheCheckpoint,
        /// The table is locked at that time. The bot connects without proof.
        ButNotReadable,
    }
    async fn serve(
        listener: tokio::net::TcpListener,
        member: u64,
        resumes: bool,
        asked: tokio::sync::oneshot::Sender<()>,
        go_on: tokio::sync::oneshot::Receiver<()>,
    ) {
        let (stream, _) = listener.accept().await.unwrap();
        let (_, mut ws) = ServerBuilder::new().accept(stream).await.unwrap();
        let hello = json!({"op":10,"d":{"heartbeat_interval":45000}});
        ws.send(Message::text(hello.to_string())).await.unwrap();
        let request = loop {
            let request = ws.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(request.as_text().unwrap()).unwrap();
            // The first heartbeat is due at a random time, so it can come before that.
            if request["op"] != 1 {
                break request;
            }
        };
        assert_eq!(request["op"], if resumes { 6 } else { 2 });
        asked.send(()).unwrap();
        go_on.await.unwrap();
        let mut packets = vec![
            json!({"op":0,"s":2,"t":"GUILD_CREATE","d":guild_with(&[(member, ONE)])}),
            json!({"op":0,"s":3,"t":"VOICE_STATE_UPDATE","d":voice_state(member, None)}),
        ];
        if !resumes {
            let mut ready = super::ready(RESUME_URL, "live");
            ready["d"]["guilds"] = json!([{"id":GUILD,"unavailable":true}]);
            packets.insert(0, ready);
        }
        for packet in packets {
            ws.send(Message::text(packet.to_string())).await.unwrap();
        }
        while ws.next().await.is_some() {}
    }
    with_db(async |db| {
        crate::gateway::ensure_crypto_provider();
        let mut report = Report::new(SKEW);
        for (stored, ends) in [
            (Stored::BeforeTheBotStarts, 2),
            (Stored::AfterIdentify, 1),
            (Stored::BeforeResume, 2),
            (Stored::AheadOfTheCheckpoint, 1),
            (Stored::ButNotReadable, 1),
        ] {
            let is_ahead = stored == Stored::AheadOfTheCheckpoint;
            let resumes = is_ahead || stored == Stored::BeforeResume;
            let member = report.next_member();
            let mut old = Process::start(&db.pool, 0, Commit::Dispatch).await;
            old.snapshot(Some(&[]), EARLIER).await;
            let now_ms = two_bot_core::funnel::now_millis_for_test() - *T0;
            old.receive(member, (ONE, now_ms - 60_000)).await;
            if is_ahead {
                old.commit = Commit::Backlog;
            }
            if stored != Stored::AfterIdentify {
                old.receive(member, (None, now_ms)).await;
            }

            let bot = Process::boot(&db.pool, 0, Commit::Dispatch).await;
            bot.store.clear().await.unwrap();
            let saved = resumes.then(|| checkpoint("live", 1, RESUME_URL));
            if let Some(saved) = &saved {
                let nothing = FunnelBatch::default();
                bot.store.commit_dispatch(saved, nothing).await.unwrap();
            }
            let mut lock = db.pool.begin().await.unwrap();
            if stored == Stored::ButNotReadable {
                let locked = sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE");
                locked.execute(&mut *lock).await.unwrap();
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let (asked, was_asked) = tokio::sync::oneshot::channel();
            let (answer, go_on) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve(listener, member, resumes, asked, go_on));
            let resume_url = saved.as_ref().map(|_| url.as_str());
            let shard = super::transport::test_shard(saved.as_ref(), &url, resume_url).unwrap();
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let state = tokio::sync::RwLock::new(GatewayState::Armed);
            let mut runner = tokio::spawn(crate::gateway::run_shard(
                shard,
                std::sync::Arc::new(bot.pipeline),
                std::sync::Arc::new(state),
                bot.store.clone(),
                None,
                None,
                None,
                None,
                None,
                async { stopped.await.unwrap() },
            ));
            let limit = std::time::Duration::from_secs(20);
            let was_asked = tokio::time::timeout(limit, was_asked).await;
            was_asked.expect("the bot asks for a session").unwrap();
            lock.rollback().await.unwrap();
            if stored == Stored::AfterIdentify {
                old.commit = Commit::Backlog;
                old.receive(member, (None, now_ms)).await;
            }
            answer.send(()).unwrap();
            let last_frame = async {
                while (bot.store.load().await.unwrap())
                    .is_none_or(|saved| saved.session_id != "live" || saved.sequence != 3)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                stopped = &mut runner => panic!("the bot stopped: {stopped:?}"),
                in_time = tokio::time::timeout(limit, last_frame) => {
                    in_time.expect("the last frame is stored");
                }
            }
            stop.send(()).unwrap();
            runner.await.unwrap().unwrap();
            server.abort();

            for table in ["events", "community_facts"] {
                let rows = rows(&db.pool, member, table).await;
                let stored_ends = rows.iter().filter(|row| !row.is_start).count();
                assert_eq!(stored_ends, ends, "{stored:?}, {table}: {rows:?}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn independent_committed_leave_before_new_connection() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        let mut wrong = vec![];
        for commit in COMMITS {
            for gap in [5_001, 5_000, 3_000] {
                let member = report.next_member();
                {
                    let mut old = Process::start(&db.pool, 0, commit).await;
                    old.snapshot(Some(&[]), EARLIER).await;
                    old.receive(member, (ONE, 0)).await;
                    old.receive(member, (None, 60_000)).await;
                    old.commit_backlog().await;
                }
                for table in ["events", "community_facts"] {
                    let prior = rows(&db.pool, member, table).await;
                    assert_eq!(
                        prior
                            .iter()
                            .filter(|r| !r.is_start)
                            .map(|r| r.at_ms)
                            .collect::<Vec<_>>(),
                        [60_000]
                    );
                }
                let mut new = Process::connect(&db.pool, 60_500, 0, commit).await;
                new.snapshot(Some(&[(member, ONE)]), 62_000).await;
                new.receive(member, (None, 60_000 + gap)).await;
                new.commit_backlog().await;
                for table in ["events", "community_facts"] {
                    let stored = rows(&db.pool, member, table).await;
                    let ends: Vec<_> = stored
                        .iter()
                        .filter(|r| !r.is_start)
                        .map(|r| r.at_ms)
                        .collect();
                    if ends != [60_000, 60_000 + gap] {
                        wrong.push(format!("{commit:?} {table} gap {gap} saw {ends:?}"));
                    } else {
                        let meta = stored.last().unwrap().metadata.as_ref().unwrap();
                        assert_eq!(meta["startKnown"], false);
                        assert_eq!(meta["durationSeconds"], Value::Null);
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    })
    .await;
}

#[tokio::test]
async fn independent_leave_before_first_list_proves_return() {
    with_db(async |db| {
        let mut report = Report::new(SKEW);
        let mut wrong = vec![];
        for commit in COMMITS {
            for gap in [5_001, 5_000, 3_000] {
                let member = report.next_member();
                {
                    let mut old = Process::start(&db.pool, 0, commit).await;
                    old.snapshot(Some(&[]), EARLIER).await;
                    old.receive(member, (ONE, 0)).await;
                    old.commit_backlog().await;
                }
                let mut new = Process::connect(&db.pool, 500, 0, commit).await;
                new.receive(member, (None, 1_000)).await;
                new.receive(member, (ONE, gap)).await;
                new.receive(member, (None, gap + 61_000)).await;
                new.commit_backlog().await;
                for table in ["events", "community_facts"] {
                    let stored = rows(&db.pool, member, table).await;
                    let starts: Vec<_> = stored
                        .iter()
                        .filter(|r| r.is_start)
                        .map(|r| r.at_ms)
                        .collect();
                    let meta = stored.last().unwrap().metadata.as_ref().unwrap();
                    if starts != [0, gap] || meta["durationSeconds"] != 61 {
                        wrong.push(format!(
                            "{commit:?} {table} gap {gap} saw {starts:?} duration {}",
                            meta["durationSeconds"]
                        ));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    })
    .await;
}

#[test]
fn independent_one_row_per_receipt() {
    use two_bot_core::member_evidence::VoiceSession;
    let receipts = VoiceReceipts::new(GUILD.parse().unwrap());
    receipts.observe(&guild(Some(&[])), &format_iso_millis(*T0 + EARLIER));
    let mut saved = vec![];
    let mut paired = vec![];
    let mut returns = vec![];
    for member in 710001..710006 {
        for (room, delta) in [(ONE, 0), (None, 1000), (ONE, 3000)] {
            let at_ms = *T0 + delta;
            receipts.observe(&voice(member, room), &format_iso_millis(at_ms));
            let row = VoiceRow {
                id: member as i64 * 10000 + delta,
                member,
                room: ONE,
                at_ms,
                kind: if room.is_some() {
                    VoiceRowKind::Start
                } else {
                    VoiceRowKind::End(Some(*T0))
                },
            };
            if delta == 3000 {
                returns.push(row);
            } else {
                saved.push(row);
            }
        }
        paired.push(VoiceSession {
            member,
            room: ONE.unwrap(),
            start_ms: *T0,
            end_ms: *T0 + 1000,
        });
    }
    let missing = receipts.compare(*T0 + 600000, |_, _| true, &saved, &paired);
    saved.extend(returns);
    let open = receipts.compare(*T0 + 600000, |_, _| true, &saved, &paired);
    eprintln!("missing {missing:?}, open {open:?}");
    assert_eq!(missing.verdict, Verdict::SomeMissing);
    assert_eq!(
        (missing.received, missing.saved, missing.paired),
        (Some(15), Some(10), Some(10))
    );
    assert_eq!(
        (open.received, open.saved, open.paired),
        (Some(15), Some(15), Some(10))
    );
}

/// The next frame shows them muted in that room. They stayed, or they left while no bot was
/// there and came back muted. The bot gets the same bytes, so the end has no duration.
#[tokio::test]
async fn independent_existing_member_add_then_mute() {
    const NEW_BOT: i64 = 500;
    /// Whether it is a start, the time, and `durationSeconds` if the row has that key.
    type Half = (bool, i64, Option<Value>);
    let in_one = |self_mute: bool, at_ms: i64| (ONE, self_mute, at_ms);
    let left = |self_mute: bool, at_ms: i64| (None, self_mute, at_ms);
    let start = |at_ms: i64| -> Half { (true, at_ms, None) };
    let end = |at_ms: i64, seconds: Value| -> Half { (false, at_ms, Some(seconds)) };
    let rest = [in_one(true, 3_000), left(true, 64_000)];
    let unknown = vec![start(0), end(64_000, Value::Null)];
    let whole = vec![start(0), end(64_000, 64.into())];
    let two = vec![
        start(0),
        end(400, 0.into()),
        start(3_000),
        end(64_000, 61.into()),
    ];
    let cases = [
        ("stayed", vec![in_one(false, 0)], None, NEW_BOT, &unknown),
        (
            "back, muted",
            vec![in_one(false, 0)],
            Some(left(false, 400)),
            NEW_BOT,
            &unknown,
        ),
        ("one bot", vec![in_one(false, 0)], None, i64::MAX, &whole),
        (
            "back, and the leave was seen",
            vec![in_one(false, 0), left(false, 400)],
            None,
            NEW_BOT,
            &two,
        ),
    ];
    with_db(async |db| {
        let mut report = Report::new(0);
        for commit in COMMITS {
            for is_said_again in [false, true] {
                let mut received = Vec::new();
                for (name, seen, unseen, next_bot, expected) in &cases {
                    let member = report.next_member();
                    let mut bot = Process::start(&db.pool, 0, commit).await;
                    bot.snapshot(Some(&[]), EARLIER).await;
                    let mut bytes = Vec::new();
                    for (n, (room, self_mute, at_ms)) in seen.iter().chain(&rest).enumerate() {
                        assert!(unseen.is_none_or(|(_, _, at)| (0..NEW_BOT).contains(&at)));
                        if n == seen.len() {
                            if *next_bot < *at_ms {
                                bot.commit_backlog().await;
                                bot = Process::connect(&db.pool, *next_bot, 0, commit).await;
                            }
                            if is_said_again {
                                let joined = ServerJoin(Some(-86_400_000), 1_000);
                                bot = run_steps(&db.pool, bot, member, &[joined]).await;
                            }
                        }
                        let mut state = voice_state(member, *room);
                        state["self_mute"] = (*self_mute).into();
                        bytes.push(state.to_string().replace(&member.to_string(), "the member"));
                        let state = Box::new(serde_json::from_value(state).unwrap());
                        bot.handle(&Event::VoiceStateUpdate(state), *at_ms).await;
                    }
                    bot.commit_backlog().await;
                    received.push(bytes);
                    let run = format!("{name}, {commit:?}, said again {is_said_again}");
                    for table in TABLES {
                        let rows = rows(&db.pool, member, table).await;
                        let found: Vec<Half> = (rows.iter())
                            .map(|row| {
                                let metadata = row.metadata.as_ref();
                                let seconds = metadata.and_then(|m| m.get("durationSeconds"));
                                (row.is_start, row.at_ms, seconds.cloned())
                            })
                            .collect();
                        if found != **expected
                            || rows.iter().any(|row| row.channel != "channel:5001")
                        {
                            report.wrong.push(format!("{run}, {table}: {rows:?}"));
                        }
                    }
                    let verdict = bot.verdict(&saved_rows(&db.pool, member).await);
                    if (verdict == Verdict::AllSaved) != (*name == "one bot") {
                        report.wrong.push(format!("{run}: {verdict:?}"));
                    }
                }
                assert_eq!(received[0], received[1]);
            }
        }
        report.finish();
    })
    .await;
}
