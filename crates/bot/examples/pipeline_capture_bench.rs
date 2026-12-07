//! Measure live event-store writers with the synthetic PostgreSQL pipeline.
//! Use the disposable PostgreSQL fixture in docs/pipeline-benchmark.md.

#[path = "../src/gateway_capture.rs"]
mod gateway_capture;
#[path = "../src/gateway_lifecycle_capture.rs"]
mod gateway_lifecycle_capture;

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::{sync::watch, task, time::Instant};
use tracing::{field::Visit, Event as TraceEvent, Subscriber};
use tracing_subscriber::{layer::Context, prelude::*, Layer};
use twilight_gateway::{Event, EventTypeFlags};
use two_bot::{channel_activity, event_capture};
use two_bot_core::gateway_funnel::GatewayFunnelBuffer;
use two_bot_core::gateway_session::GatewaySession;
use two_bot_cutover::gateway_session::{GatewayCapture, GatewaySessionStore, LifecycleCapture};
use two_bot_discord::{NoClassification, NoInvites, Pipeline};
use two_bot_testsupport::pipeline_integrity::{
    add_observer, completed_statement_profile, ServerDelta,
};
use two_bot_testsupport::TestDatabase;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const GUILD: u64 = 2222;
const MEMBERS: u64 = 107;
const SECONDS: u64 = 30;
const RATE: u64 = 32;

type TaskCounts = HashMap<Option<task::Id>, (u64, u64)>;

#[derive(Clone, Default)]
struct Queries(Arc<Mutex<TaskCounts>>);

#[derive(Default)]
struct Commit(bool);

impl Visit for Commit {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "summary" {
            self.0 = format!("{value:?}") == "\"COMMIT\"";
        }
    }
}

impl<S: Subscriber> Layer<S> for Queries {
    fn on_event(&self, event: &TraceEvent<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            let mut commit = Commit::default();
            event.record(&mut commit);
            let mut tasks = self.0.lock().expect("query counters");
            let (statements, commits) = tasks.entry(task::try_id()).or_default();
            *statements += 1;
            *commits += u64::from(commit.0);
        }
    }
}

impl Queries {
    fn take(&self, id: Option<task::Id>) -> (u64, u64) {
        self.0
            .lock()
            .expect("query counters")
            .remove(&id)
            .unwrap_or_default()
    }

    async fn finish(&self, worker: Option<task::JoinHandle<()>>) -> Result<(u64, u64)> {
        if let Some(worker) = worker {
            let id = worker.id();
            worker.await?;
            return Ok(self.take(Some(id)));
        }
        Ok((0, 0))
    }
}

#[derive(Default)]
struct Family {
    events: u64,
    statements: u64,
    dispatches: u64,
    batches: u64,
}

impl Family {
    fn report(&self) -> Value {
        // SQLx logs COMMIT and queues BEGIN directly, including custom BEGIN.
        let round_trips = self.statements + self.dispatches + self.batches;
        json!({
            "events": self.events, "sqlx_statements": self.statements, "db_round_trips": round_trips,
            "sqlx_statements_per_event": self.statements as f64 / self.events as f64,
            "db_round_trips_per_event": round_trips as f64 / self.events as f64,
            "dispatch_commits": self.dispatches, "capture_worker_commits": self.batches,
        })
    }
}

fn user(id: u64) -> Value {
    json!({"id":id.to_string(),"username":"bench-member","discriminator":"0","bot":false})
}

fn stamp(at_ms: i64) -> String {
    two_bot_core::format_iso_millis(at_ms).replace('Z', "+00:00")
}

fn member(id: u64, at_ms: i64) -> Value {
    json!({"guild_id":GUILD.to_string(),"user":user(id),"roles":[],
        "joined_at":stamp(at_ms),"pending":false,"deaf":false,"mute":false,"flags":0})
}

fn packet(sequence: u64, kind: &str, data: Value) -> String {
    json!({"op":0,"s":sequence,"t":kind,"d":data}).to_string()
}

fn parse(text: String) -> Result<Event> {
    twilight_gateway::parse(text, EventTypeFlags::all())?
        .map(Event::from)
        .ok_or_else(|| "synthetic dispatch not recognized".into())
}

async fn commit(
    pipeline: &Pipeline<GatewayFunnelBuffer>,
    store: &GatewaySessionStore,
    event: &Event,
    cursor: &GatewaySession,
    capture: Option<GatewayCapture>,
    lifecycle: &[LifecycleCapture],
) -> Result<()> {
    pipeline.handle_at(
        event,
        &two_bot_core::format_iso_millis(cursor.updated_at_ms),
    );
    store
        .commit_dispatch_with_captures(
            cursor,
            pipeline.handlers().store().take_batch(),
            None,
            capture,
            lifecycle,
        )
        .await?;
    Ok(())
}

