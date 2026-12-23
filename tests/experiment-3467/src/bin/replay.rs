//! Replay one seeded batch of made-up Discord dispatches through the bot's own writers.
//!
//!   replay DATABASE_URL FIRST_DAY PER_DAY EVENTS SEED
//!
//! The database must be empty and disposable. The program applies every migration, stores the roster, replays EVENTS
//! dispatches from FIRST_DAY on, and prints how many of each kind it sent. A run with fewer events and the same other
//! arguments sends exactly the first part of a longer run, so the difference between the two databases is growth. The
//! mix of events is the one the repository's capture benchmark replays: 18 messages, 1 edit, 1 delete, 10 voice
//! updates, 1 presence update and 1 member change in every 32. IDs are full-length snowflakes, because short ones
//! understate every row.

#[path = "../../../../crates/bot/src/audit_gateway.rs"]
#[allow(dead_code)]
mod audit_gateway;
#[path = "../../../../crates/bot/src/gateway_capture.rs"]
mod gateway_capture;
#[path = "../../../../crates/bot/src/gateway_lifecycle_capture.rs"]
mod gateway_lifecycle_capture;

/// The mirror to Discord is off here, so an audit row costs its facts and nothing for delivery.
mod audit_runtime {
    use std::{marker::PhantomData, sync::Arc};
    use two_bot_core::{audit::AuditEvent, audit_mirror::AuditMirror};

    pub struct AuditRuntime<M>(PhantomData<M>);
    impl<M: AuditMirror + Clone> AuditRuntime<M> {
        pub async fn record(&self, _: &AuditEvent) -> Result<(), ()> {
            Ok(())
        }
    }
    pub fn handle() -> Option<Arc<AuditRuntime<two_bot_discord::ActionExecutor>>> {
        None
    }
}

use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};
use tokio::{sync::watch, task::JoinHandle};
use twilight_gateway::{Event, EventTypeFlags};
use twilight_model::id::Id;
use two_bot::{channel_activity, event_capture};
use two_bot_core::{
    audit_store::AuditStore, format_iso_millis, gateway_funnel::GatewayFunnelBuffer,
    gateway_session::GatewaySession, OnboardingGates, OnboardingMode,
};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_discord::{
    ActionExecutor, LevelingRuntime, MessageEligibility, NoInvites, OrderedLevelingPipeline,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;
const DAY_MS: i64 = 86_400_000;
const MEMBERS: usize = 400;
const TEXT_CHANNELS: usize = 24;
const VOICE_CHANNELS: usize = 8;
const ROLES: usize = 12;
const GAMES: usize = 40;
/// Discord hands out a new session about this often.
const SESSION_EVENTS: usize = 8_000;
/// Restart the capture writers this often, so a replay faster than real time never overflows their queues.
const DRAIN_EVERY: usize = 1_000;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    /// A few members and channels carry most of the traffic, as in a real server.
    fn skewed(&mut self, n: usize) -> usize {
        ((n as f64 + 1.0).powf(self.unit()) - 1.0) as usize % n
    }
    /// Discord IDs hold a millisecond, then worker, process and a rolling counter.
    fn snowflake(&mut self, at_ms: i64) -> u64 {
        (((at_ms - DISCORD_EPOCH_MS) as u64) << 22) | (self.next() & 0x3F_FFFF)
    }
}

struct World {
    rng: Rng,
    guild: u64,
    members: Vec<u64>,
    text: Vec<u64>,
    voice: Vec<u64>,
    roles: Vec<u64>,
    games: Vec<u64>,
    in_voice: BTreeMap<u64, (u64, bool)>,
    held: BTreeMap<u64, Vec<u64>>,
    joined: Vec<u64>,
    recent: Vec<(u64, u64, u64, i64)>,
}

