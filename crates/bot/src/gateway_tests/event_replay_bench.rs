#![cfg(test)]
#![allow(clippy::print_stdout)]

//! Synthetic end-to-end Discord message and voice replay benchmark for `run_shard`.
//!
//! Uses only synthetic fixtures, loopback mock WebSocket transport, a no-op voice
//! HTTP stub, and a disposable PostgreSQL schema (`TWO_GATEWAY_TEST_DATABASE_URL`).
//! Invoked explicitly via `--ignored gateway_tests::event_replay_bench::run_event_replay_bench -- --nocapture`.

use super::*;
use crate::music_capture::MusicVoiceTap;
use crate::voice_snapshot::new_shared_cache;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgListener;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::Notify;
use twilight_model::id::Id;
use twilight_model::{channel::Channel, guild::Permissions};
use two_bot::voice_rooms::{RoomWrites, VoiceEventSink, VoiceRuntime, WriteGuard};
use two_bot_core::voice_rooms::CreatorChannel;
use two_bot_core::voice_text_channel::TextChannelPlan;
use two_bot_cutover::voice_rooms::PgRoomStore;
use two_bot_discord::voice_rooms::{RoomChannelAttributes, RoomHttpError};

const BENCH_GUILD: &str = "444444444444444444";
const BENCH_GUILD_ID: u64 = 444_444_444_444_444_444;
const FOREIGN_GUILD_ID: u64 = 555_555_555_555_555_555;
const BOT_USER_ID: u64 = 999_000_000_000_000_001;
const CREATOR_CHANNEL_ID: u64 = 300_000_000_000_000_900;
const ROOM_CATEGORY_ID: u64 = 300_000_000_000_000_999;
const MEMBER_BASE_ID: u64 = 100_000_000_000_000_000;
const TEXT_CHANNEL_BASE: u64 = 200_000_000_000_000_000;
const VOICE_CHANNEL_BASE: u64 = 300_000_000_000_000_000;
const MESSAGE_BASE_ID: u64 = 700_000_000_000_000_000;
const FOREIGN_TEXT_CHANNEL_ID: &str = "600000000000000001";
const FOREIGN_VOICE_CHANNEL_ID: &str = "600000000000000002";
const EPOCH_MS: i64 = 1_790_812_800_000;
const SESSION_ID: &str = "bench-session";
const MEMBER_COUNT: u64 = 100;
const BOT_COUNT: u64 = 5;
const OPT_OUT_COUNT: u64 = 10;
const TEXT_CHANNEL_COUNT: u64 = 5;
const VOICE_CHANNEL_COUNT: u64 = 4;

#[derive(Clone, Default)]
struct NoopRoomWrites;

impl RoomWrites for NoopRoomWrites {
    async fn create(
        &self,
        _: u64,
        _: &str,
        _: &RoomChannelAttributes,
        _: WriteGuard,
    ) -> Result<Channel, RoomHttpError> {
        panic!("synthetic replay must not issue Discord room create HTTP calls");
    }

    async fn move_member(
        &self,
        _: u64,
        _: u64,
        _: u64,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not issue Discord move HTTP calls");
    }

    async fn disconnect(&self, _: u64, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not issue Discord disconnect HTTP calls");
    }

    async fn deny_connect(&self, _: u64, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not issue Discord deny_connect HTTP calls");
    }

    async fn delete(&self, _: u64, _: WriteGuard) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not issue Discord delete HTTP calls");
    }

    async fn rename(&self, _: u64, _: &str) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not issue Discord rename HTTP calls");
    }

    async fn set_user_limit(&self, _: u64, _: u32, _: WriteGuard) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not issue Discord limit HTTP calls");
    }

    async fn download_attachment(&self, _: &str, _: usize) -> Result<Vec<u8>, RoomHttpError> {
        panic!("synthetic replay must not download attachments");
    }

    async fn create_companion(
        &self,
        _: &TextChannelPlan,
        _: u64,
        _: WriteGuard,
    ) -> Result<Channel, RoomHttpError> {
        panic!("synthetic replay must not create companion channels");
    }

    async fn grant_companion_view(
        &self,
        _: u64,
        _: u64,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not grant companion view");
    }

    async fn revoke_companion_view(
        &self,
        _: u64,
        _: u64,
        _: WriteGuard,
    ) -> Result<(), RoomHttpError> {
        panic!("synthetic replay must not revoke companion view");
    }
}

#[derive(Clone, Copy)]
struct ScenarioConfig {
    name: &'static str,
    with_voice: bool,
    with_community_facts: bool,
    window: usize,
    use_notify: bool,
    rate_per_sec: Option<u64>,
    with_leveling: bool,
}

struct ReplayCorpus {
    guild_create_packet: String,
    frames: Vec<String>,
    messages_sent: usize,
    voice_sent: usize,
    foreign_sent: usize,
    expected_voice_channels: BTreeMap<u64, u64>,
    opted_out_ids: BTreeSet<u64>,
    expected_message_milestones: BTreeMap<(String, String), String>,
    expected_voice_milestone_members: BTreeSet<String>,
    /// Joins and leaves per (member, bound channel), opted-out members left out.
    expected_visits: BTreeMap<(u64, u64), (u64, u64)>,
    expected_paid_members: BTreeSet<u64>,
}

fn gateway_timestamp(at_ms: i64) -> String {
    two_bot_core::format_iso_millis(at_ms).replace('Z', "+00:00")
}

fn build_user(id: u64, is_bot: bool) -> Value {
    json!({
        "id": id.to_string(),
        "username": format!("synth-{id}"),
        "discriminator": "0",
        "bot": is_bot,
    })
}

fn build_member(guild_id: u64, id: u64, is_bot: bool) -> Value {
    json!({
        "guild_id": guild_id.to_string(),
        "user": build_user(id, is_bot),
        "roles": [],
        "joined_at": gateway_timestamp(EPOCH_MS),
        "pending": false,
        "deaf": false,
        "mute": false,
        "flags": 0,
    })
}