fn message_payload(id: u64, channel: u64, index: u64, at_ms: i64) -> Value {
    json!({"guild_id":GUILD.to_string(),"id":id.to_string(),
    "channel_id":channel.to_string(),"author":user(100+index%MEMBERS),"timestamp":stamp(at_ms),
    "edited_timestamp":null,"type":0,"content":"synthetic benchmark message","attachments":[],
    "embeds":[],"mentions":[],"mention_roles":[],"mention_everyone":false,"pinned":false,"tts":false})
}

fn replay_event(second: u64, slot: u64, cursor: &GatewaySession) -> (&'static str, Value) {
    let at_ms = cursor.updated_at_ms;
    match slot {
        0..18 => {
            let index = 18 * second + slot;
            let channel = 10_000 + 2 * (index % 5);
            let mut message = message_payload(1_000_000 + cursor.sequence, channel, index, at_ms);
            message["timestamp"] = json!(stamp(at_ms));
            ("MESSAGE_CREATE", message)
        }
        // An edit and a delete of messages created earlier in the same second.
        // Real deletes carry no author, so attribution comes from the cache or
        // the stored create, as in the live lifecycle writer.
        18 | 19 => {
            let created = slot - 15;
            let index = 18 * second + created;
            let channel = 10_000 + 2 * (index % 5);
            let id = 1_000_000 + cursor.sequence - 15;
            if slot == 18 {
                let mut edit = message_payload(id, channel, index, at_ms);
                edit["edited_timestamp"] = json!(stamp(at_ms));
                ("MESSAGE_UPDATE", edit)
            } else {
                (
                    "MESSAGE_DELETE",
                    json!({"guild_id":GUILD.to_string(),"id":id.to_string(),
                    "channel_id":channel.to_string()}),
                )
            }
        }
        20..30 => {
            let index = 10 * second + slot - 20;
            let id = 100 + index % MEMBERS;
            let channel = (index / MEMBERS).is_multiple_of(2).then_some("10001");
            (
                "VOICE_STATE_UPDATE",
                json!({"guild_id":GUILD.to_string(),"user_id":id.to_string(),
                "channel_id":channel,"session_id":"bench-voice","deaf":false,"mute":false,
                "self_deaf":false,"self_mute":false,"self_video":false,"suppress":false,"member":member(id,at_ms)}),
            )
        }
        30 => (
            "PRESENCE_UPDATE",
            json!({"guild_id":GUILD.to_string(),"user":{"id":(100+second).to_string()},
            "status":"online","client_status":{},"activities":[]}),
        ),
        // Even seconds replay a role change, odd seconds a join. Real joins are
        // far rarer, so the join writer is measured at a deliberately high rate.
        _ if second.is_multiple_of(2) => {
            let mut data = member(100 + second, at_ms);
            data["roles"] = json!(["11"]);
            ("GUILD_MEMBER_UPDATE", data)
        }
        _ => ("GUILD_MEMBER_ADD", member(1_000 + second, at_ms)),
    }
}