fn user(id: u64) -> Value {
    json!({"id": id.to_string(), "username": "made-up", "discriminator": "0", "bot": false})
}
fn stamp(at_ms: i64) -> String {
    format_iso_millis(at_ms).replace('Z', "+00:00")
}
fn packet(sequence: u64, kind: &str, data: Value) -> String {
    json!({"op": 0, "s": sequence, "t": kind, "d": data}).to_string()
}
fn parse(text: String) -> Result<Event> {
    twilight_gateway::parse(text, EventTypeFlags::all())?
        .map(Event::from)
        .ok_or_else(|| "dispatch not recognized".into())
}

impl World {
    fn new(seed: u64, start: i64) -> Self {
        let mut rng = Rng(seed);
        let guild = rng.snowflake(start - 900 * DAY_MS);
        let mut ids = |n: usize, days: i64| -> Vec<u64> {
            (0..n)
                .map(|_| {
                    let age = 1 + rng.below(days as usize) as i64;
                    rng.snowflake(start - age * DAY_MS - 1)
                })
                .collect()
        };
        let members = ids(MEMBERS, 3_000);
        let (text, voice) = (ids(TEXT_CHANNELS, 800), ids(VOICE_CHANNELS, 800));
        let (roles, games) = (ids(ROLES, 800), ids(GAMES, 2_500));
        let held = members.iter().map(|&id| (id, vec![])).collect();
        Self {
            rng,
            guild,
            members,
            text,
            voice,
            roles,
            games,
            held,
            in_voice: BTreeMap::new(),
            joined: vec![],
            recent: vec![],
        }
    }

    fn member(&self, id: u64, at_ms: i64) -> Value {
        let roles: Vec<_> = self
            .held
            .get(&id)
            .into_iter()
            .flatten()
            .map(u64::to_string)
            .collect();
        json!({"guild_id": self.guild.to_string(), "user": user(id), "roles": roles,
            "joined_at": stamp(at_ms), "pending": false, "deaf": false, "mute": false, "flags": 0})
    }

    fn message(&mut self, id: u64, channel: u64, author: u64, at_ms: i64) -> Value {
        let words = "x".repeat(1 + self.rng.skewed(300));
        json!({"guild_id": self.guild.to_string(), "id": id.to_string(), "channel_id": channel.to_string(),
            "author": user(author), "timestamp": stamp(at_ms), "edited_timestamp": null, "type": 0,
            "content": words, "attachments": [], "embeds": [], "mentions": [], "mention_roles": [],
            "mention_everyone": false, "pinned": false, "tts": false})
    }

