//! Guild-scoped metadata capture over the existing event-store privacy fence.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::types::Json;
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::mpsc::{self, error::TrySendError};
use twilight_model::{
    id::{marker::GenericMarker, Id},
    util::Timestamp,
};
use two_bot_core::metrics::{self, ChannelActivityDropReason, Metrics};
use two_bot_cutover::{
    gateway_session::GatewaySessionStore,
    guild_dispatch_capture::event_identity::{self, EventIdentity, Gaps, Incoming, Place, Stretch},
    privacy::lock_analytics_settings,
    retention::ANALYTICS_RAW_RETENTION_DAYS,
};

use crate::event_capture::{CaptureHealth, CaptureLoss, CaptureWriter};

type Snowflake = Id<GenericMarker>;
const QUEUE: usize = 2_048;
const BATCH: usize = 128;
const BATCH_LINGER: Duration = Duration::from_secs(1);
const PROBE_RETRY: Duration = Duration::from_secs(5);
const MAX_CLEARED: usize = 1_000;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Kind {
    MessageCreate,
    MessageUpdate,
    MessageDelete,
    MessageReactionAdd,
    MessageReactionRemove,
    ThreadCreate,
    ThreadUpdate,
    ThreadDelete,
    ThreadListSync,
    ThreadMemberUpdate,
    // These leave no row here. They end what a later event can repeat.
    MessageReactionRemoveAll,
    MessageReactionRemoveEmoji,
    GuildCreate,
    GuildDelete,
    #[serde(other)]
    Other,
}

impl Kind {
    pub fn from_dispatch(name: &str) -> Self {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(name))
            .unwrap_or(Self::Other)
    }

    fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|name| name.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    d: T,
}

#[derive(Deserialize)]
struct ListSync {
    guild_id: Snowflake,
    threads: Vec<Metadata>,
}

#[derive(Deserialize)]
struct Author {
    id: Snowflake,
}

#[derive(Deserialize, Serialize)]
struct ThreadState {
    archived: Option<bool>,
    locked: Option<bool>,
    invitable: Option<bool>,
}

#[derive(Deserialize)]
struct Metadata {
    guild_id: Option<Snowflake>,
    id: Option<Snowflake>,
    channel_id: Option<Snowflake>,
    message_id: Option<Snowflake>,
    parent_id: Option<Snowflake>,
    owner_id: Option<Snowflake>,
    author: Option<Author>,
    user_id: Option<Snowflake>,
    timestamp: Option<Timestamp>,
    thread_metadata: Option<ThreadState>,
}

#[derive(Serialize)]
struct Row {
    event_type: Kind,
    channel_id: Snowflake,
    message_id: Option<Snowflake>,
    thread_id: Option<Snowflake>,
    parent_id: Option<Snowflake>,
    user_id: Option<Snowflake>,
    event_us: i64,
    dedup_key: String,
    #[serde(flatten)]
    state: Option<ThreadState>,
    #[serde(skip)]
    known: Option<(EventIdentity, Place)>,
}

/// The last sequence that cleared the reactions of a message, by message. The gateway commit stores the
/// clears and can be behind this writer.
#[derive(Default)]
struct Cleared {
    /// The sequences are from after this gap.
    gaps: u64,
    messages: HashMap<Snowflake, u64>,
}

pub struct Capture {
    guild: Snowflake,
    sender: mpsc::Sender<Row>,
    metrics: &'static Metrics,
    health: CaptureHealth,
    gaps: Gaps,
    cleared: Mutex<Cleared>,
}

