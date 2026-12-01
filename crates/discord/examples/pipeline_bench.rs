//! Bounded synthetic pipeline + dispatch-store measurement; disposable DB only.
//! See docs/b1-baseline.md for boundaries and reproduction, not a full-bot soak.

// Local benchmark CLI intentionally reports its JSON result to stdout.
#![allow(clippy::print_stdout)]

#[allow(dead_code)]
#[path = "../tests/common/mod.rs"]
mod common;

use anyhow::{bail, ensure, Context, Result};
use common::{MockRest, ScriptedResponse};
use futures_util::{stream::FuturesUnordered, StreamExt};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::{Event as TraceEvent, Subscriber};
use tracing_subscriber::{layer::Context as TraceContext, prelude::*, Layer};
use twilight_gateway::{Event, EventTypeFlags};
use twilight_model::id::Id;
use two_bot_core::gateway_funnel::{FunnelBatch, GatewayFunnelBuffer};
use two_bot_core::gateway_session::{DispatchAction, GatewaySession};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_discord::{ActionExecutor, NoClassification, NoInvites, Pipeline};
use two_bot_testsupport::pipeline_integrity::{
    add_observer, completed_statement_profile, verify_durable_events, ServerDelta, ServerSnapshot,
};
use two_bot_testsupport::TestDatabase;

const GUILD: u64 = 2222;
const EPOCH_MS: i64 = 1_790_812_800_000;

#[derive(Clone, Debug, PartialEq)]
struct Config {
    members: u64,
    channels: u64,
    duration_secs: u64,
    messages_per_sec: u64,
    voice_per_sec: u64,
    rest_every: u64,
}

impl Config {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let mut config = Self {
            members: 107,
            channels: 10,
            duration_secs: 30,
            messages_per_sec: 20,
            voice_per_sec: 10,
            rest_every: 30,
        };
        let mut args = args;
        while let Some(flag) = args.next() {
            let value: u64 = args
                .next()
                .context("flags require integer values")?
                .parse()?;
            match flag.as_str() {
                "--members" => config.members = value,
                "--channels" => config.channels = value,
                "--duration-secs" => config.duration_secs = value,
                "--messages-per-sec" => config.messages_per_sec = value,
                "--voice-per-sec" => config.voice_per_sec = value,
                "--rest-every" => config.rest_every = value,
                _ => bail!("unknown benchmark flag"),
            }
        }
        ensure!(
            (1..=10_000).contains(&config.members),
            "members must be 1..10000"
        );
        ensure!(
            (2..=1_000).contains(&config.channels),
            "channels must be 2..1000"
        );
        ensure!(
            (1..=120).contains(&config.duration_secs),
            "duration must be 1..120 seconds"
        );
        ensure!(
            config.messages_per_sec <= 1_000 && config.voice_per_sec <= 1_000,
            "rates must be <=1000/s"
        );
        ensure!(
            config.messages_per_sec + config.voice_per_sec > 0,
            "at least one event rate is required"
        );
        ensure!(config.events() <= 100_000, "at most 100000 measured events");
        ensure!(
            config.rest_every > 0
                && config.rest_every <= config.events()
                && config.events() / config.rest_every <= 1_000,
            "REST sampling must be 1..1000 calls"
        );
        Ok(config)
    }

    fn events(&self) -> u64 {
        self.duration_secs * (self.messages_per_sec + self.voice_per_sec)
    }
}

// SQLx emits one diagnostic per completed query, including COMMIT but not
// BEGIN (sqlx-postgres 0.9 queues BEGIN directly). No SQL text is retained.
#[derive(Clone, Default)]
struct Queries {
    statements: Arc<AtomicU64>,
    commits: Arc<AtomicU64>,
    implicit_commits: Arc<AtomicU64>,
}