    /// `at_ms` is when Discord created the event. The bot sees it a little later.
    fn event(&mut self, slot: usize, at_ms: i64) -> (&'static str, Value) {
        let guild = self.guild.to_string();
        let member = self.rng.skewed(MEMBERS);
        let member = self.members[member];
        match slot {
            0..18 => {
                let channel = self.text[self.rng.skewed(TEXT_CHANNELS)];
                let id = self.rng.snowflake(at_ms);
                self.recent.push((id, channel, member, at_ms));
                ("MESSAGE_CREATE", self.message(id, channel, member, at_ms))
            }
            18 => {
                let back = self.rng.below(self.recent.len().min(30));
                let (id, channel, author, created) = self.recent[self.recent.len() - 1 - back];
                let mut edit = self.message(id, channel, author, created);
                edit["edited_timestamp"] = json!(stamp(at_ms));
                ("MESSAGE_UPDATE", edit)
            }
            19 => {
                let back = self.rng.below(self.recent.len().min(30));
                let (id, channel, ..) = self.recent.remove(self.recent.len() - 1 - back);
                (
                    "MESSAGE_DELETE",
                    json!({"guild_id": guild, "id": id.to_string(), "channel_id": channel.to_string()}),
                )
            }
            20..30 => {
                let turn = self.rng.below(10);
                let (channel, muted) = match self.in_voice.get(&member).copied() {
                    None => (Some(self.voice[self.rng.skewed(VOICE_CHANNELS)]), false),
                    Some((channel, muted)) if turn < 4 => (Some(channel), !muted),
                    Some(_) if turn < 5 => {
                        (Some(self.voice[self.rng.skewed(VOICE_CHANNELS)]), false)
                    }
                    Some(_) => (None, false),
                };
                match channel {
                    Some(channel) => self.in_voice.insert(member, (channel, muted)),
                    None => self.in_voice.remove(&member),
                };
                (
                    "VOICE_STATE_UPDATE",
                    json!({"guild_id": guild, "user_id": member.to_string(),
                    "channel_id": channel.map(|id| id.to_string()), "session_id": format!("{member:032x}"),
                    "deaf": false, "mute": false, "self_deaf": false, "self_mute": muted, "self_video": false,
                    "suppress": false, "member": self.member(member, at_ms - DAY_MS)}),
                )
            }
            30 => {
                let game = self.games[self.rng.skewed(GAMES)].to_string();
                let status = ["online", "idle", "dnd", "offline"][self.rng.skewed(4)];
                let playing = status != "offline" && self.rng.below(2) == 0;
                let activities = if playing {
                    json!([{"name": "made-up", "type": 0, "created_at": at_ms, "application_id": game}])
                } else {
                    json!([])
                };
                (
                    "PRESENCE_UPDATE",
                    json!({"guild_id": guild, "user": {"id": member.to_string()},
                    "status": status, "client_status": {}, "activities": activities}),
                )
            }
            _ => match self.rng.below(5) {
                0 | 1 => {
                    let role = self.roles[self.rng.below(ROLES)];
                    let mut held = self.held[&member].clone();
                    match held.iter().position(|&id| id == role) {
                        Some(index) => drop(held.remove(index)),
                        None => held.push(role),
                    }
                    self.held.insert(member, held);
                    ("GUILD_MEMBER_UPDATE", self.member(member, at_ms - DAY_MS))
                }
                4 if !self.joined.is_empty() => {
                    let index = self.rng.below(self.joined.len());
                    let id = self.joined.swap_remove(index);
                    (
                        "GUILD_MEMBER_REMOVE",
                        json!({"guild_id": guild, "user": user(id)}),
                    )
                }
                _ => {
                    let age = 1 + self.rng.below(2_000) as i64;
                    let id = self.rng.snowflake(at_ms - age * DAY_MS);
                    self.joined.push(id);
                    ("GUILD_MEMBER_ADD", self.member(id, at_ms))
                }
            },
        }
    }
}

struct Writers {
    channel: channel_activity::Capture,
    channel_task: JoinHandle<()>,
    voice: event_capture::Capture,
    voice_task: JoinHandle<()>,
    drained: watch::Sender<bool>,
}
impl Writers {
    fn start(pool: &sqlx::PgPool, guild: u64) -> Result<Self> {
        let (channel, channel_task) =
            channel_activity::Capture::start(pool.clone(), guild, Some("1"))
                .ok_or("channel capture is off")?;
        let (drained, drain) = watch::channel(false);
        let (voice, voice_task) = event_capture::Capture::start(guild, pool.clone(), drain);
        Ok(Self {
            channel,
            channel_task,
            voice,
            voice_task,
            drained,
        })
    }
    async fn finish(self) -> Result<()> {
        drop(self.channel);
        self.channel_task.await?;
        self.drained.send_replace(true);
        self.voice_task.await?;
        Ok(())
    }
}

