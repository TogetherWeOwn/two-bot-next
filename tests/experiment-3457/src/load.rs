//! Plays the fixed minute of traffic to every server, then checks what each bot saved.

use crate::discord::Discord;
use crate::world::{self, Action};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Plan {
    pub servers: u64,
    /// Seconds of traffic before the measured part.
    pub settle: u64,
    pub measure: u64,
    pub out: String,
}

/// How long a bot may take to save what it already received once traffic stops.
const DRAIN: Duration = Duration::from_secs(30);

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
            discord.act(index, action);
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
    let mut expected = std::collections::HashSet::new();
    for (index, server) in discord.servers.iter().enumerate() {
        let messages = server.lock().unwrap().counts[Action::Message as usize];
        sent += messages;
        for count in 0..messages {
            expected.insert((
                world::guild(index as u64),
                world::person(index as u64, count),
            ));
        }
    }
    let awards: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT guild_id, member_id, channel_id, count(*) FROM xp_awards WHERE source = 'message' GROUP BY 1, 2, 3",
    )
    .fetch_all(pool)
    .await?;
    let (mut saved, mut wrong) = (0, 0);
    for (guild, member, channel, count) in awards {
        let guild: u64 = guild.parse()?;
        let owner = channel.and_then(|channel| world::owner(channel.parse().ok()?));
        saved += count;
        if owner != world::owner(guild) || !expected.contains(&(guild, member.parse()?)) {
            wrong += count;
        }
    }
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
        json!({"messages_sent": sent, "messages_saved": saved, "members_expected": expected.len(),
        "members_with_xp": levels.len(), "members_with_first_message": firsts.len(),
        "rows_for_wrong_server": wrong as u64 + strangers}),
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

    // Traffic starts once every bot has saved its READY and its server.
    loop {
        ensure!(!watching.is_finished(), "stopped watching saves");
        let settled = discord.servers.iter().all(|server| {
            let server = server.lock().unwrap();
            server.sequence == 2 && server.unsaved.is_empty()
        });
        // run.py creates this file once it holds the shared timing lock.
        if settled && std::path::Path::new("/work/go").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    println!("playing");
    let start = tokio::time::Instant::now();
    let from = start + Duration::from_secs(plan.settle);
    let stop = from + Duration::from_secs(plan.measure);
    for index in 0..plan.servers {
        tokio::spawn(play(Arc::clone(&discord), index, start, stop));
    }
    tokio::time::sleep_until(from).await;
    println!("measuring");
    tokio::time::sleep_until(stop).await;
    println!("measured");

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