impl Capture {
    /// Rows are written only while the record is as `gateway` left it.
    pub fn start(
        gateway: GatewaySessionStore,
        guild: u64,
        flag: Option<&str>,
        gaps: Gaps,
    ) -> Option<(Self, tokio::task::JoinHandle<()>)> {
        if flag != Some("1") {
            return None;
        }
        let guild = Snowflake::new_checked(guild)?;
        let (sender, receiver) = mpsc::channel(QUEUE);
        let metrics = metrics::global();
        let health = CaptureHealth::new("channel_activity");
        let writer = CaptureWriter(health.clone());
        let task = tokio::spawn(write_batches(
            gateway,
            guild.to_string(),
            receiver,
            metrics,
            writer,
        ));
        Some((
            Self {
                guild,
                sender,
                metrics,
                health,
                gaps,
                cleared: Mutex::default(),
            },
            task,
        ))
    }

    pub fn health(&self) -> CaptureHealth {
        self.health.clone()
    }

    /// Returns whether a valid guild-scoped partial edit was recognized, even
    /// when the analytics queue is full. Twilight requires a complete message.
    pub fn observe(
        &self,
        kind: Kind,
        text: &str,
        session: &str,
        sequence: u64,
        at_ms: i64,
    ) -> bool {
        self.observe_since(kind, text, session, sequence, at_ms, 0)
    }

    /// The receiver knows when a permission change could have hidden a removal.
    pub fn observe_since(
        &self,
        kind: Kind,
        text: &str,
        session: &str,
        sequence: u64,
        at_ms: i64,
        visible_since: u64,
    ) -> bool {
        let Some(rows) = project(self, kind, text, session, sequence, at_ms) else {
            return false;
        };
        match self.sender.try_reserve_many(rows.len()) {
            Ok(permits) => {
                for (mut row, permit) in rows.zip(permits) {
                    if matches!(
                        kind,
                        Kind::MessageReactionAdd
                            | Kind::MessageReactionRemove
                            | Kind::ThreadMemberUpdate
                    ) {
                        if let Some((id, _)) = &mut row.known {
                            id.visible_since = visible_since;
                        }
                    }
                    permit.send(row);
                }
            }
            Err(error) => {
                self.health.invalidate(CaptureLoss::from(&error));
                self.gaps.add();
                let reason = match error {
                    TrySendError::Full(()) => ChannelActivityDropReason::QueueFull,
                    TrySendError::Closed(()) => ChannelActivityDropReason::QueueClosed,
                };
                self.metrics
                    .channel_activity_drop(reason, rows.len() as u64);
                self.metrics.db_error("other");
            }
        }
        kind == Kind::MessageUpdate
    }

    /// The clears after the last gap.
    fn cleared(&self) -> MutexGuard<'_, Cleared> {
        let mut cleared = self.cleared.lock().unwrap_or_else(PoisonError::into_inner);
        let gaps = self.gaps.known();
        if cleared.gaps != gaps {
            *cleared = Cleared {
                gaps,
                ..Cleared::default()
            };
        }
        cleared
    }

    fn clear(&self, message: Snowflake, sequence: u64) {
        if self.cleared().messages.len() == MAX_CLEARED {
            self.gaps.add();
        }
        self.cleared().messages.insert(message, sequence);
    }

    fn place(&self, session: String, sequence: u64, message: Option<Snowflake>) -> Place {
        let cleared = self.cleared();
        Place {
            session,
            sequence,
            gaps: cleared.gaps,
            cleared: message
                .and_then(|id| cleared.messages.get(&id).copied())
                .unwrap_or(0),
        }
    }
}