async fn measure(db: &TestDatabase, observer: &TestDatabase, queries: &Queries) -> Result<Value> {
    let env = |key| std::env::var(key).ok();
    let retention = env("TWO_RETENTION_MODE");
    let member_scope = gateway_capture::deployment_guild(
        GUILD,
        env("TWO_EVENT_STORE_CAPTURE").as_deref(),
        retention.as_deref(),
    );
    let lifecycle_guild = gateway_capture::deployment_guild(
        GUILD,
        env("TWO_EVENT_STORE_LIFECYCLE").as_deref(),
        retention.as_deref(),
    );
    let lifecycle_on = lifecycle_guild.is_some();
    let channel_flag = env("TWO_EVENT_STORE_CHANNEL_ACTIVITY");
    let voice_on = event_capture::enabled(
        env("TWO_VOICE_PRESENCE_CAPTURE").as_deref(),
        retention.as_deref(),
    );
    let pool = db.pool();
    two_bot_store::migrate(pool).await?;
    let pipeline = Pipeline::new(
        GatewayFunnelBuffer::default(),
        None,
        None,
        NoInvites,
        NoClassification,
    );
    let store = GatewaySessionStore::new(pool.clone(), GUILD.to_string(), 0);
    let epoch = two_bot_core::funnel::now_millis_for_test();
    let mut cursor = GatewaySession {
        session_id: "pipeline-capture-bench".into(),
        sequence: 0,
        resume_url: "wss://gateway.discord.gg".into(),
        updated_at_ms: epoch,
    };
    for index in 0..10 {
        cursor.sequence += 1;
        pipeline.cache().update(&parse(packet(
            cursor.sequence,
            "CHANNEL_CREATE",
            json!({
                "guild_id":GUILD.to_string(),"id":(10_000+index).to_string(),
                "name":"bench-channel","type":if index % 2 == 0 {0} else {2}
            }),
        ))?);
    }
    for id in 100..100 + MEMBERS {
        cursor.sequence += 1;
        let event = parse(packet(
            cursor.sequence,
            "GUILD_MEMBER_ADD",
            member(id, epoch),
        ))?;
        commit(&pipeline, &store, &event, &cursor, None, &[]).await?;
    }
    sqlx::raw_sql("SELECT 'pipeline-accounting-start'")
        .execute(pool)
        .await?;
    queries.take(None);

    let (channel, channel_worker) =
        channel_activity::Capture::start(pool.clone(), GUILD, channel_flag.as_deref()).unzip();
    let (drained, drain) = watch::channel(false);
    let (voice, voice_worker) = voice_on
        .then(|| event_capture::Capture::start(GUILD, pool.clone(), drain))
        .unzip();

    let (mut messages, mut voice_presence, mut members) =
        (Family::default(), Family::default(), Family::default());
    let start = Instant::now();
    for index in 0..SECONDS * RATE {
        let deadline = Duration::from_secs_f64(index as f64 / RATE as f64);
        tokio::time::sleep_until(start + deadline).await;
        cursor.sequence += 1;
        cursor.updated_at_ms = epoch + deadline.as_millis() as i64;
        let (kind, data) = replay_event(index / RATE, index % RATE, &cursor);
        let text = packet(cursor.sequence, kind, data);
        // Mirror the live gateway: with lifecycle capture on, edits and deletes
        // join the dispatch commit instead of the batched channel worker.
        let activity_kind = kind
            .starts_with("MESSAGE_")
            .then(|| channel_activity::Kind::from_dispatch(kind));
        let mut lifecycle = Vec::new();
        let lifecycle_message = lifecycle_guild
            .zip(activity_kind)
            .and_then(|(guild, kind)| {
                gateway_lifecycle_capture::message(guild, kind, &text).map(|row| (guild, row))
            });
        if let (Some(kind), None, Some(capture)) = (activity_kind, &lifecycle_message, &channel) {
            capture.observe(
                kind,
                &text,
                &cursor.session_id,
                cursor.sequence,
                cursor.updated_at_ms,
            );
        }
        if let Some((guild, mut row)) = lifecycle_message {
            gateway_lifecycle_capture::attribute_message(&mut row, pipeline.cache(), guild);
            lifecycle.push(row);
        }
        let event = parse(text)?;
        if let Some(capture) = &voice {
            capture.gateway(&event, &cursor);
        }
        let family = match event {
            Event::MessageCreate(_) | Event::MessageUpdate(_) | Event::MessageDelete(_) => {
                &mut messages
            }
            Event::VoiceStateUpdate(_) | Event::PresenceUpdate(_) => &mut voice_presence,
            Event::MemberUpdate(_) | Event::MemberAdd(_) => &mut members,
            _ => return Err("unexpected replay family".into()),
        };
        family.events += 1;
        // Live presence goes to the capture queue and skips the dispatch transaction.
        if matches!(event, Event::PresenceUpdate(_)) {
            continue;
        }
        let raw = member_scope.and_then(|guild| {
            gateway_capture::translate(guild, &event, pipeline.cache(), pipeline.handlers().store())
        });
        if let Some(guild) = lifecycle_guild {
            lifecycle.extend(gateway_lifecycle_capture::dispatch(guild, &event));
        }
        commit(&pipeline, &store, &event, &cursor, raw, &lifecycle).await?;
        let (statements, commits) = queries.take(None);
        family.statements += statements;
        family.dispatches += commits;
    }
    let channel_on = channel.is_some();
    drop(channel);
    drained.send_replace(true);
    for (family, worker) in [
        (&mut messages, channel_worker),
        (&mut voice_presence, voice_worker),
    ] {
        let (statements, commits) = queries.finish(worker).await?;
        family.statements += statements;
        family.batches = commits;
    }
    let families = [&messages, &voice_presence, &members];
    let total = Family {
        events: families.iter().map(|family| family.events).sum(),
        statements: families.iter().map(|family| family.statements).sum(),
        dispatches: families.iter().map(|family| family.dispatches).sum(),
        batches: families.iter().map(|family| family.batches).sum(),
    };
    if total.dispatches != SECONDS * (RATE - 1) {
        return Err("SQLx dispatch commits disagree with replay count".into());
    }
    sqlx::raw_sql("SELECT 'pipeline-accounting-stop'")
        .execute(pool)
        .await?;
    if store.load().await?.map(|entry| entry.sequence) != Some(cursor.sequence) {
        return Err("checkpoint did not reach final dispatch".into());
    }
    let rows: BTreeMap<String, i64> =
        sqlx::query_as("SELECT event_type, count(*) FROM event_store GROUP BY event_type")
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
    // Deletes carry no author. Attribution needs the cache or a flushed create,
    // so the stored count depends on timing; the statements run either way.
    let mut checked = rows.clone();
    let deletes = checked.remove("MESSAGE_DELETE").unwrap_or_default();
    let edits = checked.remove("MESSAGE_UPDATE").unwrap_or_default();
    if deletes > SECONDS as i64
        || edits > SECONDS as i64
        || (lifecycle_on && edits != SECONDS as i64)
    {
        return Err(
            format!("edit rows ({edits}) or delete rows ({deletes}) disagree with replay").into(),
        );
    }
    let wanted = [
        ("MESSAGE_CREATE", channel_on, 18 * SECONDS),
        ("VOICE_STATE_UPDATE", voice_on, 10 * SECONDS),
        ("PRESENCE_UPDATE", voice_on, SECONDS),
        (
            "GUILD_MEMBER_UPDATE",
            member_scope.is_some(),
            SECONDS.div_ceil(2),
        ),
        ("GUILD_MEMBER_ADD", lifecycle_on, SECONDS / 2),
    ]
    .into_iter()
    .filter(|&(_, enabled, _)| enabled)
    .map(|(kind, _, count)| (kind.to_owned(), count as i64))
    .collect();
    if checked != wanted {
        return Err(format!("capture row counts disagree with replay: {rows:?}").into());
    }

    pool.close().await;
    let statements = completed_statement_profile(observer.pool(), db.name()).await?;
    let count = async |sql: &str| -> Result<i64> {
        let key: i64 = sqlx::query_scalar("SELECT hashtextextended($1, 0)")
            .bind(sql)
            .fetch_one(observer.pool())
            .await?;
        Ok(statements.get(&key).copied().unwrap_or_default())
    };
    let server = ServerDelta {
        commits: count("COMMIT").await?,
        rollbacks: count("ROLLBACK").await?,
        statements,
    };
    let commits = total.dispatches + total.batches;
    server.verify(commits, total.statements, commits)?;

    Ok(json!({
        "backend": "pg", "total": total.report(),
        "families": {"channel_activity": messages.report(), "voice_presence": voice_presence.report(),
            "member_update": members.report()},
        "capture": {"channel_activity": channel_on, "voice_presence": voice_on, "member_update": member_scope.is_some(),
            "member_lifecycle": lifecycle_on},
        "capture_rows": rows, "server_statement_calls": server.statements.values().sum::<i64>(),
        "server_commits": server.commits,
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let queries = Queries::default();
    tracing_subscriber::registry()
        .with(queries.clone())
        .try_init()?;
    let url = std::env::var("TWO_TEST_DATABASE_URL")?;
    let db = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations")).await?;
    let (db, observer) = add_observer(&url, db).await?;
    let report =
        tokio::time::timeout(Duration::from_secs(180), measure(&db, &observer, &queries)).await;
    let observer_cleanup = observer.close().await;
    db.close().await?;
    observer_cleanup?;
    let mut report = report??;
    report["disposable_databases_dropped"] = json!(true);
    writeln!(
        io::stdout().lock(),
        "{}",
        serde_json::to_string_pretty(&report)?
    )?;
    Ok(())
}

#[test]
fn report_counts_one_unlogged_begin_per_dispatch_and_worker_commit() {
    let report = Family {
        events: 4,
        statements: 17,
        dispatches: 3,
        batches: 1,
    }
    .report();
    assert_eq!(report["sqlx_statements_per_event"], 4.25);
    assert_eq!(report["db_round_trips"], 21);
    assert_eq!(report["db_round_trips_per_event"], 5.25);
}