const CLOCKS: [&str; 3] = ["now", "statement_timestamp", "clock_timestamp"];
/// 20 days ahead, so every event of the next stretch is in the past and younger than 30 days.
async fn set_clock(pool: &sqlx::PgPool, at_ms: i64) -> Result<()> {
    for clock in CLOCKS {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION public.{clock}() RETURNS timestamptz LANGUAGE sql STABLE
             AS 'SELECT to_timestamp({})'",
            (at_ms + 20 * DAY_MS) / 1000,
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [url, first_day, per_day, events, seed] = args.as_slice() else {
        return Err("usage: replay DATABASE_URL FIRST_DAY PER_DAY EVENTS SEED".into());
    };
    let (per_day, events, seed): (f64, usize, u64) =
        (per_day.parse()?, events.parse()?, seed.parse()?);
    if !(url.contains("@127.0.0.1:")
        && url
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("exp3467_")))
    {
        return Err("only a loopback database named exp3467_* is allowed".into());
    }
    let _ = two_bot_testsupport::rustls_provider().install_default();
    std::env::set_var("TWO_COMMUNITY_SCORECARD", "1");

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect(url)
        .await?;
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_class WHERE relnamespace = 'public'::regnamespace",
    )
    .fetch_one(&pool)
    .await?;
    if tables != 0 {
        return Err("the database is not empty".into());
    }
    sqlx::migrate!("../../crates/cutover/migrations")
        .run(&pool)
        .await?;
    two_bot_store::migrate(&pool).await?;
    // Capture may only be switched on once this index exists, so it is part of today's cost.
    sqlx::raw_sql(include_str!(
        "../../../../crates/cutover/migration-candidates/event_store_member_index.sql"
    ))
    .execute(&pool)
    .await?;

    let start: i64 = sqlx::query_scalar("SELECT extract(epoch FROM $1::date)::bigint * 1000")
        .bind(first_day)
        .fetch_one(&pool)
        .await?;
    let mut world = World::new(seed, start);
    let guild = world.guild;
    let executor = Arc::new(ActionExecutor::with_proxy(
        "made-up".into(),
        Some("http://127.0.0.1:9".into()),
    )?);
    let gates = OnboardingGates {
        mode: OnboardingMode::Session,
        dry_run: true,
    };
    let buffer = GatewayFunnelBuffer::default();
    let pipeline = OrderedLevelingPipeline::with_snapshots(
        buffer.clone(),
        Some(LevelingRuntime::new(pool.clone(), executor, guild, gates)),
        NoInvites,
        buffer,
    );
    pipeline.set_message_content_delivered(true);
    pipeline.enable_community_facts(pool.clone())?;
    // The writers refuse events older than 30 days. Their connections see a clock that follows the replay.
    let dated = sqlx::postgres::PgPoolOptions::new()
        .connect(&format!("{url}?options[search_path]=public,pg_catalog"))
        .await?;
    set_clock(&dated, start).await?;
    let store = GatewaySessionStore::new(dated.clone(), guild.to_string(), 0);
    let audit = AuditStore::new(&pool);
    let mut cursor = GatewaySession {
        session_id: format!(
            "{:032x}",
            u128::from(world.rng.next()) << 64 | u128::from(world.rng.next())
        ),
        sequence: 0,
        resume_url: "wss://gateway.discord.gg".into(),
        updated_at_ms: start,
    };

    let channels = world
        .text
        .iter()
        .map(|id| (*id, 0))
        .chain(world.voice.iter().map(|id| (*id, 2)));
    for (id, kind) in channels.collect::<Vec<_>>() {
        pipeline.cache().update(&parse(packet(
            1,
            "CHANNEL_CREATE",
            json!({"guild_id": guild.to_string(),
            "id": id.to_string(), "name": "made-up", "type": kind}),
        ))?);
    }
    for id in world.members.clone() {
        cursor.sequence += 1;
        let at = format_iso_millis(cursor.updated_at_ms);
        let event = parse(packet(
            cursor.sequence,
            "GUILD_MEMBER_ADD",
            world.member(id, start - DAY_MS),
        ))?;
        let _ = pipeline.collect_at(&event, &at, MessageEligibility::default())?;
        pipeline.drain_facts().await?;
        store
            .commit_dispatch_with_captures(
                &cursor,
                pipeline.handlers().store().take_batch(),
                None,
                None,
                &[],
            )
            .await?;
    }

    let guild_id = Id::new(guild);
    let mut writers = Writers::start(&dated, guild)?;
    let mut sent: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut at_ms = start as f64;
    let mean_gap = DAY_MS as f64 / per_day;
    let mut slots: Vec<usize> = Vec::new();
    for index in 0..events {
        if index % DRAIN_EVERY == DRAIN_EVERY - 1 {
            writers.finish().await?;
            set_clock(&dated, at_ms as i64).await?;
            writers = Writers::start(&dated, guild)?;
        }
        if slots.is_empty() {
            slots = (0..32).collect();
            for i in (1..32).rev() {
                let j = world.rng.below(i + 1);
                slots.swap(i, j);
            }
        }
        // Evenings are about three times as busy as nights.
        let hour = (at_ms / 3_600_000.0) % 24.0;
        let pace = 1.0 + 0.5 * ((hour - 20.0) / 24.0 * std::f64::consts::TAU).cos();
        at_ms += -mean_gap / pace * (1.0 - world.rng.unit()).ln();
        let created = at_ms as i64;
        // Dispatches nobody stores (typing, guild noise) still use up sequence numbers.
        cursor.sequence += 1 + world.rng.below(3) as u64;
        if index % SESSION_EVENTS == SESSION_EVENTS - 1 {
            cursor.session_id = format!(
                "{:032x}",
                u128::from(world.rng.next()) << 64 | u128::from(world.rng.next())
            );
            cursor.sequence = 1;
        }
        cursor.updated_at_ms =
            (created + 20 + world.rng.below(100) as i64).max(cursor.updated_at_ms);
        let mut slot = slots.pop().ok_or("no slot")?;
        if (slot == 18 || slot == 19) && world.recent.len() < 2 {
            slot = 0;
        }
        let (kind, data) = world.event(slot, created);
        *sent.entry(kind).or_default() += 1;
        let text = packet(cursor.sequence, kind, data);
        let activity_kind = kind
            .starts_with("MESSAGE_")
            .then(|| channel_activity::Kind::from_dispatch(kind));
        let mut lifecycle = Vec::new();
        let edit = activity_kind
            .and_then(|kind| gateway_lifecycle_capture::message(guild_id, kind, &text));
        match (activity_kind, edit) {
            (_, Some(mut row)) => {
                gateway_lifecycle_capture::attribute_message(&mut row, pipeline.cache(), guild_id);
                lifecycle.push(row);
            }
            (Some(kind), None) => {
                writers.channel.observe(
                    kind,
                    &text,
                    &cursor.session_id,
                    cursor.sequence,
                    cursor.updated_at_ms,
                );
            }
            _ => {}
        }
        let event = parse(text)?;
        writers.voice.gateway(&event, &cursor);
        if matches!(event, Event::PresenceUpdate(_)) {
            continue;
        }
        let observed = format_iso_millis(cursor.updated_at_ms);
        let capture = gateway_capture::translate(
            guild_id,
            &event,
            pipeline.cache(),
            pipeline.handlers().store(),
        );
        lifecycle.extend(gateway_lifecycle_capture::dispatch(guild_id, &event));
        for row in audit_gateway::translate(&event, pipeline.cache(), &observed, cursor.sequence) {
            audit.record(&row, None).await?;
        }
        let requests = pipeline.collect_at(&event, &observed, MessageEligibility::default())?;
        pipeline
            .drain(requests)
            .await
            .map_err(|error| format!("{error:?}"))?;
        pipeline.drain_facts().await?;
        store
            .commit_dispatch_with_captures(
                &cursor,
                pipeline.handlers().store().take_batch(),
                None,
                capture,
                &lifecycle,
            )
            .await?;
    }
    writers.finish().await?;
    for clock in CLOCKS {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP FUNCTION public.{clock}()"
        )))
        .execute(&pool)
        .await?;
    }
    for (kind, count) in &sent {
        println!("sent\t{kind}\t{count}");
    }
    println!("guild\t{guild}");
    Ok(())
}