fn project(
    capture: &Capture,
    kind: Kind,
    text: &str,
    session: &str,
    sequence: u64,
    at_ms: i64,
) -> Option<std::vec::IntoIter<Row>> {
    if kind == Kind::Other {
        return None;
    }
    let guild = capture.guild;
    // Discord reuses sequence numbers across sessions. Keep only a digest of
    // the opaque session ID. A row ID distinguishes fan-out within a dispatch.
    let session = hex::encode(Sha256::digest(session.as_bytes()));
    let delivery = format!("activity:dispatch:{guild}:{session}:{sequence}");
    let rows = if kind == Kind::ThreadListSync {
        let Envelope { d }: Envelope<ListSync> = serde_json::from_str(text).ok()?;
        if d.guild_id != guild {
            return None;
        }
        d.threads
            .into_iter()
            .filter(|thread| thread.guild_id.is_none_or(|id| id == guild))
            .filter_map(|thread| row(guild, kind, thread, &delivery, at_ms, None))
            .collect()
    } else {
        let Envelope { d }: Envelope<Metadata> = serde_json::from_str(text).ok()?;
        if matches!(kind, Kind::GuildCreate | Kind::GuildDelete) {
            // An outage hides events and leaves no hole in the sequence.
            if d.id == Some(guild) {
                capture.gaps.add();
            }
            return None;
        }
        if d.guild_id != Some(guild) {
            return None;
        }
        let known = match kind {
            // The two creations carry their own id as the key.
            Kind::MessageCreate | Kind::ThreadCreate => None,
            Kind::MessageReactionRemoveAll | Kind::MessageReactionRemoveEmoji => {
                capture.clear(d.message_id?, sequence);
                return None;
            }
            _ => EventIdentity::of_dispatch(&kind.name(), text)
                .map(|identity| (identity, capture.place(session, sequence, d.message_id))),
        };
        vec![row(guild, kind, d, &delivery, at_ms, known)?]
    };
    Some(rows.into_iter())
}

fn row(
    guild: Snowflake,
    kind: Kind,
    d: Metadata,
    delivery: &str,
    at_ms: i64,
    known: Option<(EventIdentity, Place)>,
) -> Option<Row> {
    use Kind::*;
    let (channel, message, thread, user) = match kind {
        MessageCreate => (d.channel_id?, d.id, None, Some(d.author.as_ref()?.id)),
        MessageUpdate | MessageDelete => (d.channel_id?, Some(d.id?), None, d.author.map(|a| a.id)),
        MessageReactionAdd | MessageReactionRemove => (d.channel_id?, None, None, Some(d.user_id?)),
        ThreadCreate | ThreadUpdate | ThreadListSync => (d.id?, None, d.id, Some(d.owner_id?)),
        ThreadDelete => (d.id?, None, d.id, None),
        ThreadMemberUpdate => (d.id?, None, d.id, Some(d.user_id?)),
        _ => return None,
    };
    let event_us = if kind == MessageCreate {
        d.timestamp?.as_micros()
    } else {
        at_ms * 1_000
    };
    let dedup_key = match kind {
        MessageCreate => format!("activity:message:{guild}:{channel}:{}", message?),
        ThreadCreate => format!("activity:thread:{guild}:{channel}"),
        ThreadListSync => format!("{delivery}:{channel}"),
        _ => {
            let identity = known.as_ref().map(|(identity, _)| identity);
            event_identity::dedup_key(delivery.to_owned(), identity)
        }
    };
    Some(Row {
        event_type: kind,
        channel_id: channel,
        message_id: message,
        thread_id: thread,
        parent_id: thread.and(d.parent_id),
        user_id: user,
        event_us,
        dedup_key,
        state: d.thread_metadata.filter(|_| thread.is_some()),
        known,
    })
}

async fn write_batches(
    gateway: GatewaySessionStore,
    guild: String,
    mut receiver: mpsc::Receiver<Row>,
    metrics: &Metrics,
    writer: CaptureWriter,
) {
    let mut rows = Vec::with_capacity(BATCH);
    let mut stretch = Stretch::default();
    while writer.0.pending() && receiver.is_empty() && !receiver.is_closed() {
        let probe =
            tokio::time::timeout(WRITE_TIMEOUT, insert(&gateway, &guild, &[], &mut stretch)).await;
        if matches!(probe, Ok(Ok(()))) {
            writer.0.committed();
        } else {
            tokio::time::sleep(PROBE_RETRY).await;
        }
    }
    while receive_batch(&mut receiver, &mut rows).await {
        let result =
            tokio::time::timeout(WRITE_TIMEOUT, insert(&gateway, &guild, &rows, &mut stretch))
                .await;
        if matches!(result, Ok(Ok(()))) {
            writer.0.committed();
        } else {
            writer.0.invalidate(CaptureLoss::WriteFailed);
            stretch = Stretch::default();
            metrics
                .channel_activity_drop(ChannelActivityDropReason::WriteFailed, rows.len() as u64);
            metrics.db_error("other");
        }
        rows.clear();
    }
    writer.0.retire();
}

