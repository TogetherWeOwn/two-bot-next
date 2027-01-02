//! Bounded, best-effort analytics intake. Discord effects and gateway
//! checkpoints never wait for this writer.

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::sync::watch;
use twilight_model::gateway::{
    event::Event,
    presence::{ActivityType, Status},
};
use twilight_model::id::Id;
use two_bot_core::{gateway_session::GatewaySession, voice_rooms::VoiceRoom};
use two_bot_cutover::gateway_session::GatewaySessionStore;
use two_bot_cutover::guild_dispatch_capture::event_identity::{
    self, EventIdentity, Gaps, Incoming, Place, Stretch,
};

const CAPACITY: usize = 2048;
const BATCH: usize = 256;
const CADENCE: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(4);
/// Outer bound for draining queued batches on shutdown, keeping
/// `event_capture` inside the service shutdown deadline even when every write
/// hits `WRITE_TIMEOUT` (worst case: 1 in-flight write + drain bound = 12 s).
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);

/// The saved position. This writer starts before it is known.
type Gateway = Arc<OnceLock<GatewaySessionStore>>;

#[derive(Clone)]
pub struct Capture {
    gateway: Gateway,
    guild: u64,
    sender: mpsc::Sender<Row>,
    dropped: Arc<AtomicU64>,
    health: CaptureHealth,
    gaps: Gaps,
}

const PENDING: u8 = 0;
const ACTIVE: u8 = 1;
const LOST: u8 = 2;

/// Capture becomes active after its writer commits one batch (an empty startup
/// probe counts, so a quiet guild still activates). A lost row or
/// stopped writer invalidates it for the rest of this process.
#[derive(Clone)]
pub struct CaptureHealth(Arc<HealthState>);

struct HealthState {
    writer: &'static str,
    state: AtomicU8,
}

/// Why capture stopped being complete. Logged once per writer.
#[derive(Clone, Copy)]
pub(crate) enum CaptureLoss {
    QueueFull,
    QueueClosed,
    WriteFailed,
    WriterExited,
    RoomTooLarge,
}

impl<T> From<&TrySendError<T>> for CaptureLoss {
    fn from(error: &TrySendError<T>) -> Self {
        match error {
            TrySendError::Full(_) => Self::QueueFull,
            TrySendError::Closed(_) => Self::QueueClosed,
        }
    }
}

impl CaptureLoss {
    fn as_str(self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::QueueClosed => "queue_closed",
            Self::WriteFailed => "write_failed",
            Self::WriterExited => "writer_exited",
            Self::RoomTooLarge => "room_too_large",
        }
    }
}

impl CaptureHealth {
    pub(crate) fn new(writer: &'static str) -> Self {
        Self(Arc::new(HealthState {
            writer,
            state: AtomicU8::new(PENDING),
        }))
    }