fn build_corpus(event_count: usize, mix: &str) -> ReplayCorpus {
    let mut channels = vec![
        json!({
            "id": CREATOR_CHANNEL_ID.to_string(),
            "guild_id": BENCH_GUILD,
            "type": 2,
            "name": "creator",
            "parent_id": ROOM_CATEGORY_ID.to_string(),
            "bitrate": 64000,
            "user_limit": 0,
            "permission_overwrites": [],
        }),
        json!({
            "id": ROOM_CATEGORY_ID.to_string(),
            "guild_id": BENCH_GUILD,
            "type": 4,
            "name": "rooms",
            "permission_overwrites": [],
        }),
    ];
    for i in 0..TEXT_CHANNEL_COUNT {
        channels.push(json!({
            "id": (TEXT_CHANNEL_BASE + i).to_string(),
            "guild_id": BENCH_GUILD,
            "type": 0,
            "name": format!("text-{i}"),
            "permission_overwrites": [],
        }));
    }
    for i in 0..VOICE_CHANNEL_COUNT {
        channels.push(json!({
            "id": (VOICE_CHANNEL_BASE + i).to_string(),
            "guild_id": BENCH_GUILD,
            "type": 2,
            "name": format!("voice-{i}"),
            "parent_id": ROOM_CATEGORY_ID.to_string(),
            "bitrate": 64000,
            "user_limit": 0,
            "permission_overwrites": [],
        }));
    }

    let mut members = vec![json!({
        "user": build_user(BOT_USER_ID, true),
        "roles": [],
        "deaf": false,
        "mute": false,
        "joined_at": gateway_timestamp(EPOCH_MS),
        "flags": 0,
    })];
    let mut bot_ids = BTreeSet::new();
    let mut opted_out_ids = BTreeSet::new();
    for idx in 0..MEMBER_COUNT {
        let member_id = MEMBER_BASE_ID + idx;
        let is_bot = idx < BOT_COUNT;
        if is_bot {
            bot_ids.insert(member_id);
        } else if idx < BOT_COUNT + OPT_OUT_COUNT {
            opted_out_ids.insert(member_id);
        }
        members.push(json!({
            "user": build_user(member_id, is_bot),
            "roles": [],
            "deaf": false,
            "mute": false,
            "joined_at": gateway_timestamp(EPOCH_MS),
            "pending": false,
            "flags": 0,
        }));
    }

    let allowed = Permissions::VIEW_CHANNEL
        | Permissions::CONNECT
        | Permissions::MANAGE_CHANNELS
        | Permissions::MOVE_MEMBERS
        | Permissions::MANAGE_ROLES;
    let guild_create = json!({
        "op": 0,
        "s": 2,
        "t": "GUILD_CREATE",
        "d": {
            "id": BENCH_GUILD,
            "name": "synthetic bench guild",
            "owner_id": "998000000000000001",
            "afk_timeout": 300,
            "default_message_notifications": 0,
            "explicit_content_filter": 0,
            "features": [],
            "emojis": [],
            "large": false,
            "mfa_level": 0,
            "nsfw_level": 0,
            "preferred_locale": "en-US",
            "premium_progress_bar_enabled": false,
            "system_channel_flags": 0,
            "verification_level": 0,
            "stage_instances": [],
            "stickers": [],
            "voice_states": [],
            "channels": channels,
            "roles": [{
                "id": BENCH_GUILD,
                "name": "everyone",
                "color": 0,
                "hoist": false,
                "managed": false,
                "mentionable": false,
                "position": 0,
                "colors": {
                    "primary_color": 0,
                    "secondary_color": null,
                    "tertiary_color": null,
                },
                "permissions": allowed.bits().to_string(),
                "flags": 0,
            }],
            "members": members,
        }
    })
    .to_string();

    let mut frames = Vec::with_capacity(event_count);
    let mut messages_sent = 0usize;
    let mut voice_sent = 0usize;
    let mut foreign_sent = 0usize;
    let mut voice_state: BTreeMap<u64, u64> = BTreeMap::new();
    let mut message_counts: BTreeMap<u64, u64> = BTreeMap::new();
    let mut expected_message_milestones: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut expected_voice_milestone_members: BTreeSet<String> = BTreeSet::new();
    let mut voice_self_mute: BTreeMap<u64, bool> = BTreeMap::new();
    let mut expected_visits: BTreeMap<(u64, u64), (u64, u64)> = BTreeMap::new();
    let mut expected_paid_members: BTreeSet<u64> = BTreeSet::new();

    for i in 0..event_count {
        let seq = 3 + i as u64;
        let at_ms = EPOCH_MS + 1_000 + (i as i64) * 50;
        let stamp_gw = gateway_timestamp(at_ms);
        let stamp_iso = two_bot_core::format_iso_millis(at_ms);
        let bucket = match mix {
            "voice" => 80,
            "messages" => 0,
            _ => i % 100,
        };
        let member_idx = ((i as u64) * 37 + 13) % MEMBER_COUNT;
        let member_id = MEMBER_BASE_ID + member_idx;
        let is_bot = bot_ids.contains(&member_id);
        let is_opted_out = opted_out_ids.contains(&member_id);

        if bucket >= 97 {
            foreign_sent += 1;
            let frame = if i % 2 == 0 {
                json!({
                    "op": 0,
                    "s": seq,
                    "t": "MESSAGE_CREATE",
                    "d": {
                        "guild_id": FOREIGN_GUILD_ID.to_string(),
                        "id": (MESSAGE_BASE_ID + 5_000_000 + seq).to_string(),
                        "channel_id": FOREIGN_TEXT_CHANNEL_ID,
                        "author": build_user(member_id, is_bot),
                        "timestamp": stamp_gw,
                        "type": 0,
                        "content": "foreign guild message",
                        "attachments": [],
                        "embeds": [],
                        "mentions": [],
                        "mention_roles": [],
                        "mention_everyone": false,
                        "pinned": false,
                        "tts": false,
                    }
                })
            } else {
                json!({
                    "op": 0,
                    "s": seq,
                    "t": "VOICE_STATE_UPDATE",
                    "d": {
                        "guild_id": FOREIGN_GUILD_ID.to_string(),
                        "user_id": member_id.to_string(),
                        "channel_id": FOREIGN_VOICE_CHANNEL_ID,
                        "session_id": format!("foreign-vs-{member_id}"),
                        "deaf": false,
                        "mute": false,
                        "self_deaf": false,
                        "self_mute": false,
                        "self_video": false,
                        "suppress": false,
                        "member": build_member(FOREIGN_GUILD_ID, member_id, is_bot),
                    }
                })
            };
            frames.push(frame.to_string());
        } else if bucket < 62 {
            messages_sent += 1;
            let channel_id = TEXT_CHANNEL_BASE + ((i as u64) % TEXT_CHANNEL_COUNT);
            let count = message_counts.entry(member_id).or_insert(0);
            *count += 1;
            if !is_bot && !is_opted_out {
                expected_paid_members.insert(member_id);
                let kind = match *count {
                    1 => Some("first_message"),
                    2 => Some("second_message"),
                    3 => Some("third_message"),
                    _ => None,
                };
                if let Some(event_type) = kind {
                    expected_message_milestones.insert(
                        (event_type.to_owned(), member_id.to_string()),
                        stamp_iso.clone(),
                    );
                }
            }
            let frame = json!({
                "op": 0,
                "s": seq,
                "t": "MESSAGE_CREATE",
                "d": {
                    "guild_id": BENCH_GUILD,
                    "id": (MESSAGE_BASE_ID + seq).to_string(),
                    "channel_id": channel_id.to_string(),
                    "author": build_user(member_id, is_bot),
                    "timestamp": stamp_gw,
                    "type": 0,
                    "content": format!("synthetic replay message seq {seq}"),
                    "attachments": [],
                    "embeds": [],
                    "mentions": [],
                    "mention_roles": [],
                    "mention_everyone": false,
                    "pinned": false,
                    "tts": false,
                }
            });
            frames.push(frame.to_string());
        } else {
            voice_sent += 1;
            let current = voice_state.get(&member_id).copied();
            let next_channel = match (current, i % 5) {
                (None, _) => Some(VOICE_CHANNEL_BASE + ((i as u64) % VOICE_CHANNEL_COUNT)),
                (Some(ch), 0) => Some(ch),
                (Some(ch), 1 | 2) => {
                    let moved = VOICE_CHANNEL_BASE
                        + (((ch - VOICE_CHANNEL_BASE) + 1) % VOICE_CHANNEL_COUNT);
                    Some(moved)
                }
                (Some(_), _) => None,
            };
            let mute_entry = voice_self_mute.entry(member_id).or_insert(false);
            if current == next_channel {
                *mute_entry = !*mute_entry;
            }
            if current != next_channel {
                if !is_opted_out {
                    if let Some(ch) = next_channel {
                        expected_visits.entry((member_id, ch)).or_default().0 += 1;
                    }
                    if let Some(ch) = current {
                        expected_visits.entry((member_id, ch)).or_default().1 += 1;
                    }
                }
                match next_channel {
                    Some(ch) => {
                        voice_state.insert(member_id, ch);
                        if !is_bot && !is_opted_out {
                            expected_voice_milestone_members.insert(member_id.to_string());
                        }
                    }
                    None => {
                        voice_state.remove(&member_id);
                    }
                }
            }
            let frame = json!({
                "op": 0,
                "s": seq,
                "t": "VOICE_STATE_UPDATE",
                "d": {
                    "guild_id": BENCH_GUILD,
                    "user_id": member_id.to_string(),
                    "channel_id": next_channel.map(|ch| ch.to_string()),
                    "session_id": format!("bench-vs-{member_id}"),
                    "deaf": false,
                    "mute": false,
                    "self_deaf": false,
                    "self_mute": *mute_entry,
                    "self_video": false,
                    "suppress": false,
                    "member": build_member(BENCH_GUILD_ID, member_id, is_bot),
                }
            });
            frames.push(frame.to_string());
        }
    }

    ReplayCorpus {
        guild_create_packet: guild_create,
        frames,
        messages_sent,
        voice_sent,
        foreign_sent,
        expected_voice_channels: voice_state,
        opted_out_ids,
        expected_message_milestones,
        expected_voice_milestone_members,
        expected_visits,
        expected_paid_members,
    }
}