async fn receive_batch(receiver: &mut mpsc::Receiver<Row>, rows: &mut Vec<Row>) -> bool {
    if receiver.recv_many(rows, BATCH).await == 0 {
        return false;
    }

    let deadline = tokio::time::sleep(BATCH_LINGER);
    tokio::pin!(deadline);
    while rows.len() < BATCH {
        let remaining = BATCH - rows.len();
        let received = tokio::select! {
            biased;
            () = &mut deadline => break,
            received = receiver.recv_many(rows, remaining) => received,
        };
        if received == 0 {
            break;
        }
    }
    true
}

async fn insert(
    gateway: &GatewaySessionStore,
    guild: &str,
    rows: &[Row],
    stretch: &mut Stretch,
) -> Result<(), sqlx::Error> {
    let mut tx = gateway.hold_record().await?;
    lock_analytics_settings(&mut tx, guild).await?;
    event_identity::take_turns(&mut tx, guild).await?;
    let names: Vec<_> = rows.iter().map(|row| row.event_type.name()).collect();
    let incoming: Vec<_> = rows
        .iter()
        .zip(&names)
        .map(|(row, name)| Incoming::held(name, row.event_us, row.known.as_ref(), stretch))
        .collect();
    let repeated = event_identity::repeats(&mut tx, guild, &incoming).await?;
    let rows: Vec<_> = rows
        .iter()
        .zip(repeated)
        .filter_map(|(row, repeated)| (!repeated).then_some(row))
        .collect();
    sqlx::query(
        "WITH batch AS (
           SELECT *, LEAST(to_timestamp(event_us / 1000000.0), statement_timestamp()) AS event_time
           FROM jsonb_to_recordset($1) AS r(event_type text, channel_id text, message_id text,
                thread_id text, parent_id text, user_id text, event_us bigint, dedup_key text,
                archived boolean, locked boolean, invitable boolean)
         ), recent AS (
           SELECT *, CASE WHEN user_id IS NULL THEN CASE
             WHEN message_id IS NOT NULL THEN 'activity:message:' || $2 || ':' || channel_id || ':' || message_id
             WHEN event_type = 'THREAD_DELETE' THEN 'activity:thread:' || $2 || ':' || channel_id
           END END AS origin
           FROM batch WHERE event_time >= statement_timestamp() - $3 * interval '24 hours'
             AND COALESCE((SELECT activity_enabled FROM guild_analytics_settings WHERE guild_id = $2), true)
         ), attributed AS (
           SELECT b.*, COALESCE(b.user_id, stored.user_id, arrived.user_id) AS member
           FROM recent b
           LEFT JOIN event_store stored ON stored.dedup_key = b.origin
           LEFT JOIN LATERAL (SELECT user_id FROM recent a WHERE a.dedup_key = b.origin
                              LIMIT 1) arrived ON stored.user_id IS NULL
         )
         INSERT INTO event_store (event_type, guild_id, channel_id, message_id, thread_id,
                                  parent_id, user_id, event_time, dedup_key, archived, locked, invitable)
         SELECT event_type, $2, channel_id, message_id, thread_id, parent_id, member,
                event_time, dedup_key, archived, locked, invitable
         FROM attributed WHERE member IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM retention_deletion_requests d WHERE d.guild_id = $2
                 AND d.user_id = attributed.member AND d.status = 'completed'
                 AND d.completed_at >= attributed.event_time
           )
         ON CONFLICT (dedup_key) DO NOTHING",
    )
    .bind(Json(rows))
    .bind(guild)
    .bind(f64::from(ANALYTICS_RAW_RETENTION_DAYS))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_capture::{invalidation, tracing_capture};

    use futures_util::FutureExt;
    use serde_json::{json, Value};
    use std::pin::pin;

    use sqlx::PgPool;
    use tokio::time::Instant;
    use two_bot_cutover::{
        privacy::{opt_out_member, set_analytics_settings},
        CutoverDb,
    };

    const GUILD: &str = "100000000000000001";
    const USER: &str = "200000000000000001";

    fn packet(extra: Value) -> String {
        let mut data = json!({"guild_id": GUILD, "id": "3", "channel_id": "4",
            "content": "never-store-this", "message_author_id": "9"});
        data.as_object_mut()
            .unwrap()
            .append(&mut extra.as_object().unwrap().clone());
        json!({"d": data}).to_string()
    }

    fn queue(capacity: usize) -> (Capture, mpsc::Receiver<Row>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let guild = GUILD.parse().unwrap();
        (
            Capture {
                guild,
                sender,
                metrics: metrics::global(),
                health: CaptureHealth::new("channel_activity"),
                gaps: Gaps::default(),
                cleared: Mutex::default(),
            },
            receiver,
        )
    }

    fn enqueue(capture: &Capture, sequences: std::ops::Range<u64>) {
        let text = packet(json!({"author": {"id": USER}}));
        for sequence in sequences {
            assert!(capture.observe(Kind::MessageUpdate, &text, "session", sequence, 0));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_flushes_a_partial_batch_without_waiting() {
        let (capture, mut receiver) = queue(QUEUE);
        let mut rows = Vec::new();
        enqueue(&capture, 0..1);
        let started = Instant::now();
        {
            let mut batch = pin!(receive_batch(&mut receiver, &mut rows));
            assert!(batch.as_mut().now_or_never().is_none());
            enqueue(&capture, 1..2);
            drop(capture);
            assert_eq!(batch.as_mut().now_or_never(), Some(true));
        }
        assert_eq!(Instant::now(), started);
        assert_eq!(rows.len(), 2);
        rows.clear();
        assert!(!receive_batch(&mut receiver, &mut rows).await);
    }

    fn thread_sync(threads: usize) -> String {
        let threads: Vec<_> = (1..=threads)
            .map(|id| json!({"id": id.to_string(), "owner_id": USER}))
            .collect();
        json!({"d": {"guild_id": GUILD, "threads": threads}}).to_string()
    }

    #[test]
    fn a_dropped_dispatch_ends_active_capture() {
        // Every thread of a large sync is queued. One that cannot fit is a loss.
        let (capture, receiver) = queue(QUEUE);
        capture.health.committed();
        capture.observe(Kind::ThreadListSync, &thread_sync(1_001), "session", 1, 0);
        assert_eq!(receiver.len(), 1_001);
        assert!(capture.health().healthy());

        for (threads, closed, reason) in
            [(QUEUE + 1, false, "queue_full"), (1, true, "queue_closed")]
        {
            let logs = tracing_capture::Capture::default();
            tracing::subscriber::with_default(logs.subscriber(), || {
                let (capture, receiver) = queue(QUEUE);
                capture.health.committed();
                let _open = (!closed).then_some(receiver);
                capture.observe(Kind::ThreadListSync, &thread_sync(threads), "session", 1, 0);
                assert!(!capture.health().healthy(), "{reason}");
            });
            assert!(invalidation(&logs, USER)
                .contains(&format!(r#"writer="channel_activity" reason="{reason}""#)));
        }
    }

    #[tokio::test]
    async fn a_failed_batch_ends_active_capture() {
        let logs = tracing_capture::Capture::default();
        let _logs = tracing::subscriber::set_default(logs.subscriber());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(1))
            .connect_lazy("postgres://agent_test@127.0.0.1:1/agent_test")
            .unwrap();
        let (capture, receiver) = queue(QUEUE);
        let health = capture.health();
        health.committed();
        enqueue(&capture, 0..1);
        drop(capture);
        let writer = CaptureWriter(health.clone());
        let gateway = GatewaySessionStore::new(pool, GUILD.to_owned(), 0);
        write_batches(
            gateway,
            GUILD.to_owned(),
            receiver,
            metrics::global(),
            writer,
        )
        .await;
        assert!(!health.healthy());
        // The failed batch is the reason, not the writer that ends after it.
        assert!(invalidation(&logs, USER).contains(r#"reason="write_failed""#));
    }

    #[tokio::test]
    async fn live_writer_follows_dedup_opt_out_and_expiry() {
        let url =
            std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test database required");
        let db = two_bot_testsupport::TestDatabase::create(
            &url,
            &sqlx::migrate!("../cutover/migrations"),
        )
        .await
        .unwrap();
        let check = tokio::spawn(exercise(db.pool().clone())).await;
        db.close().await.unwrap();
        check.unwrap();
    }

    async fn exercise(pool: PgPool) {
        let guild = GUILD.parse().unwrap();
        let gateway = GatewaySessionStore::new(pool.clone(), GUILD.to_owned(), 0);
        assert!(Capture::start(gateway.clone(), guild, None, Gaps::default()).is_none());
        assert!(Capture::start(gateway.clone(), guild, Some("true"), Gaps::default()).is_none());
        let start = || Capture::start(gateway.clone(), guild, Some("1"), Gaps::default()).unwrap();
        let now = time::OffsetDateTime::now_utc();
        let at = now.unix_timestamp() * 1_000;
        let frames: Vec<(Kind, Value)> =
            serde_json::from_str(include_str!("../tests/fixtures/channel_activity.json")).unwrap();
        let db = CutoverDb::from_pool(pool.clone());
        for phase in 0..3 {
            match phase {
                1 => set_analytics_settings(&db, GUILD, true, false, true)
                    .await
                    .unwrap(),
                2 => {
                    set_analytics_settings(&db, GUILD, true, true, true)
                        .await
                        .unwrap();
                    opt_out_member(&db, GUILD, USER, "fixture").await.unwrap();
                }
                _ => {}
            }
            let (capture, worker) = start();
            let health = capture.health();
            tokio::time::timeout(Duration::from_secs(10), async {
                while !health.healthy() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("startup commit");
            for (index, (kind, data)) in frames.iter().enumerate() {
                let mut data = data.clone();
                if *kind == Kind::MessageCreate && data.get("timestamp").is_none() {
                    data["timestamp"] = json!(now
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap());
                }
                let seq = index as u64 + 20 * phase;
                let text = packet(data);
                for _ in 0..2 {
                    let name = serde_json::to_value(kind).unwrap();
                    let kind = Kind::from_dispatch(name.as_str().unwrap());
                    let partial = capture.observe(kind, &text, "secret-session", seq, at);
                    assert!(partial == (kind == Kind::MessageUpdate));
                }
            }
            drop(capture);
            worker.await.unwrap();
            assert!(!health.healthy());
            let counts: Vec<(String, i64)> = sqlx::query_as("SELECT channel_id, count(*) FROM event_store GROUP BY channel_id ORDER BY channel_id")
                .fetch_all(&pool).await.unwrap();
            assert_eq!(
                counts,
                if phase == 2 {
                    vec![]
                } else {
                    vec![("3".to_owned(), 5), ("4".to_owned(), 5)]
                }
            );
            let invalid: i64 = sqlx::query_scalar("SELECT count(*) FROM event_store e WHERE
                to_jsonb(e)::text LIKE '%never-store-this%' OR dedup_key LIKE '%secret-session%'
                OR event_time < now() - interval '30 days'
                OR (user_id IS NULL AND (thread_id IS NOT NULL OR message_id IS NOT NULL))
                OR (event_type LIKE 'MESSAGE_REACTION_%' AND (message_id IS NOT NULL OR target_id IS NOT NULL))")
                .fetch_one(&pool).await.unwrap();
            assert_eq!(invalid, 0);
        }
    }
}