    /// Record a committed batch. A lost writer stays lost.
    pub fn committed(&self) {
        let _ =
            self.0
                .state
                .compare_exchange(PENDING, ACTIVE, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub(crate) fn invalidate(&self, loss: CaptureLoss) {
        if self.0.state.swap(LOST, Ordering::Relaxed) != LOST {
            tracing::warn!(
                writer = self.0.writer,
                reason = loss.as_str(),
                "statbot capture invalidated"
            );
        }
    }

    pub fn healthy(&self) -> bool {
        self.0.state.load(Ordering::Relaxed) == ACTIVE
    }

    pub(crate) fn pending(&self) -> bool {
        self.0.state.load(Ordering::Relaxed) == PENDING
    }

    /// A drained writer ended on purpose: inactive, but not a loss to report.
    pub(crate) fn retire(&self) {
        self.0.state.store(LOST, Ordering::Relaxed);
    }
}

pub(crate) struct CaptureWriter(pub CaptureHealth);

impl Drop for CaptureWriter {
    fn drop(&mut self) {
        self.0.invalidate(CaptureLoss::WriterExited);
    }
}

#[derive(Serialize)]
struct Row {
    user_id: String,
    dedup_key: String,
    observed_ms: i64,
    #[serde(flatten)]
    fields: Fields,
    #[serde(skip)]
    known: Option<(EventIdentity, Place)>,
}

#[derive(Serialize)]
#[serde(tag = "event_type", rename_all = "SCREAMING_SNAKE_CASE")]
enum Fields {
    PresenceUpdate {
        presence_status: Status,
        activity_type: Option<u8>,
        application_id: Option<String>,
    },
    VoiceStateUpdate {
        channel_id: Option<String>,
        mute: bool,
        deaf: bool,
        self_mute: bool,
        self_deaf: bool,
        self_video: bool,
        self_stream: bool,
        suppress: bool,
    },
    Room {
        kind: RoomEvent,
        channel_id: String,
        target_id: Option<u64>,
        occupants: Vec<u64>,
    },
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RoomEvent {
    Created,
    Renamed,
    Deleted,
    Peak,
}

/// UTC grouping for a single bounded aggregate read.
#[derive(Clone, Copy)]
pub enum RollupPeriod {
    Hour,
    Day,
}

/// Counts by guild, UTC bucket and event dimensions. Member and channel IDs
/// are absent. Application IDs are for internal reporting.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Rollup {
    pub bucket_unix: i64,
    pub event_type: String,
    pub presence_status: Option<String>,
    pub activity_type: Option<i32>,
    pub application_id: Option<String>,
    pub updates: i64,
    pub members: i64,
    pub muted: i64,
    pub deafened: i64,
    pub streaming: i64,
    pub room_peak: Option<i32>,
}

pub fn enabled(capture: Option<&str>, retention: Option<&str>) -> bool {
    capture == Some("1") && retention == Some("execute")
}

impl Capture {
    pub fn start(
        guild: u64,
        pool: PgPool,
        drained: watch::Receiver<bool>,
        gaps: Gaps,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let health = CaptureHealth::new("voice_presence");
        let writer = CaptureWriter(health.clone());
        let gateway = Gateway::default();
        let task = tokio::spawn(write_loop(
            pool,
            Arc::clone(&gateway),
            guild,
            receiver,
            dropped.clone(),
            drained,
            writer,
        ));
        let capture = Self {
            gateway,
            guild,
            sender,
            dropped,
            health,
            gaps,
        };
        (capture, task)
    }

    pub fn health(&self) -> CaptureHealth {
        self.health.clone()
    }

    /// From now on, rows are written only while the record is as `store` left it.
    pub fn follow(&self, store: GatewaySessionStore) {
        let _ = self.gateway.set(store);
    }

    pub fn gateway(
        &self,
        event: &Event,
        checkpoint: &GatewaySession,
        identity: Option<&EventIdentity>,
    ) {
        let (user, fields) = match event {
            Event::PresenceUpdate(presence) if presence.guild_id.get() == self.guild => {
                let activity = presence
                    .activities
                    .iter()
                    .filter(|activity| {
                        !matches!(
                            activity.kind,
                            ActivityType::Custom | ActivityType::Unknown(_)
                        )
                    })
                    .min_by_key(|activity| activity.kind != ActivityType::Playing);
                (
                    presence.user.id().get(),
                    Fields::PresenceUpdate {
                        presence_status: presence.status,
                        activity_type: activity.map(|activity| activity.kind.into()),
                        application_id: activity
                            .and_then(|activity| activity.application_id)
                            .map(|id| id.to_string()),
                    },
                )
            }
            Event::VoiceStateUpdate(voice) if voice.guild_id.map(Id::get) == Some(self.guild) => (
                voice.user_id.get(),
                Fields::VoiceStateUpdate {
                    channel_id: voice.channel_id.map(|id| id.to_string()),
                    mute: voice.mute,
                    deaf: voice.deaf,
                    self_mute: voice.self_mute,
                    self_deaf: voice.self_deaf,
                    self_video: voice.self_video,
                    self_stream: voice.self_stream,
                    suppress: voice.suppress,
                },
            ),
            // An outage hides events and leaves no hole in the sequence.
            Event::GuildCreate(_) | Event::GuildDelete(_) | Event::UnavailableGuild(_)
                if event.guild_id().map(Id::get) == Some(self.guild) =>
            {
                return self.gaps.add()
            }
            _ => return,
        };
        let session = hex::encode(Sha256::digest(checkpoint.session_id.as_bytes()));

        let delivery = format!(
            "voice-presence:{}:{session}:{}",
            self.guild, checkpoint.sequence
        );
        let row = Row {
            user_id: user.to_string(),
            dedup_key: event_identity::dedup_key(delivery, identity),
            observed_ms: checkpoint.updated_at_ms,
            fields,
            known: identity.cloned().map(|identity| {
                let place = Place {
                    session,
                    sequence: checkpoint.sequence,
                    gaps: self.gaps.known(),
                    cleared: 0,
                };
                (identity, place)
            }),
        };
        if let Err(error) = self.sender.try_send(row) {
            self.health.invalidate(CaptureLoss::from(&error));
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.gaps.add();
        }
    }

    pub(crate) fn room(
        &self,
        room: &VoiceRoom,
        kind: RoomEvent,
        target_id: Option<u64>,
        occupants: impl IntoIterator<Item = u64>,
    ) {
        if room.guild_id != self.guild {
            return;
        }
        let permit = match self.sender.try_reserve() {
            Ok(permit) => permit,
            Err(error) => {
                self.health.invalidate(CaptureLoss::from(&error));
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let channel = room.channel_id;
        let dedup_key = match kind {
            RoomEvent::Created => format!("jtc:create:{channel}"),
            RoomEvent::Deleted => format!("jtc:delete:{channel}"),
            RoomEvent::Renamed | RoomEvent::Peak => {
                format!("jtc:{channel}:{:032x}", rand::random::<u128>())
            }
        };
        let occupants: Vec<_> = occupants.into_iter().take(257).collect();
        if occupants.len() > 256 {
            self.health.invalidate(CaptureLoss::RoomTooLarge);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        permit.send(Row {
            user_id: room.original_creator_id.to_string(),
            observed_ms: (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64,
            dedup_key,
            fields: Fields::Room {
                kind,
                channel_id: channel.to_string(),
                target_id,
                occupants,
            },
            known: None,
        });
    }
}

/// Roll up one hour or day from retained rows so erasure is reflected on
/// the next read. The operator command gates this guild-scoped reader.
pub async fn rollup(
    pool: &PgPool,
    guild: u64,
    at: OffsetDateTime,
    period: RollupPeriod,
) -> Result<Vec<Rollup>, sqlx::Error> {
    let (unit, hours) = match period {
        RollupPeriod::Hour => ("hour", 1),
        RollupPeriod::Day => ("day", 24),
    };
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    sqlx::query("SET LOCAL statement_timeout = '3s'")
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query_as(
        "WITH two_bot_event_store_rollup_bucket AS (
             SELECT date_trunc($2, $3::timestamptz, 'UTC') AS bucket)
         SELECT extract(epoch FROM w.bucket)::bigint AS bucket_unix, e.event_type,
             e.presence_status, e.activity_type, e.application_id,
             count(*) AS updates, count(DISTINCT e.user_id) AS members,
             count(*) FILTER (WHERE e.mute OR e.self_mute) AS muted,
             count(*) FILTER (WHERE e.deaf OR e.self_deaf) AS deafened,
             count(*) FILTER (WHERE e.self_stream) AS streaming,
             max(e.room_peak_size) AS room_peak
         FROM two_bot_event_store_rollup_bucket w JOIN event_store e ON e.guild_id = $1
         LEFT JOIN guild_analytics_settings s ON s.guild_id = $1
         WHERE e.event_type IN ('PRESENCE_UPDATE', 'VOICE_STATE_UPDATE',
                   'room_created', 'room_renamed', 'room_deleted', 'room_peak')
           AND e.event_time >= w.bucket AND e.event_time < w.bucket + make_interval(hours => $4)
           AND e.event_time >= now() - interval '720 hours' AND e.event_time <= now()
           AND CASE e.event_type WHEN 'PRESENCE_UPDATE' THEN COALESCE(s.presence_enabled, true)
               ELSE COALESCE(s.voice_enabled, true) END
           AND NOT EXISTS (SELECT 1 FROM member_exclusions x
               WHERE x.guild_id = $1 AND x.member_id = e.user_id)
         GROUP BY w.bucket, e.event_type, e.presence_status, e.activity_type, e.application_id
         ORDER BY e.event_type, e.presence_status, e.activity_type, e.application_id LIMIT 513
         /*two_bot_query='event_store_rollup'*/",
    )
    .bind(guild.to_string())
    .bind(unit)
    .bind(at)
    .bind(hours)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    if rows.len() > 512 {
        return Err(sqlx::Error::InvalidArgument(
            "too many rollup groups".into(),
        ));
    }
    Ok(rows)
}

async fn write_loop(
    pool: PgPool,
    gateway: Gateway,
    guild: u64,
    mut receiver: mpsc::Receiver<Row>,
    dropped: Arc<AtomicU64>,
    mut drained: watch::Receiver<bool>,
    writer: CaptureWriter,
) {
    let guild = guild.to_string();
    let mut tick = tokio::time::interval(CADENCE);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut batch = Vec::with_capacity(BATCH);
    let mut stretch = Stretch::default();
    loop {
        tokio::select! {
            biased;
            _ = async { let _ = drained.wait_for(|closed| *closed).await; } => break,
            _ = tick.tick() => {
                while batch.len() < BATCH {
                    let Ok(row) = receiver.try_recv() else { break };
                    batch.push(row);
                }
                flush(&pool, &gateway, &guild, &mut batch, &mut stretch, &dropped, &writer.0).await;
            }
        }
    }
    drain_remaining(
        &pool,
        &gateway,
        &guild,
        &mut receiver,
        &mut batch,
        &mut stretch,
        &dropped,
        &writer.0,
        SHUTDOWN_DRAIN_TIMEOUT,
    )
    .await;
    writer.0.retire();
}

#[allow(clippy::too_many_arguments)]
async fn drain_remaining(
    pool: &PgPool,
    gateway: &Gateway,
    guild: &str,
    receiver: &mut mpsc::Receiver<Row>,
    batch: &mut Vec<Row>,
    stretch: &mut Stretch,
    dropped: &AtomicU64,
    health: &CaptureHealth,
    drain_timeout: Duration,
) {
    receiver.close();
    let timed_out = tokio::time::timeout(drain_timeout, async {
        while receiver.recv_many(batch, BATCH).await != 0 {
            flush(pool, gateway, guild, batch, stretch, dropped, health).await;
        }
    })
    .await
    .is_err();
    if timed_out {
        let mut unconfirmed = batch.len() as u64 + dropped.swap(0, Ordering::Relaxed);
        while receiver.try_recv().is_ok() {
            unconfirmed += 1;
        }
        batch.clear();
        health.invalidate(CaptureLoss::WriteFailed);
        tracing::warn!(
            task = "event_capture",
            timeout_ms = drain_timeout.as_millis() as u64,
            unconfirmed,
            "event_capture_shutdown_drain_timed_out"
        );
    }
}

async fn flush(
    pool: &PgPool,
    gateway: &Gateway,
    guild: &str,
    batch: &mut Vec<Row>,
    stretch: &mut Stretch,
    dropped: &AtomicU64,
    health: &CaptureHealth,
) {
    let mut batch_lost = 0u64;
    if !batch.is_empty() {
        match tokio::time::timeout(WRITE_TIMEOUT, insert(pool, gateway, guild, batch, stretch))
            .await
        {
            Ok(Ok(lag)) => {
                health.committed();
                if let Some(lag) = lag {
                    two_bot_core::metrics::global().set_event_store_consumer_lag_secs(lag);
                }
            }
            _ => {
                health.invalidate(CaptureLoss::WriteFailed);
                batch_lost = batch.len() as u64;
                *stretch = Stretch::default();
            }
        }
        batch.clear();
    } else if health.pending() {
        if let Ok(Ok(_)) =
            tokio::time::timeout(WRITE_TIMEOUT, insert(pool, gateway, guild, &[], stretch)).await
        {
            health.committed();
        }
    }
    let lost = batch_lost + dropped.swap(0, Ordering::Relaxed);
    if lost != 0 {
        tracing::warn!(unconfirmed = lost, "voice/presence analytics capture gap");
    }
}

async fn insert(
    pool: &PgPool,
    gateway: &Gateway,
    guild: &str,
    batch: &[Row],
    stretch: &mut Stretch,
) -> Result<Option<f64>, sqlx::Error> {
    let mut tx = match gateway.get() {
        Some(store) => store.hold_record().await?,
        None => {
            pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await?
        }
    };
    sqlx::query("SET LOCAL statement_timeout = '3s'")
        .execute(&mut *tx)
        .await?;
    two_bot_cutover::privacy::lock_analytics_settings(&mut tx, guild).await?;
    let incoming: Vec<_> = batch
        .iter()
        .map(|row| {
            let event_type = match row.fields {
                Fields::PresenceUpdate { .. } => "PRESENCE_UPDATE",
                Fields::VoiceStateUpdate { .. } => "VOICE_STATE_UPDATE",
                Fields::Room { .. } => "room",
            };
            Incoming::held(
                event_type,
                row.observed_ms * 1_000,
                row.known.as_ref(),
                stretch,
            )
        })
        .collect();
    let repeated = event_identity::repeats(&mut tx, guild, &incoming).await?;
    let batch: Vec<_> = batch
        .iter()
        .zip(repeated)
        .filter_map(|(row, repeated)| (!repeated).then_some(row))
        .collect();
    let lag = sqlx::query_scalar(
        "WITH inserted AS (
            INSERT INTO event_store (
                event_type, guild_id, user_id, target_id, dedup_key, event_time,
                presence_status, activity_type, application_id, channel_id,
                mute, deaf, self_mute, self_deaf, self_video, self_stream, suppress, room_peak_size
            )
            SELECT COALESCE('room_' || e.kind, e.event_type), $1, e.user_id, e.target_id, e.dedup_key,
                to_timestamp(e.observed_ms::double precision / 1000),
                e.presence_status, e.activity_type, e.application_id, e.channel_id,
                e.mute, e.deaf, e.self_mute, e.self_deaf, e.self_video, e.self_stream, e.suppress,
                CASE WHEN e.kind = 'peak' THEN (
                    SELECT count(*) FROM jsonb_array_elements_text(e.occupants) AS person(id)
                    WHERE NOT EXISTS (SELECT 1 FROM privacy_opt_outs o
                        WHERE o.guild_id = $1 AND o.member_id = person.id)
                      AND NOT EXISTS (SELECT 1 FROM privacy_opt_out_audit a WHERE a.guild_id = $1
                        AND a.member_id = person.id
                        AND a.opted_out_at >= to_timestamp(e.observed_ms::double precision / 1000))
                      AND NOT EXISTS (SELECT 1 FROM retention_deletion_requests d WHERE d.guild_id = $1
                        AND d.user_id = person.id AND d.status = 'completed'
                        AND d.completed_at >= to_timestamp(e.observed_ms::double precision / 1000))
                )::integer END
            FROM jsonb_to_recordset($2::jsonb) AS e(
                event_type text, user_id text, dedup_key text, observed_ms bigint,
                presence_status text, activity_type integer, application_id text, channel_id text,
                mute boolean, deaf boolean, self_mute boolean, self_deaf boolean,
                self_video boolean, self_stream boolean, suppress boolean, kind text,
                target_id text, occupants jsonb
            )
            LEFT JOIN guild_analytics_settings s ON s.guild_id = $1
            WHERE CASE e.event_type WHEN 'PRESENCE_UPDATE'
                THEN COALESCE(s.presence_enabled, true)
                ELSE COALESCE(s.voice_enabled, true) END
              AND NOT EXISTS (SELECT 1 FROM retention_guild_purge_queue q WHERE q.guild_id = $1)
              AND NOT EXISTS (
                  SELECT 1 FROM privacy_opt_out_audit a WHERE a.guild_id = $1
                    AND a.member_id IN (e.user_id, e.target_id)
                    AND a.opted_out_at >= to_timestamp(e.observed_ms::double precision / 1000)
              )
              AND NOT EXISTS (
                  SELECT 1 FROM retention_deletion_requests d WHERE d.guild_id = $1
                    AND d.user_id IN (e.user_id, e.target_id) AND d.status = 'completed'
                    AND d.completed_at >= to_timestamp(e.observed_ms::double precision / 1000)
              )
            ON CONFLICT (dedup_key) DO NOTHING
            RETURNING received_at, event_time
        )
        SELECT max(extract(epoch FROM received_at - event_time))::double precision FROM inserted",
    )
    .bind(guild)
    .bind(sqlx::types::Json(batch))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(lag)
}

#[cfg(test)]
pub(crate) mod tracing_capture {
    use std::sync::{Arc, Mutex};

    /// Plain-text log sink for one test's subscriber.
    #[derive(Clone, Default)]
    pub(crate) struct Capture(Arc<Mutex<Vec<u8>>>);

    pub(crate) struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Capture {
        pub(crate) fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync {
            let sink = Arc::clone(&self.0);
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || Sink(Arc::clone(&sink)))
                .finish()
        }

        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }
}

/// The single invalidation warning in `logs`, which must not name `member`.
#[cfg(test)]
pub(crate) fn invalidation(logs: &tracing_capture::Capture, member: &str) -> String {
    let text = logs.text();
    let warnings: Vec<_> = text
        .lines()
        .filter(|line| line.contains("statbot capture invalidated"))
        .collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(!text.contains(member) && !text.contains("sentinel"));
    warnings[0].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use two_bot_core::gateway_funnel::FunnelBatch;
    use two_bot_cutover::{
        db::CutoverDb,
        member_erasure::{erase_member, ErasureMode},
        privacy,
    };
    use two_bot_testsupport::TestDatabase;

    const GUILD: u64 = 100_000_000_000_000_001;
    const MEMBER: &str = "100000000000000002";

    #[test]
    fn capture_requires_explicit_gate_and_expiry() {
        assert!(!enabled(None, Some("execute")));
        assert!(!enabled(Some("1"), Some("dry-run")));
        assert!(enabled(Some("1"), Some("execute")));
    }

    fn local(capacity: usize) -> (Capture, mpsc::Receiver<Row>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let health = CaptureHealth::new("voice_presence");
        health.committed();
        let dropped = Arc::default();
        let capture = Capture {
            gateway: Gateway::default(),
            guild: GUILD,
            sender,
            dropped,
            health,
            gaps: Gaps::default(),
        };
        (capture, receiver)
    }

    fn presence() -> Event {
        Event::PresenceUpdate(Box::new(
            serde_json::from_value(serde_json::json!({
                "guild_id": GUILD.to_string(), "user": {"id": MEMBER}, "status": "online",
                "client_status": {}, "activities": []
            }))
            .expect("presence"),
        ))
    }

    fn cursor() -> GatewaySession {
        GatewaySession {
            session_id: "gateway-session-sentinel".into(),
            sequence: 1,
            resume_url: String::new(),
            updated_at_ms: 0,
        }
    }

    #[test]
    fn health_is_active_only_between_first_commit_and_first_loss() {
        let logs = tracing_capture::Capture::default();
        tracing::subscriber::with_default(logs.subscriber(), || {
            let health = CaptureHealth::new("voice_presence");
            assert!(!health.healthy());
            health.committed();
            health.committed();
            assert!(health.healthy());
            health.invalidate(CaptureLoss::WriteFailed);
            health.invalidate(CaptureLoss::QueueFull);
            health.committed();
            assert!(!health.healthy());
        });
        let warning = invalidation(&logs, MEMBER);
        assert!(warning.contains("WARN"));
        assert!(warning.contains(r#"writer="voice_presence" reason="write_failed""#));
    }

    #[test]
    fn dropped_events_invalidate_capture() {
        let logs = tracing_capture::Capture::default();
        tracing::subscriber::with_default(logs.subscriber(), || {
            let (capture, receiver) = local(1);
            capture.gateway(&presence(), &cursor(), None);
            assert!(capture.health().healthy());
            capture.gateway(&presence(), &cursor(), None);
            assert!(!capture.health().healthy());
            drop(receiver);
            capture.gateway(&presence(), &cursor(), None);
            assert_eq!(capture.dropped.load(Ordering::Relaxed), 2);
        });
        assert!(invalidation(&logs, MEMBER).contains(r#"reason="queue_full""#));

        let room = VoiceRoom {
            guild_id: GUILD,
            channel_id: 7,
            creator_channel_id: 8,
            owner_id: 9,
            original_creator_id: 9,
            name_seed: 0,
            created_at: String::new(),
        };
        let logs = tracing_capture::Capture::default();
        tracing::subscriber::with_default(logs.subscriber(), || {
            let (capture, receiver) = local(2);
            capture.room(&room, RoomEvent::Peak, None, 0..256);
            assert!(capture.health().healthy());
            capture.room(&room, RoomEvent::Peak, None, 0..257);
            assert_eq!(receiver.len(), 1);
            assert!(!capture.health().healthy());
        });
        assert!(invalidation(&logs, MEMBER).contains(r#"reason="room_too_large""#));

        let logs = tracing_capture::Capture::default();
        tracing::subscriber::with_default(logs.subscriber(), || {
            let (capture, receiver) = local(1);
            drop(receiver);
            capture.room(&room, RoomEvent::Created, None, []);
            assert!(!capture.health().healthy());
        });
        assert!(invalidation(&logs, MEMBER).contains(r#"reason="queue_closed""#));
    }

    #[tokio::test]
    async fn failed_flush_and_aborted_writer_invalidate_capture() {
        let logs = tracing_capture::Capture::default();
        let _logs = tracing::subscriber::set_default(logs.subscriber());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(1))
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .unwrap();
        let (capture, mut receiver) = local(1);
        capture.gateway(&presence(), &cursor(), None);
        let mut batch = Vec::new();
        receiver.recv_many(&mut batch, 1).await;
        let mut stretch = Stretch::default();
        flush(
            &pool,
            &Gateway::default(),
            "1",
            &mut batch,
            &mut stretch,
            &capture.dropped,
            &capture.health,
        )
        .await;
        assert!(batch.is_empty());
        assert!(!capture.health().healthy());
        assert!(invalidation(&logs, MEMBER).contains(r#"reason="write_failed""#));

        let logs = tracing_capture::Capture::default();
        let _logs = tracing::subscriber::set_default(logs.subscriber());
        let health = CaptureHealth::new("voice_presence");
        flush(
            &pool,
            &Gateway::default(),
            "1",
            &mut Vec::new(),
            &mut stretch,
            &AtomicU64::new(0),
            &health,
        )
        .await;
        assert!(health.pending());
        assert!(!logs.text().contains("invalidated"));

        let (close, drained) = watch::channel(false);
        let (capture, worker) = Capture::start(GUILD, pool.clone(), drained, Gaps::default());
        capture.health().committed();
        close.send_replace(true);
        worker.await.expect("writer stopped");
        assert!(!capture.health().healthy());
        assert!(!logs.text().contains("invalidated"));

        let (_close, drained) = watch::channel(false);
        let (capture, worker) = Capture::start(GUILD, pool, drained, Gaps::default());
        capture.health().committed();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(!capture.health().healthy());
        assert!(invalidation(&logs, MEMBER).contains(r#"reason="writer_exited""#));
    }

    #[tokio::test]
    async fn dispatch_capture_is_minimal_deduplicated_and_suppressed() {
        use serde_json::json;

        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none());
            return;
        };
        let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("disposable database");
        let db = CutoverDb::from_pool(fixture.pool().clone());
        let guild = GUILD.to_string();
        let (sender, mut receiver) = mpsc::channel(3);
        let capture = Capture {
            gateway: Gateway::default(),
            guild: GUILD,
            sender,
            dropped: Arc::default(),
            health: CaptureHealth::new("voice_presence"),
            gaps: Gaps::default(),
        };
        let mut cursor = GatewaySession {
            session_id: "gateway-session-sentinel".into(),
            sequence: 42,
            resume_url: String::new(),
            updated_at_ms: two_bot_core::funnel::now_millis_for_test() - 1000,
        };
        let presence_payload = json!({
            "guild_id": guild, "user": {"id": MEMBER}, "status": "online", "client_status": {},
            "activities": [
                {"name": "Custom Status", "type": 4, "state": "privacy-sentinel", "created_at": 0},
                {"name": "activity-sentinel", "type": 0, "application_id": "44", "created_at": 0}
            ]
        });
        let voice_payload = json!({
            "guild_id": guild, "channel_id": "43", "user_id": MEMBER,
            "session_id": "voice-session-sentinel", "mute": true, "deaf": false, "self_mute": false,
            "self_deaf": true, "self_video": false, "self_stream": true, "suppress": false
        });
        let presence_id = EventIdentity::of("PRESENCE_UPDATE", &presence_payload);
        let voice_id = EventIdentity::of("VOICE_STATE_UPDATE", &voice_payload);
        let presence = Event::PresenceUpdate(Box::new(
            serde_json::from_value(presence_payload).expect("presence"),
        ));
        let voice = Event::VoiceStateUpdate(Box::new(
            serde_json::from_value(voice_payload).expect("voice"),
        ));
        capture.gateway(&presence, &cursor, presence_id.as_ref());
        capture.gateway(&presence, &cursor, presence_id.as_ref());
        cursor.sequence += 1;
        capture.gateway(&voice, &cursor, voice_id.as_ref());
        capture.gateway(&voice, &cursor, voice_id.as_ref());
        assert_eq!(capture.dropped.load(Ordering::Relaxed), 1);
        let mut rows = Vec::new();
        assert_eq!(receiver.recv_many(&mut rows, 4).await, 3);
        assert!(!serde_json::to_string(&rows).unwrap().contains("sentinel"));
        let unknown = Gateway::default();
        let stretch = &mut Stretch::default();
        assert!(insert(db.pool(), &unknown, &guild, &rows, stretch)
            .await
            .unwrap()
            .is_some());
        let stored: Vec<serde_json::Value> =
            sqlx::query_scalar("SELECT to_jsonb(event_store) FROM event_store ORDER BY event_type")
                .fetch_all(db.pool())
                .await
                .expect("stored captures");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0]["presence_status"], "online");
        assert_eq!(stored[0]["activity_type"], 0);
        assert_eq!(stored[0]["application_id"], "44");
        assert_eq!(stored[1]["self_stream"], true);

        let mut settings = db.pool().begin().await.expect("settings transaction");
        privacy::lock_analytics_settings(&mut settings, &guild)
            .await
            .expect("hold settings");
        let (inserted, ()) =
            tokio::join!(insert(db.pool(), &unknown, &guild, &rows, stretch), async {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT FROM pg_locks WHERE locktype = 'advisory'
                     AND NOT granted AND database =
                         (SELECT oid FROM pg_database WHERE datname = current_database()))",
                    )
                    .fetch_one(db.pool())
                    .await
                    .expect("observe advisory wait")
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("capture reached settings lock");
                privacy::opt_out_member(&db, &guild, MEMBER, "fixture")
                    .await
                    .expect("opt out");
                settings.commit().await.expect("release settings");
            });
        assert_eq!(inserted.expect("capture completed after opt-out"), None);
        privacy::opt_back_in(&db, &guild, MEMBER)
            .await
            .expect("opt in");
        assert_eq!(
            insert(db.pool(), &unknown, &guild, &rows, stretch)
                .await
                .expect("pre-opt-out rows"),
            None
        );
        let health = CaptureHealth::new("voice_presence");
        assert!(!health.healthy());
        flush(
            db.pool(),
            &unknown,
            &guild,
            &mut rows,
            stretch,
            &AtomicU64::new(0),
            &health,
        )
        .await;
        assert!(health.healthy());
        cursor.updated_at_ms = two_bot_core::funnel::now_millis_for_test() + 1000;
        cursor.sequence += 1;
        privacy::set_analytics_settings(&db, &guild, false, true, true)
            .await
            .expect("disable presence");
        let (close, drained) = watch::channel(false);
        let (capture, worker) = Capture::start(GUILD, db.pool().clone(), drained, Gaps::default());
        tokio::time::timeout(Duration::from_secs(10), async {
            while !capture.health().healthy() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup commit");
        capture.gateway(&presence, &cursor, presence_id.as_ref());
        capture.gateway(&voice, &cursor, voice_id.as_ref());
        close.send_replace(true);
        worker.await.expect("writer drained");
        let families: Vec<String> = sqlx::query_scalar("SELECT event_type FROM event_store")
            .fetch_all(db.pool())
            .await
            .expect("only allowed family");
        assert_eq!(families, ["VOICE_STATE_UPDATE"]);

        // The same frame, but the member is erased while it waits.
        let store = GatewaySessionStore::new(db.pool().clone(), guild.clone(), 0);
        store
            .commit_dispatch(&cursor, FunnelBatch::default())
            .await
            .expect("saved position");
        let (close, drained) = watch::channel(false);
        let (capture, worker) = Capture::start(GUILD, db.pool().clone(), drained, Gaps::default());
        capture.follow(store);
        let mode = ErasureMode::Execute { actor: "fixture" };
        erase_member(db.pool(), &guild, MEMBER, mode)
            .await
            .expect("erasure");
        cursor.sequence += 1;
        capture.gateway(&voice, &cursor, voice_id.as_ref());
        close.send_replace(true);
        worker.await.expect("writer drained");
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM event_store")
            .fetch_one(db.pool())
            .await
            .expect("rows after the erasure");
        assert_eq!(left, 0);
        fixture.close().await.expect("drop disposable database");
    }

    #[tokio::test]
    async fn shutdown_drain_times_out_and_logs_unconfirmed() {
        let Ok(url) = std::env::var("TWO_TEST_DATABASE_URL") else {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none());
            return;
        };
        let fixture = TestDatabase::create(&url, &sqlx::migrate!("../cutover/migrations"))
            .await
            .expect("disposable database");
        let db = CutoverDb::from_pool(fixture.pool().clone());
        let guild = GUILD.to_string();
        let (capture, mut receiver) = local(2);
        capture.health().committed();
        capture.gateway(&presence(), &cursor(), None);
        capture.dropped.store(3, Ordering::Relaxed);
        let mut settings = db.pool().begin().await.expect("settings transaction");
        privacy::lock_analytics_settings(&mut settings, &guild)
            .await
            .expect("hold settings");
        let logs = tracing_capture::Capture::default();
        let _logs = tracing::subscriber::set_default(logs.subscriber());
        let mut batch = Vec::new();
        let mut stretch = Stretch::default();
        tokio::time::timeout(
            Duration::from_secs(2),
            drain_remaining(
                db.pool(),
                &Gateway::default(),
                &guild,
                &mut receiver,
                &mut batch,
                &mut stretch,
                &capture.dropped,
                &capture.health,
                Duration::from_millis(150),
            ),
        )
        .await
        .expect("bounded shutdown drain must return at its timeout");
        assert!(!capture.health().healthy());
        assert!(batch.is_empty());
        let logged = logs.text();
        assert!(
            logged.contains("event_capture_shutdown_drain_timed_out"),
            "{logged}"
        );
        assert!(logged.contains(r#"task="event_capture""#), "{logged}");
        assert!(logged.contains("unconfirmed=4"), "{logged}");
        settings.rollback().await.expect("release settings");
        fixture.close().await.expect("drop disposable database");
    }
}