fn percentile_ms(sorted_us: &[f64], pct: usize) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = (sorted_us.len() * pct).div_ceil(100).saturating_sub(1);
    sorted_us[idx.min(sorted_us.len() - 1)] / 1_000.0
}

fn peak_rss_mib() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|kib| kib.parse::<f64>().ok())
                .map(|kib| kib / 1024.0)
        })
        .unwrap_or(0.0)
}

async fn pg_db_xact_counts(admin: &PgPool) -> (i64, i64) {
    sqlx::query_as::<_, (i64, i64)>(
        "SELECT xact_commit, xact_rollback FROM pg_stat_database WHERE datname = current_database()",
    )
    .fetch_one(admin)
    .await
    .expect("pg_stat_database snapshot")
}

async fn run_scenario(cfg: ScenarioConfig, corpus: &ReplayCorpus) -> Value {
    let db = TestDb::exclusive_with_pool_max(crate::gateway::FEATURE_POOL_MAX).await;
    two_bot_store::migrate(&db.pool)
        .await
        .expect("store migrations for rollback journal");

    for member_id in &corpus.opted_out_ids {
        sqlx::query("INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ($1, $2)")
            .bind(BENCH_GUILD)
            .bind(member_id.to_string())
            .execute(&db.pool)
            .await
            .expect("seed opt-out");
    }

    let notify_channel = format!("bench_commit_{}", db.schema);
    if cfg.use_notify {
        let sql = format!(
            "CREATE FUNCTION {schema}.bench_notify_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM pg_notify('{chan}', NEW.seq::text);
                 RETURN NEW;
             END;
             $$;
             CREATE TRIGGER zzz_bench_notify_commit
             AFTER INSERT OR UPDATE ON {schema}.gateway_sessions
             FOR EACH ROW EXECUTE FUNCTION {schema}.bench_notify_commit();",
            schema = db.schema,
            chan = notify_channel
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&db.pool)
            .await
            .expect("install bench notify trigger");
    }

    let gateway_pool = db.independent_pool(crate::gateway::GATEWAY_POOL_MAX).await;
    let listener_pool = if cfg.use_notify {
        Some(db.independent_pool(1).await)
    } else {
        None
    };
    let listener_conn = if let Some(pool) = &listener_pool {
        let mut listener = PgListener::connect_with(pool)
            .await
            .expect("connect pg listener");
        listener
            .listen(&notify_channel)
            .await
            .expect("listen bench channel");
        Some(listener)
    } else {
        None
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock gateway");
    let gateway_url = format!("ws://{}", listener.local_addr().expect("gateway addr"));

    let store = GatewaySessionStore::new(gateway_pool.clone(), BENCH_GUILD.to_owned(), 0)
        .with_resume_policy(two_bot_core::gateway_session::ResumePolicy::for_bootstrap(
            Some(&gateway_url),
        ));

    let voice_runtime = if cfg.with_voice {
        for i in 0..VOICE_CHANNEL_COUNT {
            sqlx::query(
                "INSERT INTO event_voice_channels
                   (event_id, instance_starts_at, starts_at, status, voice_channel_id)
                 VALUES ($1, now(), now(), 'live', $2)",
            )
            .bind(format!("bench-event-{i}"))
            .bind((VOICE_CHANNEL_BASE + i).to_string())
            .execute(&db.pool)
            .await
            .expect("bind event channel");
        }
        let rooms = PgRoomStore::new(db.pool.clone());
        rooms
            .add_creator(&CreatorChannel::new(BENCH_GUILD_ID, CREATOR_CHANNEL_ID))
            .await
            .expect("add synthetic creator channel");
        let runtime = Arc::new(
            VoiceRuntime::new(
                move || (rooms.clone(), NoopRoomWrites),
                Duration::from_millis(250),
                true,
            )
            .with_empty_grace(Duration::ZERO),
        );
        let tap = Arc::new(MusicVoiceTap::new(
            Some(runtime.clone() as Arc<dyn VoiceEventSink>),
            Some(BENCH_GUILD_ID),
        ));
        Some((runtime, tap as Arc<dyn VoiceEventSink>))
    } else {
        None
    };

    let cache = new_shared_cache();
    let buffer =
        GatewayFunnelBuffer::from_milestones(store.milestones().await.expect("milestones"));
    ensure_crypto_provider();
    let leveling = cfg.with_leveling.then(|| {
        two_bot_discord::LevelingRuntime::new(
            db.pool.clone(),
            Arc::new(
                two_bot_discord::ActionExecutor::with_proxy(
                    "mock-token".into(),
                    Some("http://127.0.0.1:1".into()),
                )
                .expect("loopback executor"),
            ),
            BENCH_GUILD_ID,
            two_bot_core::OnboardingGates {
                mode: two_bot_core::OnboardingMode::Legacy,
                dry_run: true,
            },
        )
    });
    let pipeline = Arc::new(two_bot_discord::OrderedLevelingPipeline::with_shared_cache(
        buffer.clone(),
        leveling,
        two_bot_discord::NoInvites,
        buffer,
        cache.clone(),
    ));
    pipeline.set_message_content_delivered(true);
    if cfg.with_community_facts {
        pipeline
            .enable_community_facts(db.pool.clone())
            .expect("arm community facts");
    }

    let saved = load_boot_session(&store).await.expect("boot session");
    let shard = crate::gateway::build_shard(
        TOKEN.into(),
        two_bot_discord::gateway_intents(true),
        saved.as_ref(),
        Some(&gateway_url),
    );
    let state = Arc::new(RwLock::new(GatewayState::Armed));
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    let event_count = corpus.frames.len();
    let final_seq = 2 + event_count as u64;
    let committed_seq = Arc::new(AtomicU64::new(0));
    let commit_notify_count = Arc::new(AtomicU64::new(0));
    let commit_wake = Arc::new(Notify::new());
    let sent_times: Arc<Mutex<Vec<Option<Instant>>>> =
        Arc::new(Mutex::new(vec![None; event_count]));
    let latencies_us: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::with_capacity(event_count)));
    let replay_done = Arc::new(Notify::new());

    let listener_task = if let Some(mut pg_listener) = listener_conn {
        let committed_seq = Arc::clone(&committed_seq);
        let commit_notify_count = Arc::clone(&commit_notify_count);
        let commit_wake = Arc::clone(&commit_wake);
        let sent_times = Arc::clone(&sent_times);
        let latencies_us = Arc::clone(&latencies_us);
        let replay_done = Arc::clone(&replay_done);
        Some(tokio::spawn(async move {
            let mut prev = 0_u64;
            while let Ok(notification) = pg_listener.recv().await {
                let Ok(seq) = notification.payload().parse::<u64>() else {
                    continue;
                };
                let now = Instant::now();
                if seq > 2 {
                    commit_notify_count.fetch_add(1, Ordering::Relaxed);
                }
                if seq > prev {
                    let start_seq = prev.max(2) + 1;
                    if seq >= start_seq {
                        let times = sent_times.lock().expect("sent_times");
                        let mut lat = latencies_us.lock().expect("latencies_us");
                        for s in start_seq..=seq {
                            let idx = (s - 3) as usize;
                            if let Some(Some(sent_at)) = times.get(idx) {
                                lat.push(now.duration_since(*sent_at).as_secs_f64() * 1_000_000.0);
                            }
                        }
                    }
                    prev = seq;
                    committed_seq.store(seq, Ordering::Release);
                    commit_wake.notify_one();
                    if seq >= final_seq {
                        replay_done.notify_one();
                        break;
                    }
                }
            }
        }))
    } else {
        None
    };

    let frames = corpus.frames.clone();
    let guild_create_packet = corpus.guild_create_packet.clone();
    let ws_url = gateway_url.clone();
    let start_replay = Arc::new(Notify::new());
    let start_replay_ws = Arc::clone(&start_replay);
    let boot_ready = Arc::new(Notify::new());
    let boot_ready_ws = Arc::clone(&boot_ready);
    let sent_times_ws = Arc::clone(&sent_times);
    let committed_seq_ws = Arc::clone(&committed_seq);
    let commit_wake_ws = Arc::clone(&commit_wake);
    let sent_count = Arc::new(AtomicU64::new(0));
    let sent_count_ws = Arc::clone(&sent_count);
    let store_poll = GatewaySessionStore::new(db.pool.clone(), BENCH_GUILD.to_owned(), 0);

    let ws_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept mock gateway");
        stream.set_nodelay(true).expect("mock gateway TCP_NODELAY");
        let (_, mut ws) = ServerBuilder::new()
            .accept(stream)
            .await
            .expect("upgrade mock gateway");
        ws.send(Message::text(
            json!({"op": 10, "d": {"heartbeat_interval": 45_000}}).to_string(),
        ))
        .await
        .expect("send hello");

        while let Some(Ok(message)) = ws.next().await {
            let Some(text) = message.as_text() else {
                continue;
            };
            let packet: Value = serde_json::from_str(text).expect("client ws json");
            match packet["op"].as_u64() {
                Some(1) => {
                    let _ = ws
                        .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                        .await;
                }
                Some(2 | 6) => {
                    let mut ready_pkt = ready(&ws_url, SESSION_ID);
                    ready_pkt["d"]["user"]["id"] = json!(BOT_USER_ID.to_string());
                    ready_pkt["d"]["guilds"] = json!([{"id": BENCH_GUILD, "unavailable": true}]);
                    ws.send(Message::text(ready_pkt.to_string()))
                        .await
                        .expect("send ready");
                    ws.send(Message::text(guild_create_packet.clone()))
                        .await
                        .expect("send guild_create");
                    boot_ready_ws.notify_one();
                    break;
                }
                _ => {}
            }
        }

        start_replay_ws.notified().await;
        let replay_start = Instant::now();
        let window = cfg.window.max(1);
        for (idx, frame) in frames.iter().enumerate() {
            let seq = 3 + idx as u64;
            if let Some(rate) = cfg.rate_per_sec {
                let target = Duration::from_secs_f64(idx as f64 / rate as f64);
                let elapsed = replay_start.elapsed();
                if target > elapsed {
                    tokio::time::sleep(target - elapsed).await;
                }
            } else if window < frames.len() {
                if cfg.use_notify {
                    while seq.saturating_sub(committed_seq_ws.load(Ordering::Acquire).max(2))
                        > window as u64
                    {
                        if tokio::time::timeout(
                            Duration::from_millis(50),
                            commit_wake_ws.notified(),
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                } else {
                    while seq.saturating_sub(committed_seq_ws.load(Ordering::Acquire).max(2))
                        > window as u64
                    {
                        if let Ok(Some(saved)) = store_poll.load().await {
                            committed_seq_ws.store(saved.sequence, Ordering::Release);
                            if seq.saturating_sub(saved.sequence.max(2)) <= window as u64 {
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_micros(200)).await;
                    }
                }
            }
            sent_times_ws.lock().expect("sent_times")[idx] = Some(Instant::now());
            if ws.send(Message::text(frame.clone())).await.is_err() {
                break;
            }
            sent_count_ws.fetch_add(1, Ordering::Release);
        }

        while let Some(Ok(message)) = ws.next().await {
            if let Some(text) = message.as_text() {
                if let Ok(packet) = serde_json::from_str::<Value>(text) {
                    if packet["op"].as_u64() == Some(1) {
                        let _ = ws
                            .send(Message::text("{\"op\":11,\"d\":null}".to_owned()))
                            .await;
                    }
                }
            }
        }
    });

    let voice_sink = voice_runtime.as_ref().map(|(_, tap)| Arc::clone(tap));
    let runner_state = Arc::clone(&state);
    let runner_pipeline = Arc::clone(&pipeline);
    let runner_store = store.clone();
    let mut runner = tokio::spawn(async move {
        run_shard(
            shard,
            runner_pipeline,
            runner_state,
            runner_store,
            None,
            None,
            None,
            None,
            voice_sink,
            async move {
                let _ = shutdown_rx.wait_for(|&stop| stop).await;
            },
        )
        .await
    });

    boot_ready.notified().await;
    tokio::select! {
        biased;
        res = &mut runner => {
            panic!("runner exited during boot before seq 2: {res:?}");
        }
        () = wait_sequence(&store, 2) => {}
    }
    wait_connected(&state).await;
    if let Some((runtime, _)) = &voice_runtime {
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.worker_status(BENCH_GUILD_ID),
        )
        .await
        .expect("voice actor boot status");
        assert!(
            status.is_some(),
            "voice actor must be ready after GUILD_CREATE"
        );
    }

    let (xact_commit_before, xact_rollback_before) = pg_db_xact_counts(&db.admin).await;
    let measured_start = Instant::now();
    start_replay.notify_one();

    let mut runner_error: Option<String> = None;
    let poll_store = GatewaySessionStore::new(db.pool.clone(), BENCH_GUILD.to_owned(), 0);
    let runner_result = if cfg.use_notify {
        let completed = async {
            while committed_seq.load(Ordering::Acquire) < final_seq {
                replay_done.notified().await;
            }
        };
        tokio::select! {
            biased;
            res = &mut runner => {
                match res {
                    Ok(Ok(())) => None,
                    Ok(Err(err)) => Some(err.to_string()),
                    Err(join) => Some(format!("join error: {join}")),
                }
            }
            () = completed => None,
            () = tokio::time::sleep(Duration::from_secs(90)) => {
                Some("benchmark replay timeout (90s)".to_owned())
            }
        }
    } else {
        let poll_done = async {
            loop {
                if let Ok(Some(saved)) = poll_store.load().await {
                    if saved.sequence >= final_seq {
                        committed_seq.store(saved.sequence, Ordering::Release);
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            biased;
            res = &mut runner => {
                match res {
                    Ok(Ok(())) => None,
                    Ok(Err(err)) => Some(err.to_string()),
                    Err(join) => Some(format!("join error: {join}")),
                }
            }
            () = poll_done => None,
            () = tokio::time::sleep(Duration::from_secs(90)) => {
                Some("benchmark replay timeout (90s)".to_owned())
            }
        }
    };
    let elapsed_secs = measured_start.elapsed().as_secs_f64();
    // The status probe is FIFO behind every voice command, so its reply is the
    // moment the voice actor finished the replay.
    let mut voice_done_secs = 0.0;
    if let Some((runtime, _)) = &voice_runtime {
        let _ = tokio::time::timeout(
            Duration::from_secs(40),
            runtime.worker_status(BENCH_GUILD_ID),
        )
        .await;
        voice_done_secs = measured_start.elapsed().as_secs_f64();
    }
    let visits: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT p.user_id, c.voice_channel_id, count(*), count(p.left_at)
         FROM event_voice_presence p JOIN event_voice_channels c USING (event_id)
         GROUP BY 1, 2",
    )
    .fetch_all(&db.pool)
    .await
    .expect("read visits");
    let stored: BTreeMap<(u64, u64), (u64, u64)> = visits
        .into_iter()
        .map(|(user, channel, joins, leaves)| {
            (
                (user.parse().unwrap(), channel.parse().unwrap()),
                (joins as u64, leaves as u64),
            )
        })
        .collect();
    let expected_joins: u64 = corpus.expected_visits.values().map(|v| v.0).sum();
    let expected_leaves: u64 = corpus.expected_visits.values().map(|v| v.1).sum();
    let mut missing_joins = 0;
    let mut missing_leaves = 0;
    let mut extra_visits = 0;
    if cfg.with_voice {
        for (key, (joins, leaves)) in &corpus.expected_visits {
            let (j, l) = stored.get(key).copied().unwrap_or_default();
            missing_joins += joins.saturating_sub(j);
            missing_leaves += leaves.saturating_sub(l);
            extra_visits += j.saturating_sub(*joins) + l.saturating_sub(*leaves);
        }
        extra_visits += stored
            .keys()
            .filter(|key| !corpus.expected_visits.contains_key(key))
            .count() as u64;
    }
    let (paid_rows, paid_members, xp_total): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT member_id), COALESCE(sum(xp), 0)::bigint
         FROM xp_awards WHERE source = 'message' AND xp > 0",
    )
    .fetch_one(&db.pool)
    .await
    .expect("read awards");
    let expected_paid = if cfg.with_leveling {
        corpus.expected_paid_members.len() as i64
    } else {
        0
    };

    let runner_exited_early = runner.is_finished();
    if let Some(err) = runner_result {
        runner_error = Some(err);
    }
    if !runner_exited_early {
        let _ = shutdown_tx.send(true);
        match tokio::time::timeout(Duration::from_secs(15), &mut runner).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => {
                if runner_error.is_none() {
                    runner_error = Some(err.to_string());
                }
            }
            Ok(Err(join)) => {
                if runner_error.is_none() {
                    runner_error = Some(format!("shutdown join error: {join}"));
                }
            }
            Err(_) => {
                runner.abort();
                if runner_error.is_none() {
                    runner_error = Some("graceful shutdown timeout".to_owned());
                }
            }
        }
    }

    ws_task.abort();
    if let Some(task) = listener_task {
        task.abort();
    }
    gateway_pool.close().await;
    if let Some(pool) = listener_pool {
        pool.close().await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = sqlx::query("SELECT pg_stat_clear_snapshot()")
        .execute(&db.admin)
        .await;
    let (xact_commit_after, xact_rollback_after) = pg_db_xact_counts(&db.admin).await;

    let mut voice_outstanding = 0_u64;
    let mut voice_inbox_dropped = 0_u64;
    if let Some((runtime, _)) = &voice_runtime {
        match tokio::time::timeout(
            Duration::from_secs(5),
            runtime.worker_status(BENCH_GUILD_ID),
        )
        .await
        {
            Ok(Some(status)) => {
                if status.halted {
                    voice_outstanding += 1;
                }
                voice_outstanding += status.inbox_pending as u64;
                voice_inbox_dropped = status.inbox_overflow_dropped;
            }
            _ => {
                voice_outstanding += 1;
            }
        }
    }

    let saved_seq = poll_store
        .load()
        .await
        .expect("final checkpoint")
        .map_or(0, |s| s.sequence);
    let completed_events = saved_seq.saturating_sub(2).min(event_count as u64);
    let dropped_events = (event_count as u64).saturating_sub(completed_events);

    let leftover = pipeline.handlers().store().take_batch();
    let leftover_count = leftover.events.len()
        + leftover.activity.len()
        + leftover.bots.len()
        + leftover.snapshots.len()
        + leftover.invite_snapshots.len();
    let facts_leftover = if cfg.with_community_facts {
        pipeline.drain_facts().await.unwrap_or(1)
    } else {
        0
    };
    let outstanding_work = leftover_count as u64 + facts_leftover as u64 + voice_outstanding;

    type DurableEventRow = (
        String,
        Option<String>,
        String,
        String,
        String,
        Option<String>,
    );
    let durable_events_rows: Vec<DurableEventRow> = sqlx::query_as(
        "SELECT event_type, member_id, guild_id,
                    to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                    source, idempotency_key
             FROM events
             ORDER BY event_type, member_id NULLS FIRST, idempotency_key NULLS FIRST",
    )
    .fetch_all(&db.pool)
    .await
    .expect("read durable events");

    type DurableMemberRow = (String, bool, Option<String>, Option<String>, bool, bool);
    let durable_members_rows: Vec<DurableMemberRow> =
        sqlx::query_as(
            "SELECT member_id, is_bot,
                    to_char(first_message_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                    to_char(third_message_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
                    first_voice_at IS NOT NULL,
                    last_active_at IS NOT NULL
             FROM members
             WHERE guild_id = $1
             ORDER BY member_id",
        )
        .bind(BENCH_GUILD)
        .fetch_all(&db.pool)
        .await
        .expect("read durable members");

    let journal_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM rollback_journal WHERE table_name = 'events'")
            .fetch_one(&db.pool)
            .await
            .expect("count journal rows");

    let foreign_guild_rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM events WHERE guild_id <> $1)
              + (SELECT count(*) FROM members WHERE guild_id <> $1)",
    )
    .bind(BENCH_GUILD)
    .fetch_one(&db.pool)
    .await
    .expect("count foreign guild rows");

    let opted_out_rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM events e JOIN privacy_opt_outs p ON p.guild_id = e.guild_id AND p.member_id = e.member_id)
              + (SELECT count(*) FROM members m JOIN privacy_opt_outs p ON p.guild_id = m.guild_id AND p.member_id = m.member_id)",
    )
    .fetch_one(&db.pool)
    .await
    .expect("count opted-out rows");

    let mut mismatched_effects = 0_u64;
    if opted_out_rows != 0 {
        mismatched_effects += opted_out_rows as u64;
    }
    if foreign_guild_rows != 0 {
        mismatched_effects += foreign_guild_rows as u64;
    }
    if journal_rows != durable_events_rows.len() as i64 {
        mismatched_effects += durable_events_rows
            .len()
            .abs_diff(journal_rows.max(0) as usize) as u64;
    }

    if completed_events == event_count as u64 {
        let mut actual_msg_milestones: BTreeMap<(String, String), String> = BTreeMap::new();
        let mut actual_voice_milestones: BTreeSet<String> = BTreeSet::new();
        for (kind, member_id, _, occurred_at, _, _) in &durable_events_rows {
            if let Some(member) = member_id {
                match kind.as_str() {
                    "first_message" | "second_message" | "third_message" => {
                        actual_msg_milestones
                            .insert((kind.clone(), member.clone()), occurred_at.clone());
                    }
                    "first_voice_session" => {
                        actual_voice_milestones.insert(member.clone());
                    }
                    _ => {}
                }
            }
        }
        if actual_msg_milestones != corpus.expected_message_milestones {
            let extra = actual_msg_milestones
                .iter()
                .filter(|(k, v)| corpus.expected_message_milestones.get(*k) != Some(*v))
                .count();
            let missing = corpus
                .expected_message_milestones
                .iter()
                .filter(|(k, v)| actual_msg_milestones.get(*k) != Some(*v))
                .count();
            mismatched_effects += (extra + missing) as u64;
        }
        if actual_voice_milestones != corpus.expected_voice_milestone_members {
            let sym_diff = actual_voice_milestones
                .symmetric_difference(&corpus.expected_voice_milestone_members)
                .count();
            mismatched_effects += sym_diff as u64;
        }

        let mut actual_voice_channels: BTreeMap<u64, u64> = BTreeMap::new();
        for idx in 0..MEMBER_COUNT {
            let member_id = MEMBER_BASE_ID + idx;
            if let Some(vs) = pipeline
                .cache()
                .voice_state(Id::new(member_id), Id::new(BENCH_GUILD_ID))
            {
                actual_voice_channels.insert(member_id, vs.channel_id().get());
            }
        }
        if actual_voice_channels != corpus.expected_voice_channels {
            let diff = (0..MEMBER_COUNT)
                .filter(|idx| {
                    let id = MEMBER_BASE_ID + idx;
                    actual_voice_channels.get(&id) != corpus.expected_voice_channels.get(&id)
                })
                .count();
            mismatched_effects += diff as u64;
        }
    }

    let mut canonical_events: Vec<String> = durable_events_rows
        .iter()
        .map(|(kind, member_id, guild_id, occurred_at, source, key)| {
            let is_voice_ts = matches!(
                kind.as_str(),
                "first_voice_session" | "voice_session_start" | "voice_session_end"
            );
            let ts = if is_voice_ts {
                "<voice-ts>"
            } else {
                occurred_at.as_str()
            };
            let key_norm = if is_voice_ts {
                "<voice-key>"
            } else {
                key.as_deref().unwrap_or("")
            };
            format!("E|{kind}|{member_id:?}|{guild_id}|{ts}|{source}|{key_norm}\n")
        })
        .collect();
    canonical_events.sort();
    let mut hasher = Sha256::new();
    for line in &canonical_events {
        hasher.update(line);
    }
    for (member_id, is_bot, fm, tm, has_fv, has_la) in &durable_members_rows {
        hasher.update(format!(
            "M|{member_id}|{is_bot}|{fm:?}|{tm:?}|{has_fv}|{has_la}\n"
        ));
    }
    let effects_digest = hex::encode(hasher.finalize());

    let community_facts_rows: i64 = if cfg.with_community_facts {
        sqlx::query_scalar("SELECT count(*) FROM community_facts WHERE guild_id = $1")
            .bind(BENCH_GUILD)
            .fetch_one(&db.pool)
            .await
            .unwrap_or(-1)
    } else {
        0
    };

    let mut samples = latencies_us.lock().expect("latencies").clone();
    samples.sort_by(f64::total_cmp);
    let mean_ms = if samples.is_empty() {
        0.0
    } else {
        samples.iter().sum::<f64>() / samples.len() as f64 / 1_000.0
    };
    let throughput = if elapsed_secs > 0.0 {
        completed_events as f64 / elapsed_secs
    } else {
        0.0
    };
    let notify_commits = commit_notify_count.load(Ordering::Relaxed);
    let xact_commits = (xact_commit_after - xact_commit_before).max(0) as u64;
    let xact_rollbacks = (xact_rollback_after - xact_rollback_before).max(0) as u64;

    db.close().await;

    let mut report = json!({
        "scenario": cfg.name,
        "with_voice": cfg.with_voice,
        "with_community_facts": cfg.with_community_facts,
        "window": cfg.window,
        "use_notify": cfg.use_notify,
        "rate_per_sec": cfg.rate_per_sec,
        "events_total": event_count,
        "messages_sent": corpus.messages_sent,
        "voice_sent": corpus.voice_sent,
        "foreign_sent": corpus.foreign_sent,
        "frames_written": sent_count.load(Ordering::Acquire),
        "completed_events": completed_events,
        "dropped_events": dropped_events,
        "voice_inbox_dropped": voice_inbox_dropped,
        "outstanding_work": outstanding_work,
        "mismatched_effects": mismatched_effects,
        "runner_ok": runner_error.is_none(),
        "runner_error": runner_error,
        "elapsed_secs": (elapsed_secs * 10_000.0).round() / 10_000.0,
        "completed_events_per_sec": (throughput * 10.0).round() / 10.0,
        "latency_samples": samples.len(),
        "latency_ms": {
            "p50": (percentile_ms(&samples, 50) * 1_000.0).round() / 1_000.0,
            "p95": (percentile_ms(&samples, 95) * 1_000.0).round() / 1_000.0,
            "p99": (percentile_ms(&samples, 99) * 1_000.0).round() / 1_000.0,
            "max": (percentile_ms(&samples, 100) * 1_000.0).round() / 1_000.0,
            "mean": (mean_ms * 1_000.0).round() / 1_000.0,
        },
        "notify_commits": notify_commits,
        "pg_xact_commits": xact_commits,
        "pg_xact_rollbacks": xact_rollbacks,
        "commits_per_event": if completed_events > 0 && notify_commits > 0 {
            ((notify_commits as f64 / completed_events as f64) * 10_000.0).round() / 10_000.0
        } else {
            0.0
        },
        "durable_events": durable_events_rows.len(),
        "durable_members": durable_members_rows.len(),
        "community_facts_rows": community_facts_rows,
        "journal_rows": journal_rows,
        "opted_out_rows": opted_out_rows,
        "foreign_guild_rows": foreign_guild_rows,
        "effects_digest": effects_digest,
        "peak_rss_mib": (peak_rss_mib() * 10.0).round() / 10.0,
    });
    report["with_leveling"] = json!(cfg.with_leveling);
    report["voice_done_secs"] = json!((voice_done_secs * 10_000.0).round() / 10_000.0);
    for (name, value) in [
        ("expected_joins", expected_joins),
        ("missing_joins", missing_joins),
        ("expected_leaves", expected_leaves),
        ("missing_leaves", missing_leaves),
        ("extra_visits", extra_visits),
    ] {
        report[name] = json!(value);
    }
    for (name, value) in [
        ("expected_paid", expected_paid),
        ("paid_rows", paid_rows),
        ("paid_members", paid_members),
        ("xp_total", xp_total),
    ] {
        report[name] = json!(value);
    }
    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the explicit agent-testdb/CI test URL"]
