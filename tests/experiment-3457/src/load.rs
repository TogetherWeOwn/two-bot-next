//! Plays the fixed minute of traffic to every server, then checks what each bot saved.

use crate::discord::Discord;
use crate::world::{self, Action};
use anyhow::{ensure, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Plan {
    pub servers: u64,
    /// Messages each server gets before its traffic starts.
    pub fill: u64,
    /// Seconds of traffic before the measured part.
    pub settle: u64,
    pub measure: u64,
    pub out: String,
}

/// How long a bot may take to save what it already received once traffic stops.
const DRAIN: Duration = Duration::from_secs(30);

/// Servers filled at once, and messages one bot may have waiting while it is filled.
const FILLING: usize = 40;
const FILL_WINDOW: usize = 50;

type Samples = Mutex<Vec<(Instant, f64)>>;

/// Watches each server's saved position. The bot only moves it once an event's effects are stored.
async fn watch_saves(pool: PgPool, discord: Arc<Discord>, saved: Arc<Samples>) -> Result<()> {
    loop {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT guild_id, seq::bigint FROM gateway_sessions")
                .fetch_all(&pool)
                .await?;
        let now = Instant::now();
        for (guild, sequence) in rows {
            let index = world::owner(guild.parse()?).context("unknown server saved")?;
            let mut server = discord.servers[index as usize].lock().unwrap();
            while server
                .unsaved
                .front()
                .is_some_and(|(sent, _)| *sent <= sequence as u64)
            {
                let (_, at) = server.unsaved.pop_front().expect("checked");
                saved.lock().unwrap().push((at, (now - at).as_secs_f64()));
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A bot keeps the last 100 messages of every channel, so it grows for hours at the fixed traffic.
/// This takes it to its full size first.
async fn fill(discord: &Discord, index: u64, messages: u64) {
    for count in 0..messages {
        while discord.servers[index as usize]
            .lock()
            .unwrap()
            .unsaved
            .len()
            >= FILL_WINDOW
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        discord.fill(index, count);
    }
}

async fn play(
    discord: Arc<Discord>,
    index: u64,
    start: tokio::time::Instant,
    stop: tokio::time::Instant,
) {
    // Spread the servers evenly over the minute.
    let phase = Duration::from_secs(60).mul_f64(index as f64 / discord.servers.len() as f64);
    for minute in 0.. {
        for (second, action) in world::MINUTE {
            let at = start + phase + Duration::from_secs(minute * 60 + second);
            if at >= stop {
                return;
            }
            tokio::time::sleep_until(at).await;
            // Timed from when it was due, so a late sender counts against the run.
            discord.act(index, action, at.into_std());
        }
    }
}

fn summary(samples: &Samples, from: Instant, to: Instant) -> Value {
    let samples = samples.lock().unwrap();
    let mut seconds: Vec<f64> = samples
        .iter()
        .filter(|(at, _)| (from..to).contains(at))
        .map(|(_, seconds)| *seconds)
        .collect();
    seconds.sort_by(f64::total_cmp);
    let at = |share: f64| {
        let rank = (seconds.len() as f64 * share).ceil() as usize;
        seconds
            .get(rank.saturating_sub(1))
            .map(|seconds| (seconds * 1e5).round() / 100.0)
    };
    json!({"count": seconds.len(), "p50_ms": at(0.5), "p95_ms": at(0.95), "p99_ms": at(0.99), "max_ms": at(1.0),
        "over_3s": seconds.iter().filter(|seconds| **seconds > 3.0).count()})
}

/// Compares every stored row with what was sent.
async fn check_rows(pool: &PgPool, discord: &Discord) -> Result<Value> {
    let mut sent = 0;
    let mut expected = HashSet::new();
    // Messages still owed to each (server, member, channel).
    let mut owed: HashMap<(u64, u64, u64), i64> = HashMap::new();
    for (index, server) in discord.servers.iter().enumerate() {
        let messages = server.lock().unwrap().counts[Action::Message as usize];
        sent += messages;
        for count in 0..messages {
            let (guild, member) = (
                world::guild(index as u64),
                world::person(index as u64, count),
            );
            expected.insert((guild, member));
            *owed
                .entry((guild, member, world::text_channel(index as u64, count)))
                .or_default() += 1;
        }
    }
    let awards: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT guild_id, member_id, channel_id, count(*) FROM xp_awards WHERE source = 'message' GROUP BY 1, 2, 3",
    )
    .fetch_all(pool)
    .await?;
    let mut saved = 0;
    for (guild, member, channel, count) in awards {
        let channel = channel.context("award without a channel")?.parse()?;
        saved += count;
        *owed
            .entry((guild.parse()?, member.parse()?, channel))
            .or_default() -= count;
    }
    let missing: i64 = owed.values().filter(|count| **count > 0).sum();
    let unexpected: i64 = -owed.values().filter(|count| **count < 0).sum::<i64>();
    let levels: Vec<(String, String)> =
        sqlx::query_as("SELECT guild_id, member_id FROM member_levels")
            .fetch_all(pool)
            .await?;
    let firsts: Vec<(String, String)> =
        sqlx::query_as("SELECT guild_id, member_id FROM events WHERE event_type = 'first_message'")
            .fetch_all(pool)
            .await?;
    let mut strangers = 0;
    for (guild, member) in levels.iter().chain(&firsts) {
        strangers += u64::from(!expected.contains(&(guild.parse()?, member.parse()?)));
    }
    Ok(
        json!({"messages_sent": sent, "messages_saved": saved, "messages_missing": missing, "members_expected": expected.len(),
        "members_with_xp": levels.len(), "members_with_first_message": firsts.len(),
        "rows_for_wrong_server": unexpected as u64 + strangers}),
    )
}

pub async fn run(plan: Plan) -> Result<()> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(world::DATABASE_URL)
        .await?;
    let discord = Discord::new(plan.servers);
    let playing = Arc::clone(&discord);
    tokio::spawn(async move { playing.serve().await.expect("mock Discord") });
    let saved = Arc::new(Samples::default());
    let watching = tokio::spawn(watch_saves(
        pool.clone(),
        Arc::clone(&discord),
        Arc::clone(&saved),
    ));
    println!("listening");

    // Every bot has saved this many events: its READY and its server, then what filled it.
    let settled = async |sequence: u64| {
        while !discord.servers.iter().all(|server| {
            let server = server.lock().unwrap();
            server.sequence == sequence && server.unsaved.is_empty()
        }) {
            ensure!(!watching.is_finished(), "stopped watching saves");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    };
    settled(2).await?;
    futures_util::stream::iter(0..plan.servers)
        .for_each_concurrent(FILLING, |index| fill(&discord, index, plan.fill))
        .await;
    settled(2 + plan.fill).await?;
    println!("filled");
    // run.py creates this file once it holds the shared timing lock.
    while !std::path::Path::new("/work/go").exists() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    println!("playing");
    let start = tokio::time::Instant::now();
    let from = start + Duration::from_secs(plan.settle);
    let stop = from + Duration::from_secs(plan.measure);
    let mut players = tokio::task::JoinSet::new();
    for index in 0..plan.servers {
        players.spawn(play(Arc::clone(&discord), index, start, stop));
    }
    tokio::time::sleep_until(from).await;
    println!("measuring");
    tokio::time::sleep_until(stop).await;
    println!("measured");
    players.join_all().await;

    let drained = Instant::now();
    let unsaved = || {
        discord
            .servers
            .iter()
            .map(|server| server.lock().unwrap().unsaved.len())
            .sum::<usize>()
    };
    while (unsaved() > 0 || discord.open_commands() != (0, 0)) && drained.elapsed() < DRAIN {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (unanswered, uncompleted) = discord.open_commands();
    let events: u64 = discord
        .servers
        .iter()
        .map(|server| server.lock().unwrap().counts.iter().sum::<u64>())
        .sum();
    let errors = &discord.errors;
    let (from, stop) = (from.into_std(), stop.into_std());
    let result = json!({
        "servers": plan.servers,
        "measured_seconds": plan.measure,
        "events_sent": events,
        "command_first_response": summary(&discord.answered, from, stop),
        "command_finished": summary(&discord.completed, from, stop),
        "event_saved": summary(&saved, from, stop),
        "errors": {
            "bot_disconnects": errors.disconnects.load(Ordering::Relaxed),
            "events_never_saved": unsaved(),
            "commands_never_answered": unanswered,
            "commands_never_finished": uncompleted,
            "commands_failed": errors.failed_commands.load(Ordering::Relaxed),
            "replies_for_wrong_server": errors.wrong_server.load(Ordering::Relaxed),
        },
        "rows": check_rows(&pool, &discord).await?,
        "rest_calls": discord.rest_calls.load(Ordering::Relaxed),
        "unplayed_calls": *errors.unknown_calls.lock().unwrap(),
    });
    std::fs::write(&plan.out, serde_json::to_vec_pretty(&result)?)?;
    println!("done");
    // Stay up until run.py removes this container. It is still reading the box, and a bot that loses
    // Discord starts reconnecting.
    std::future::pending().await
}