impl Queries {
    fn exchanges(&self) -> u64 {
        self.statements.load(Ordering::Relaxed) + self.commits.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
struct Summary {
    explicit_commit: bool,
    implicit_commit: bool,
}

impl Visit for Summary {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "summary" {
            let summary = format!("{value:?}");
            self.explicit_commit = summary.contains("COMMIT");
            self.implicit_commit = summary.contains("WITH gateway_funnel_input_implicit ");
        }
    }
}

impl<S: Subscriber> Layer<S> for Queries {
    fn on_event(&self, event: &TraceEvent<'_>, _: TraceContext<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.statements.fetch_add(1, Ordering::Relaxed);
            let mut summary = Summary::default();
            event.record(&mut summary);
            if summary.explicit_commit {
                self.commits.fetch_add(1, Ordering::Relaxed);
            }
            if summary.implicit_commit {
                self.implicit_commits.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn dispatch(sequence: u64, kind: &str, data: Value) -> Result<Event> {
    let packet = json!({"op":0,"s":sequence,"t":kind,"d":data}).to_string();
    let parsed = twilight_gateway::parse(packet, EventTypeFlags::all())?
        .context("synthetic event not recognized")?;
    Ok(Event::from(parsed))
}

fn user(id: u64) -> Value {
    json!({"id":id.to_string(),"username":"bench-member","discriminator":"0","bot":false})
}

fn gateway_timestamp(at_ms: i64) -> String {
    // Twilight requires Discord's explicit UTC offset, not the core's Z suffix.
    two_bot_core::format_iso_millis(at_ms).replace('Z', "+00:00")
}

fn member(id: u64) -> Value {
    json!({"guild_id":GUILD.to_string(),"user":user(id),"roles":[],
        "joined_at":gateway_timestamp(EPOCH_MS),
        "pending":false,"deaf":false,"mute":false,"flags":0})
}

fn message(id: u64, channel: u64, sequence: u64, stamp: &str) -> Value {
    json!({"guild_id":GUILD.to_string(),"id":(1_000_000+sequence).to_string(),
        "channel_id":channel.to_string(),"author":user(id),"timestamp":stamp,
        "type":0,"content":"synthetic benchmark message","attachments":[],"embeds":[],
        "mentions":[],"mention_roles":[],"mention_everyone":false,"pinned":false,"tts":false})
}

fn voice(id: u64, channel: Option<u64>) -> Value {
    json!({"guild_id":GUILD.to_string(),"user_id":id.to_string(),
        "channel_id":channel.map(|c| c.to_string()),"session_id":"bench-voice",
        "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,
        "self_video":false,"suppress":false,"member":member(id)})
}

struct PreparedDispatch {
    checkpoint: GatewaySession,
    batch: FunnelBatch,
    started: Instant,
    oracle_elapsed: Duration,
}

impl PreparedDispatch {
    async fn persist(self, store: &GatewaySessionStore) -> Result<f64> {
        // Use the gateway worker's persistence entry point. The synthetic events
        // supply funnel effects only, with no jobs or additional captures.
        let (action, _) = store
            .commit_dispatch_with_captures(&self.checkpoint, self.batch, None, None, &[])
            .await?;
        ensure!(
            action == DispatchAction::Apply,
            "unexpected duplicate dispatch"
        );
        Ok(self
            .started
            .elapsed()
            .saturating_sub(self.oracle_elapsed)
            .as_secs_f64()
            * 1_000_000.0)
    }
}

fn prepare_dispatch(
    pipeline: &Pipeline<GatewayFunnelBuffer>,
    event: Event,
    sequence: u64,
    at_ms: i64,
    expected: &mut BTreeSet<String>,
) -> PreparedDispatch {
    let started = Instant::now();
    pipeline.handle_at(&event, &two_bot_core::format_iso_millis(at_ms));
    let checkpoint = GatewaySession {
        session_id: "pipeline-bench".into(),
        sequence,
        resume_url: "ws://127.0.0.1:1".into(),
        updated_at_ms: at_ms,
    };
    let batch = pipeline.handlers().store().take_batch();
    // Exclude the durability oracle's bookkeeping from handler latency.
    let oracle_started = Instant::now();
    expected.extend(batch.events.iter().map(two_bot_core::idempotency_key));
    let oracle_elapsed = oracle_started.elapsed();
    PreparedDispatch {
        checkpoint,
        batch,
        started,
        oracle_elapsed,
    }
}

#[derive(Default)]
struct DispatchMeasurements {
    latency: Vec<f64>,
    event_profile: BTreeMap<&'static str, (u64, u64)>,
}

fn attribute_exchanges(
    profile: &mut BTreeMap<&'static str, (u64, u64)>,
    window: BTreeMap<&'static str, u64>,
    exchanges: u64,
) -> Result<()> {
    // When dispatches overlap, apportion the shared exchanges by event count.
    // Give each represented kind one exchange, then allocate the remainder in
    // key order so integer rounding preserves the observed total.
    let mut remaining_exchanges = exchanges
        .checked_sub(window.len() as u64)
        .context("missing SQL exchanges for dispatches awaiting durable acknowledgement")?;
    let mut remaining_events: u64 = window.values().sum();
    for (kind, count) in window {
        let share = remaining_exchanges * count / remaining_events;
        let entry = profile.entry(kind).or_default();
        entry.0 += count;
        entry.1 += 1 + share;
        remaining_exchanges -= share;
        remaining_events -= count;
    }
    Ok(())
}

async fn collect_dispatches(
    mut incoming: mpsc::UnboundedReceiver<(&'static str, PreparedDispatch)>,
    store: &GatewaySessionStore,
    queries: &Queries,
) -> Result<DispatchMeasurements> {
    let mut measured = DispatchMeasurements::default();
    let mut pending = FuturesUnordered::new();
    let mut window = BTreeMap::new();
    let mut exchanges_before = queries.exchanges();
    loop {
        tokio::select! {
            biased;
            Some(ack) = pending.next() => {
                measured.latency.push(ack?);
                if pending.is_empty() {
                    let exchanges = queries.exchanges();
                    attribute_exchanges(
                        &mut measured.event_profile,
                        std::mem::take(&mut window),
                        exchanges - exchanges_before,
                    )?;
                    exchanges_before = exchanges;
                }
            }
            Some((kind, dispatch)) = incoming.recv() => {
                *window.entry(kind).or_default() += 1;
                pending.push(dispatch.persist(store));
            }
            else => return Ok(measured),
        }
    }
}

fn percentiles(mut samples: Vec<f64>) -> Value {
    samples.sort_by(f64::total_cmp);
    let pick = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
    json!({"p50":pick(50),"p99":pick(99)})
}

fn peak_rss_mib() -> Result<f64> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let line = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .context("Linux VmHWM measurement required")?;
    let kib: f64 = line
        .split_whitespace()
        .nth(1)
        .context("VmHWM missing value")?
        .parse()?;
    ensure!(kib > 0.0, "RSS measurement unavailable");
    Ok(kib / 1024.0)
}

async fn measure(
    config: &Config,
    db: &TestDatabase,
    observer: &TestDatabase,
    queries: &Queries,
) -> Result<Value> {
    let pipeline: Pipeline<GatewayFunnelBuffer> = Pipeline::new(
        GatewayFunnelBuffer::default(),
        None,
        None,
        NoInvites,
        NoClassification,
    );
    let store = GatewaySessionStore::new(db.pool().clone(), GUILD.to_string(), 0);
    let mock = MockRest::start(vec![], ScriptedResponse::json(200, json!({"id":"9999"}))).await;
    let executor = ActionExecutor::with_proxy("fixture-token".into(), Some(mock.origin()))
        .map_err(anyhow::Error::msg)?;
    let mut expected = BTreeSet::new();
    let mut sequence = 0;
    for index in 0..config.channels {
        sequence += 1;
        let event = dispatch(
            sequence,
            "CHANNEL_CREATE",
            json!({"guild_id":GUILD.to_string(),
            "id":(10_000+index).to_string(),"name":"bench-channel","type":if index % 2 == 0 {0} else {2}}),
        )?;
        pipeline.cache().update(&event);
    }
    for index in 0..config.members {
        sequence += 1;
        prepare_dispatch(
            &pipeline,
            dispatch(sequence, "GUILD_MEMBER_ADD", member(100 + index))?,
            sequence,
            EPOCH_MS,
            &mut expected,
        )
        .persist(&store)
        .await?;
    }
    ensure!(
        pipeline.cache().stats().guild_members(Id::new(GUILD)) == Some(config.members as usize),
        "member cache did not populate"
    );
    ensure!(
        pipeline.cache().stats().channels() == config.channels as usize,
        "channel cache did not populate"
    );

    // Flush seed/setup transaction statistics on every pool connection before
    // the observer snapshot. Keep the leases together so no backend is missed.
    let mut connections = Vec::new();
    for _ in 0..db.pool().options().get_max_connections() {
        let mut connection = db.pool().acquire().await?;
        sqlx::query("SELECT pg_stat_force_next_flush()")
            .execute(&mut *connection)
            .await?;
        connections.push(connection);
    }
    drop(connections);
    let server_before = ServerSnapshot::read(observer.pool(), db.name()).await?;
    sqlx::raw_sql("SELECT 'pipeline-accounting-start'")
        .execute(db.pool())
        .await?;
    let statements_before = queries.statements.load(Ordering::Relaxed);
    let commits_before = queries.commits.load(Ordering::Relaxed);
    let implicit_before = queries.implicit_commits.load(Ordering::Relaxed);
    let mut rest_latency = Vec::new();
    let replay_started = Instant::now();
    let mut messages = 0;
    let mut voices = 0;
    let mut voice_connected = vec![false; config.members as usize];
    // The configuration bounds the total number of submissions. Pacing keeps
    // admitting work while earlier dispatches wait for their durable ack.
    let (submit, incoming) = mpsc::unbounded_channel();
    let rate = config.messages_per_sec + config.voice_per_sec;
    let replay = async {
        for index in 0..config.events() {
            let second = index / rate;
            let slot = index % rate;
            let deadline =
                Duration::from_secs(second) + Duration::from_secs_f64(slot as f64 / rate as f64);
            tokio::time::sleep_until((replay_started + deadline).into()).await;
            sequence += 1;
            let at_ms = EPOCH_MS + 1_000 + deadline.as_millis() as i64;
            let stamp = gateway_timestamp(at_ms);
            let (kind, data) = if slot < config.messages_per_sec {
                let id = 100 + messages % config.members;
                let channel = 10_000 + 2 * (messages % config.channels.div_ceil(2));
                messages += 1;
                ("MESSAGE_CREATE", message(id, channel, sequence, &stamp))
            } else {
                let member_index = (voices % config.members) as usize;
                let connected = &mut voice_connected[member_index];
                *connected = !*connected;
                voices += 1;
                (
                    "VOICE_STATE_UPDATE",
                    voice(100 + member_index as u64, connected.then_some(10_001)),
                )
            };
            // Event construction/parsing and rate pacing are outside handler latency.
            let event = dispatch(sequence, kind, data)?;
            submit
                .send((
                    kind,
                    prepare_dispatch(&pipeline, event, sequence, at_ms, &mut expected),
                ))
                .map_err(|_| anyhow::anyhow!("dispatch collector closed before submission"))?;
            if (index + 1).is_multiple_of(config.rest_every) {
                let started = Instant::now();
                executor
                    .post_message("10000", "synthetic benchmark reply", Some(sequence))
                    .await?;
                rest_latency.push(started.elapsed().as_secs_f64() * 1_000_000.0);
            }
        }
        drop(submit);
        Ok::<_, anyhow::Error>(())
    };
    let ((), measured) = tokio::try_join!(replay, collect_dispatches(incoming, &store, queries))?;
    ensure!(
        measured.latency.len() as u64 == config.events(),
        "every measured dispatch must receive a durable acknowledgement"
    );
    let replay_secs = replay_started.elapsed().as_secs_f64();
    let statements = queries.statements.load(Ordering::Relaxed) - statements_before;
    let explicit_commits = queries.commits.load(Ordering::Relaxed) - commits_before;
    let implicit_commits = queries.implicit_commits.load(Ordering::Relaxed) - implicit_before;
    let rest_calls = executor.requests();
    ensure!(
        rest_calls == config.events() / config.rest_every,
        "unexpected REST request count"
    );
    sqlx::raw_sql("SELECT 'pipeline-accounting-stop'")
        .execute(db.pool())
        .await?;
    // Closing all writer backends drains work and publishes transaction stats.
    // Observe from another database, so no verification query contaminates this
    // window. Open the verification pool only after the server snapshot.
    db.pool().close().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let active: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = $1")
                    .bind(db.name())
                    .fetch_one(observer.pool())
                    .await?;
            if active == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await
    .context("writer backends did not drain")??;
    let statistics = ServerSnapshot::read(observer.pool(), db.name())
        .await?
        .delta(&server_before)?;
    let verification = db.independent_pool().await?;
    verify_durable_events(&verification, &expected).await?;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&verification)
        .await?;
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM members")
        .fetch_one(&verification)
        .await?;
    ensure!(
        rows >= (config.members * 2) as i64 && members == config.members as i64,
        "durable effects missing"
    );
    // Verification is outside the measured query window. Refuse a report
    // that silently measured journal failures or incomplete/duplicate evidence.
    let (journal_rows, journaled_events): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT e.id)
         FROM rollback_journal j JOIN events e ON j.row_identity = e.id::text
         WHERE j.table_name = 'events' AND j.op = 'insert' AND j.pre_image IS NULL",
    )
    .fetch_one(&verification)
    .await?;
    ensure!(
        journal_rows == rows && journaled_events == rows,
        "benchmark requires exactly one insert journal entry per durable event"
    );
    let checkpoint = GatewaySessionStore::new(verification, GUILD.to_string(), 0)
        .load()
        .await?
        .context("checkpoint missing")?;
    ensure!(
        checkpoint.sequence == sequence,
        "checkpoint did not reach final dispatch"
    );
    let peak = peak_rss_mib()?;
    // Preserve the historical workload/row-verification RSS boundary. Completion
    // log buffering/JSON decoding is new oracle work, not workload memory.
    let server = ServerDelta {
        commits: statistics
            .commits
            .checked_sub(2)
            .context("missing boundary transactions")?,
        rollbacks: statistics.rollbacks,
        statements: completed_statement_profile(observer.pool(), db.name()).await?,
    };
    if implicit_commits == 0 {
        server.verify(config.events(), statements, explicit_commits)?;
    } else {
        ensure!(
            explicit_commits == 0,
            "mixed implicit and explicit checkpoint transactions"
        );
        server.verify_implicit(config.events(), statements, implicit_commits)?;
    }
    mock.shutdown().await;
    Ok(json!({
        "schema_version":1,
        "workload":{
            "members":config.members,"channels":config.channels,"duration_secs":config.duration_secs,
            "messages_per_sec":config.messages_per_sec,"voice_per_sec":config.voice_per_sec,
            "rest_every":config.rest_every,"profile":"debug","handler":"twilight-funnel+dispatch-commit",
            "db_accounting":"sqlx-completed-statements+unlogged-BEGIN"
        },
        "metrics":{
            "peak_rss_mib":peak,"handler_latency_us":percentiles(measured.latency),
            "db_round_trips_per_event":(statements + explicit_commits) as f64 / config.events() as f64,
            "mock_rest_latency_us":if rest_latency.is_empty() {Value::Null} else {percentiles(rest_latency)},
            "replay_secs":replay_secs
        },
        "evidence":{
            "measured_events":config.events(),"messages":messages,"voice_updates":voices,
            "sqlx_statements":statements,"begin_exchanges":explicit_commits,
            "commits":explicit_commits + implicit_commits,"implicit_commits":implicit_commits,
            "mock_rest_calls":rest_calls,"durable_events":rows,"durable_members":members,
            "journal_rows":journal_rows,"journaled_events":journaled_events,
            "expected_durable_events":expected.len(),"every_event_durable_after_drain":true,
            "server_xact_commit":server.commits,"server_xact_rollback":server.rollbacks,
            "server_statement_calls":server.statements.values().sum::<i64>(),
            "server_statement_profile":server.statements,"event_statement_profile":measured.event_profile,
            "server_observer_transactions":2,
            "pg_stat_statements_profile":statistics.statements,
            "cached_members":pipeline.cache().stats().guild_members(Id::new(GUILD)),
            "cached_channels":pipeline.cache().stats().channels(),"checkpoint_sequence":sequence
        }
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let process_started = Instant::now();
    let config = Config::parse(std::env::args().skip(1))?;
    let queries = Queries::default();
    tracing_subscriber::registry()
        .with(queries.clone())
        .try_init()?;
    let raw = std::env::var("TWO_TEST_DATABASE_URL")
        .context("explicit TWO_TEST_DATABASE_URL required; no fallback")?;
    // The current store relies on its caller for dispatch order. A FIFO
    // single-connection pool preserves that order while allowing overlapping
    // submissions to a future writer that coalesces before acquiring a lease.
    let db = TestDatabase::create_with_max_connections(
        &raw,
        &sqlx::migrate!("../cutover/migrations"),
        1,
    )
    .await?;
    let (db, observer) = add_observer(&raw, db).await?;
    let measured = tokio::time::timeout(Duration::from_secs(180), async {
        sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
            .execute(observer.pool())
            .await
            .context("observer requires pg_stat_statements on the disposable server")?;
        // Production applies both chains. Without the store chain every
        // journal write takes the savepoint failure path, not the measured
        // success path. Keep setup inside the timeout and teardown on errors.
        two_bot_store::migrate(db.pool())
            .await
            .context("store migrations required for benchmark journal coverage")?;
        measure(&config, &db, &observer, &queries).await
    })
    .await;
    let observer_cleanup = observer.close().await;
    db.close()
        .await
        .context("verify disposable database teardown")?;
    observer_cleanup.context("verify disposable observer database teardown")?;
    let mut report = measured.context("benchmark exceeded 180 seconds")??;
    let elapsed = process_started.elapsed().as_secs_f64();
    ensure!(
        elapsed < 240.0,
        "benchmark exceeded 240 second command budget"
    );
    report["metrics"]["command_secs"] = json!(elapsed);
    report["evidence"]["disposable_database_dropped"] = json!(true);
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_bounded_profiles() {
        let default = Config::parse(std::iter::empty()).unwrap();
        assert_eq!(default.events(), 900);
        for args in [
            vec!["--members", "0"],
            vec!["--channels", "1"],
            vec!["--duration-secs", "121"],
            vec!["--messages-per-sec", "1001"],
            vec!["--rest-every", "0"],
            vec!["--unknown", "1"],
            vec!["--members"],
        ] {
            assert!(Config::parse(args.into_iter().map(str::to_owned)).is_err());
        }
    }

    #[test]
    fn exact_nearest_rank_percentiles() {
        let result = percentiles((1..=100).rev().map(f64::from).collect());
        assert_eq!(result, json!({"p50":50.0,"p99":99.0}));
    }

    #[test]
    fn overlapping_dispatches_share_exchanges_without_double_counting() {
        let mut profile = BTreeMap::new();
        let mixed = BTreeMap::from([("MESSAGE_CREATE", 2), ("VOICE_STATE_UPDATE", 1)]);
        attribute_exchanges(&mut profile, mixed, 8).unwrap();
        let single = BTreeMap::from([("VOICE_STATE_UPDATE", 1)]);
        attribute_exchanges(&mut profile, single, 10).unwrap();
        assert_eq!(
            profile,
            BTreeMap::from([("MESSAGE_CREATE", (2, 5)), ("VOICE_STATE_UPDATE", (2, 13))])
        );
    }

    #[test]
    fn synthetic_dispatches_parse_and_populate_cache() {
        let pipeline: Pipeline<GatewayFunnelBuffer> = Pipeline::new(
            GatewayFunnelBuffer::default(),
            None,
            None,
            NoInvites,
            NoClassification,
        );
        pipeline.handle_at(
            &dispatch(1, "GUILD_MEMBER_ADD", member(100)).unwrap(),
            &two_bot_core::format_iso_millis(EPOCH_MS),
        );
        pipeline.handle_at(
            &dispatch(
                2,
                "MESSAGE_CREATE",
                message(100, 10000, 2, &gateway_timestamp(EPOCH_MS)),
            )
            .unwrap(),
            &two_bot_core::format_iso_millis(EPOCH_MS),
        );
        pipeline.handle_at(
            &dispatch(3, "VOICE_STATE_UPDATE", voice(100, Some(10001))).unwrap(),
            &two_bot_core::format_iso_millis(EPOCH_MS),
        );
        assert_eq!(
            pipeline.cache().stats().guild_members(Id::new(GUILD)),
            Some(1)
        );
        assert!(!pipeline.handlers().store().take_batch().events.is_empty());
    }
}