async fn run_event_replay_bench() {
    let events: usize = std::env::var("BENCH_EVENTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000);
    let filter = std::env::var("BENCH_SCENARIO").ok();
    let window_override: Option<usize> = std::env::var("BENCH_WINDOW")
        .ok()
        .and_then(|v| v.parse().ok());
    let rate_override: Option<u64> = std::env::var("BENCH_RATE")
        .ok()
        .and_then(|v| v.parse().ok());
    let use_notify = std::env::var("BENCH_NO_NOTIFY").as_deref() != Ok("1");
    let mix = std::env::var("BENCH_MIX").unwrap_or_else(|_| "mixed".into());
    let corpus = build_corpus(events, &mix);
    let scenario = |name, with_voice, with_leveling, with_community_facts, window| ScenarioConfig {
        name,
        with_voice,
        with_community_facts,
        window,
        use_notify,
        rate_per_sec: rate_override,
        with_leveling,
    };
    let window = window_override.unwrap_or(48);
    let scenarios = [
        scenario("production_windowed", true, true, false, window),
        scenario("production_burst", true, true, false, events),
        scenario("production_facts_windowed", true, true, true, window),
        scenario("production_facts_burst", true, true, true, events),
        scenario("voice_only_runtime_windowed", true, false, false, window),
        scenario("voice_only_runtime_burst", true, false, false, events),
    ];

    for cfg in scenarios {
        if let Some(ref only) = filter {
            if !only.split(',').any(|name| name.trim() == cfg.name) {
                continue;
            }
        }
        let mut report = run_scenario(cfg, &corpus).await;
        report["mix"] = json!(mix);
        println!(
            "BENCH_JSON:{}",
            serde_json::to_string(&report).expect("json")
        );
    }
}
