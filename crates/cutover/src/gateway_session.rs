//! Postgres gateway checkpoint + funnel batch transaction. Uses the existing
//! cutover migrations and members projection rather than a second event store.
//!
//! sqlx 0.9 transaction executor: <https://docs.rs/sqlx/0.9.0/sqlx/struct.Transaction.html>

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, Transaction};
use twilight_model::id::{
    marker::{ChannelMarker, GuildMarker, MessageMarker, UserMarker},
    Id,
};
use two_bot_core::analytics_family::{category_of_event, AnalyticsCategory};
use two_bot_core::gateway_funnel::{FunnelBatch, SnapshotWrite};
use two_bot_core::gateway_session::{
    BootDirective, DispatchAction, GatewaySession, ResumePolicy, SESSION_MAX_AGE_MS,
};
use two_bot_core::onboarding_store::{record_unconfirmed, MarkedWelcome, MemberStayRecord};
use two_bot_core::privacy::{inviter_in_metadata, scrubbed_member_join_metadata};
use two_bot_core::voice::SavedRooms;
use two_bot_core::voice_visits::LastRows;
use two_bot_core::{format_iso_millis, idempotency_key, EventType, FunnelEvent, Snowflake};

use crate::db::{project_event, FunnelWrite};
use crate::guild_dispatch_capture::event_identity::{self, EventIdentity, Incoming};
use crate::music_member::DeparturePurge;
use crate::retention::CAPTURE_AUDIT;

#[path = "gateway_checkpoint.rs"]
mod checkpoint;
#[path = "gateway_funnel_commit.rs"]
mod funnel_commit;
use checkpoint::{
    clear_stay_proofs, BootMark, CheckedSave, ComparedSlot, Held, MismatchTrust, Row, RowImage,
    SaveMode, SaveOutcome, Trust,
};
pub use funnel_commit::FunnelDispatch;
#[path = "gateway_two_bots.rs"]
mod two_bots;
use two_bots::{is_membership, Share, Turn};
#[path = "gateway_voice_visits.rs"]
mod voice_visits;

/// A captured feature job, not a second owner of membership funnel facts.
/// Payloads must contain data only, never credentials or callback tokens.
pub struct GatewayJob {
    pub payload: String,
    pub occurred_at_ms: i64,
}

/// Opens the payload of a job for somebody who used the picker. Only the process that
/// got the click can answer it.
const INTERACTION: &str = r#"{"interrupted_interaction":"#;

/// An erasure, a restore or an import changed the record while the bot ran, or
/// another process took over the session. What this one has received may be older than
/// that, so it has to start again.
fn record_changed() -> sqlx::Error {
    two_bot_core::privacy::record_changed_error()
}

/// The bot that began its session last has its row at the number of the shard. The row
/// of a bot from before it, which may still run, is this much higher, or a multiple.
const OLDER: i32 = 1_000_000;

/// Next to an older bot, the newest one refreshes its row every 5 seconds. If the row
/// is older than this, that bot has ended.
const NEWEST_SILENT_MS: i64 = 2 * 60 * 1000;

/// The same for a start, which has to decide sooner.
const NEWEST_SILENT_AT_START_MS: i64 = 15 * 1000;

/// The commits of this process since it last missed an event. Not told by time, because
/// two events can come in the same millisecond, and a clock can go back.
struct Stretch {
    /// Sequence of the first one.
    since: u64,
    /// A checkpoint can cover an uninterrupted run of votes ending at that sequence.
    votes_since: u64,
    /// The last row in `events` before it.
    after_event: i64,
}

/// Opens the payload of a job whose message is on its way to Discord. Every
/// version treats a payload with this key as interrupted and never runs it.
const SENDING: &str = r#"{"interrupted_interaction":"send","#;

/// Record that the message of a running job is about to leave. False when the
/// job was deleted with its member: send nothing.
pub async fn mark_onboarding_send(pool: &PgPool, id: i64) -> Result<bool, sqlx::Error> {
    let marked = sqlx::query(
        "UPDATE gateway_onboarding_jobs SET payload = $2 || substr(payload, 2)
         WHERE id = $1 AND state = 'running'",
    )
    .bind(id)
    .bind(SENDING)
    .execute(pool)
    .await?;
    Ok(marked.rows_affected() == 1)
}

/// Take the mark back after proof that Discord did not act on the message.
pub async fn unmark_onboarding_send(pool: &PgPool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE gateway_onboarding_jobs SET payload = '{' || substr(payload, length($2) + 1)
         WHERE id = $1 AND state = 'running' AND starts_with(payload, $2)",
    )
    .bind(id)
    .bind(SENDING)
    .execute(pool)
    .await?;
    Ok(())
}

/// What the database knows about the member of a queued welcome or goodbye.
#[derive(Clone, Copy, Debug, Default, sqlx::FromRow)]
pub struct QueuedMember {
    /// When the last stay began, if the bot saw that join itself. An import from
    /// the member list or from old logs does not count. Every erasure and every
    /// opt-out deletes it, so a join that is here came after them.
    pub joined_at_ms: Option<i64>,
    pub left_at_ms: Option<i64>,
    /// A goodbye for the same member waits behind the job.
    pub leaves_later: bool,
    /// When the bot last carried out a deletion they requested.
    pub deleted_at_ms: Option<i64>,
}

impl QueuedMember {
    #[must_use]
    pub fn stay_record(&self) -> MemberStayRecord {
        MemberStayRecord {
            joined_at_ms: self.joined_at_ms,
            deleted_at_ms: self.deleted_at_ms,
        }
    }
}

pub async fn queued_member(
    executor: impl PgExecutor<'_>,
    job_id: i64,
    guild_id: &str,
    member_id: &str,
) -> Result<QueuedMember, sqlx::Error> {
    sqlx::query_as(
        "SELECT CASE WHEN starts_with(join_source, 'backfill:') IS FALSE
                     THEN (extract(epoch FROM joined_at) * 1000)::bigint
                END AS joined_at_ms,
                (extract(epoch FROM left_at) * 1000)::bigint AS left_at_ms,
                EXISTS (
                    SELECT FROM gateway_onboarding_jobs
                    WHERE guild_id = $2 AND id > $1 AND state IN ('pending', 'running', 'failed')
                      AND starts_with(payload, '{\"Goodbye\":')
                      AND substring(payload FROM '\"member_id\":([0-9]+)') = $3
                ) AS leaves_later,
                (SELECT (extract(epoch FROM max(completed_at)) * 1000)::bigint
                 FROM retention_deletion_requests
                 WHERE guild_id = $2 AND user_id = $3) AS deleted_at_ms
         FROM (SELECT) AS one
         LEFT JOIN members ON guild_id = $2 AND member_id = $3",
    )
    .bind(job_id)
    .bind(guild_id)
    .bind(member_id)
    .fetch_one(executor)
    .await
}

/// End the recorded stay of the member who left. Returns when they left and, if
/// it is proven, when that stay began.
async fn end_stay(
    tx: &mut PgConnection,
    guild_id: &str,
    leave: &FunnelEvent,
) -> Result<(i64, Option<i64>), sqlx::Error> {
    sqlx::query_as(
        "WITH ended AS (
             UPDATE members SET stay_proven = NULL
             WHERE guild_id = $1 AND member_id = $2 AND stay_proven
             RETURNING joined_at
         )
         SELECT (extract(epoch FROM $3::timestamptz) * 1000)::bigint,
                (SELECT (extract(epoch FROM joined_at) * 1000)::bigint FROM ended
                 WHERE joined_at < $3::timestamptz)",
    )
    .bind(guild_id)
    .bind(leave.member_id.map(|id| id.to_string()))
    .bind(&leave.occurred_at)
    .fetch_one(tx)
    .await
}

/// Note in a queued welcome or goodbye when the stay it is for began, if that is
/// proven, and in a goodbye also which leave it is for. Versions that do not know
/// the fields ignore them. The events of the dispatch have to be stored before.
async fn with_proof(
    tx: &mut PgConnection,
    guild_id: &str,
    payload: String,
    ended: Option<(i64, Option<i64>)>,
) -> Result<String, sqlx::Error> {
    let mut job: serde_json::Value = serde_json::from_str(&payload).unwrap_or_default();
    if let Some(member_id) = job["Welcome"]["member_id"].as_u64() {
        let proven_join_ms: Option<i64> = sqlx::query_scalar(
            "SELECT (extract(epoch FROM joined_at) * 1000)::bigint FROM members
             WHERE guild_id = $1 AND member_id = $2 AND stay_proven",
        )
        .bind(guild_id)
        .bind(member_id.to_string())
        .fetch_optional(tx)
        .await?;
        let Some(proven_join_ms) = proven_join_ms else {
            return Ok(payload);
        };
        job["Welcome"]["proven_join_ms"] = proven_join_ms.into();
    } else if let Some((left_at_ms, proven_join_ms)) = ended.filter(|_| job["Goodbye"].is_object())
    {
        job["Goodbye"]["left_at_ms"] = left_at_ms.into();
        if let Some(proven_join_ms) = proven_join_ms {
            job["Goodbye"]["proven_join_ms"] = proven_join_ms.into();
        }
    } else {
        return Ok(payload);
    }
    Ok(job.to_string())
}

/// Music cleanup carried by a human member's gateway removal dispatch.
pub struct MusicDeparture {
    pub guild: Id<GuildMarker>,
    pub member: Id<UserMarker>,
    pub fence: bool,
}

/// One allowlisted raw capture, committed with its delivery checkpoint.
#[derive(Default)]
pub struct GatewayCapture {
    pub extra: Option<Box<crate::guild_dispatch_capture::GuildDispatchCapture>>,
    pub activity: Vec<crate::guild_dispatch_capture::ActivityRow>,
    pub event_type: &'static str,
    pub user_id: Option<String>,
    pub channel_id: Option<String>,
    pub roles: Option<serde_json::Value>,
    pub premium_since: Option<String>,
    pub invite_code_hash: Option<String>,
    pub inviter_id: Option<String>,
    pub stage_instance_id: Option<String>,
    pub privacy_level: Option<i32>,
    pub scheduled_event_id: Option<String>,
    pub event_status: Option<i32>,
    pub entity_type: Option<i32>,
    pub audit_log_entry_id: Option<String>,
    pub action_type: Option<i32>,
    pub actor_id: Option<String>,
    pub target_id: Option<String>,
    pub event_time_ms: Option<i64>,
    pub identity: Option<EventIdentity>,
}

impl GatewayCapture {
    async fn insert(
        mut self,
        tx: &mut PgConnection,
        guild: &str,
        session: &GatewaySession,
        since: u64,
        suppressed: &HashSet<String>,
    ) -> Result<(), sqlx::Error> {
        if let Some(extra) = self.extra.take() {
            return extra.insert(tx, guild, session, since).await;
        }
        if self
            .inviter_id
            .as_ref()
            .is_some_and(|id| suppressed.contains(id))
        {
            self.inviter_id = None;
            self.invite_code_hash = None;
        }
        if self.event_type.starts_with("INVITE_") && self.inviter_id.is_none() {
            // It has a hash of the code, which is stored only next to the inviter.
            self.identity = None;
        }
        let session_hash = hex::encode(Sha256::digest(session.session_id.as_bytes()));
        let key = match &self.audit_log_entry_id {
            Some(id) => format!("gateway:audit:{guild}:{id}"),
            None => format!("gateway:{guild}:{session_hash}:{}", session.sequence),
        };
        let at_ms = self.event_time_ms.unwrap_or(session.updated_at_ms);
        let incoming = Incoming {
            event_type: self.event_type,
            identity: self.identity.as_ref(),
            at_us: at_ms * 1_000,
            session: &session_hash,
            sequence: session.sequence,
            since,
        };
        if event_identity::repeats(tx, guild, &[incoming]).await? == [true] {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO event_store (
                event_type, guild_id, user_id, event_time, received_at, dedup_key, roles, premium_since,
                channel_id, invite_code_hash, inviter_id, stage_instance_id, privacy_level,
                scheduled_event_id, event_status, entity_type, audit_log_entry_id, action_type,
                actor_id, target_id)
             VALUES ($1, $2, $3, to_timestamp($4::double precision / 1000),
                     to_timestamp($5::double precision / 1000), $6, COALESCE($7, '[]'::jsonb),
                     $8::text::timestamptz, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)
             ON CONFLICT (dedup_key) DO NOTHING",
        )
        .bind(self.event_type)
        .bind(guild)
        .bind(self.user_id)
        .bind(at_ms)
        .bind(session.updated_at_ms)
        .bind(event_identity::dedup_key(key, self.identity.as_ref()))
        .bind(self.roles.map(sqlx::types::Json))
        .bind(self.premium_since)
        .bind(self.channel_id)
        .bind(self.invite_code_hash)
        .bind(self.inviter_id)
        .bind(self.stage_instance_id)
        .bind(self.privacy_level)
        .bind(self.scheduled_event_id)
        .bind(self.event_status)
        .bind(self.entity_type)
        .bind(self.audit_log_entry_id)
        .bind(self.action_type)
        .bind(self.actor_id)
        .bind(self.target_id)
        .execute(tx)
        .await?;
        Ok(())
    }
}

/// Metadata projected from a configured guild's lifecycle dispatches.
#[derive(Default, serde::Serialize)]
pub struct LifecycleCapture {
    pub event_type: &'static str,
    pub channel_id: Option<Id<ChannelMarker>>,
    pub message_id: Option<Id<MessageMarker>>,
    pub thread_id: Option<Id<ChannelMarker>>,
    pub user_id: Option<Id<UserMarker>>,
    pub target_id: Option<String>,
    pub message_edited: Option<bool>,
    pub edited_at_ms: Option<i64>,
    #[serde(skip)]
    pub identity: Option<Box<EventIdentity>>,
}

impl LifecycleCapture {
    /// One delivery can carry several thread members, so those keys name the member too.
    fn dedup_key(&self, delivery: &str) -> String {
        let key = match self.event_type {
            "MESSAGE_UPDATE" | "MESSAGE_DELETE" | "THREAD_MEMBER_UPDATE" => {
                format!("activity:dispatch:{delivery}")
            }
            kind => match (self.thread_id, self.user_id) {
                (Some(_), Some(member)) => format!("lifecycle:{delivery}:{kind}:{member}"),
                _ => format!("lifecycle:{delivery}"),
            },
        };
        event_identity::dedup_key(key, self.identity.as_deref())
    }
}

#[derive(serde::Serialize)]
struct LifecycleRow<'a> {
    #[serde(flatten)]
    capture: &'a LifecycleCapture,
    dedup_key: String,
}

async fn insert_lifecycle(
    tx: &mut PgConnection,
    guild: &str,
    session: &GatewaySession,
    rows: &[LifecycleCapture],
    since: u64,
) -> Result<(), sqlx::Error> {
    let hash = hex::encode(Sha256::digest(session.session_id.as_bytes()));
    let delivery = format!("{guild}:{hash}:{}", session.sequence);
    let incoming: Vec<_> = rows
        .iter()
        .map(|row| Incoming {
            event_type: row.event_type,
            identity: row.identity.as_deref(),
            at_us: session.updated_at_ms * 1_000,
            session: &hash,
            sequence: session.sequence,
            since,
        })
        .collect();
    let repeated = event_identity::repeats(tx, guild, &incoming).await?;
    let rows: Vec<_> = rows
        .iter()
        .zip(repeated)
        .filter(|(_, repeated)| !repeated)
        .map(|(capture, _)| LifecycleRow {
            capture,
            dedup_key: capture.dedup_key(&delivery),
        })
        .collect();
    sqlx::query(
        "WITH attributed AS (
           SELECT b.*, COALESCE(b.user_id, known.user_id) AS member
           FROM jsonb_to_recordset($1) AS b(event_type text, channel_id text, message_id text, thread_id text,
                user_id text, target_id text, message_edited boolean, edited_at_ms bigint, dedup_key text)
           LEFT JOIN LATERAL (
               SELECT user_id FROM event_store
               WHERE b.user_id IS NULL AND b.message_id IS NOT NULL
                 AND guild_id = $2 AND channel_id = b.channel_id AND message_id = b.message_id
                 AND user_id IS NOT NULL AND event_type = 'MESSAGE_CREATE'
                 AND dedup_key IN ('MESSAGE_CREATE:' || b.message_id,
                     'activity:message:' || $2 || ':' || b.channel_id || ':' || b.message_id)
               ORDER BY event_time DESC LIMIT 1
           ) known ON true
         )
         INSERT INTO event_store (event_type, guild_id, channel_id, message_id, thread_id,
                                  user_id, target_id, message_edited, message_edited_at, event_time, dedup_key)
         SELECT event_type, $2, channel_id, message_id, thread_id, member, target_id,
                message_edited, to_timestamp(edited_at_ms::double precision / 1000),
                to_timestamp($3::double precision / 1000), dedup_key
         FROM attributed
         WHERE (message_id IS NULL OR member IS NOT NULL)
           AND to_timestamp($3::double precision / 1000) >= statement_timestamp() - $4 * interval '24 hours'
         ON CONFLICT (dedup_key) DO NOTHING",
    )
    .bind(sqlx::types::Json(rows))
    .bind(guild)
    .bind(session.updated_at_ms)
    .bind(f64::from(crate::retention::ANALYTICS_RAW_RETENTION_DAYS))
    .execute(tx)
    .await?;
    Ok(())
}

pub struct ClaimedGatewayJob {
    pub id: i64,
    pub payload: String,
    pub occurred_at_ms: i64,
}

/// Whom an event may name while the bot catches up after a change to the record.
/// Neither set has somebody who only has an opt-out. It outlives an erasure, so it
/// does not say that the bot may record them.
pub struct ReplayLimit {
    /// Members on record. The bot may record more about them. An opt-out and an
    /// erasure delete that record.
    pub on_record: HashSet<String>,
    /// Their music is deleted when they leave, also after an opt-out. Only a leave may
    /// be processed for that.
    pub music_owners: HashSet<String>,
    /// When a member who is on record again was last erased, in Unix milliseconds.
    /// Messages sent at or before this time are from before their erasure and must
    /// not be replayed into the record. Members who have not returned are omitted.
    pub erased_at: HashMap<String, i64>,
}

/// Operator view of the one-shot force-fresh directive for this key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForceIdentifyStatus {
    pub armed_at_ms: i64,
    pub reason: String,
    pub consumed_at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArmOutcome {
    Armed,
    /// A pending directive already exists; it was left unchanged.
    AlreadyArmed,
}

/// A failed [`GatewaySessionStore::touch`].
#[derive(Debug)]
pub struct TouchError {
    pub error: sqlx::Error,
    /// COMMIT may have reached the server before the failure, so the stamp may
    /// or may not have moved. Otherwise the refresh certainly changed nothing.
    pub commit_unknown: bool,
}

impl TouchError {
    fn before_commit(error: sqlx::Error) -> Self {
        Self {
            error,
            commit_unknown: false,
        }
    }
}

/// Owns a pooled connection for one refresh transaction. Dropping it without
/// [`Self::release`] (an error, a deadline, a cancelled future) detaches the
/// connection and drops its socket instead of returning it to the pool: the
/// pool's on-release ping would flush a COMMIT SQLx had already buffered, and
/// would hand an open transaction to the next user.
struct DiscardUnlessReleased(Option<sqlx::pool::PoolConnection<sqlx::Postgres>>);

impl DiscardUnlessReleased {
    fn connection(&mut self) -> &mut PgConnection {
        #[expect(
            clippy::expect_used,
            reason = "DiscardUnlessReleased holds Some(conn) until consuming release or Drop"
        )]
        self.0.as_mut().expect("held until release")
    }

    /// The transaction ended and was acknowledged: return it to the pool.
    fn release(mut self) {
        drop(self.0.take());
    }
}

impl Drop for DiscardUnlessReleased {
    fn drop(&mut self) {
        if let Some(connection) = self.0.take() {
            drop(connection.detach());
        }
    }
}

/// Records that a gateway ran on this database since the last restore or import.
/// Survives session clearing and member erasure; cleared only by `end_stay_proofs`.
pub(crate) async fn mark_gateway_started(tx: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO gateway_starts (singleton, started_at)
         VALUES (TRUE, clock_timestamp())
         ON CONFLICT (singleton) DO UPDATE
         SET started_at = GREATEST(gateway_starts.started_at, EXCLUDED.started_at)",
    )
    .execute(tx)
    .await?;
    Ok(())
}

#[derive(Clone)]
pub struct GatewaySessionStore {
    pool: PgPool,
    guild_id: String,
    shard_id: i32,
    resume_policy: ResumePolicy,
    /// Allows one write at a time. If the row is not as this process left it, see
    /// [`record_changed`].
    writer: Arc<tokio::sync::Mutex<Row>>,
    /// None before the first full commit, and after one that failed.
    stretch: Arc<tokio::sync::Mutex<Option<Stretch>>>,
    /// Pool for [`Self::touch`]; never the writer's single connection.
    refresh_pool: Option<PgPool>,
}

impl GatewaySessionStore {
    pub fn new(pool: PgPool, guild_id: String, shard_id: i32) -> Self {
        Self {
            pool,
            guild_id,
            shard_id,
            resume_policy: Default::default(),
            writer: Arc::default(),
            stretch: Arc::default(),
            refresh_pool: None,
        }
    }

    pub fn with_refresh_pool(mut self, pool: PgPool) -> Self {
        self.refresh_pool = Some(pool);
        self
    }

    pub fn with_resume_policy(mut self, policy: ResumePolicy) -> Self {
        self.resume_policy = policy;
        self
    }

    pub fn resume_policy(&self) -> ResumePolicy {
        self.resume_policy
    }

    pub fn guild_id(&self) -> &str {
        &self.guild_id
    }

    /// Borrow the store's pool for serial lifecycle writes that must commit
    /// before the dispatch checkpoint (retention queue/cancel). A failed
    /// lifecycle write holds the cursor exactly like any other pre-commit
    /// failure, so the dispatch replays after restart.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The saved session, from the row that this process goes on with. That can be the
    /// row of an older bot, see [`Self::load_for_boot`].
    pub async fn load(&self) -> Result<Option<GatewaySession>, sqlx::Error> {
        let row = self.writer.lock().await;
        if let Row::Next(_) = *row {
            return Ok(None);
        }
        let place = row.held().map_or(self.shard_id, Held::place);
        self.read(place, &mut *self.pool.acquire().await?).await
    }

    /// Moves the same session's committed sequence (and stamp) forward past
    /// dispatches the ordered writer applied without a commit. Records the
    /// gateway start and keeps the saved resume URL (restoring it from
    /// `session.resume_url` when valid under the resume policy) without taking
    /// a funnel table or privacy lock. Returns whether the row moved; an older
    /// or equal sequence, another session or a cleared checkpoint writes
    /// nothing.
    pub async fn advance(&self, session: &GatewaySession) -> Result<bool, sqlx::Error> {
        let sequence =
            i64::try_from(session.sequence).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        let mut row = self.writer.lock().await;
        // In a transaction, like every checkpoint write: if the caller's
        // deadline drops this future while the UPDATE waits on a row lock,
        // no COMMIT is ever sent, so it cannot land after the runner failed.
        let mut tx = self.pool.begin().await?;
        let held = match &*row {
            Row::Unread => self
                .checkpoint(self.shard_id, &mut tx)
                .await?
                .map(|found| Held::read(self.shard_id, true, found, MismatchTrust::Gap)),
            Row::Held(held) => Some(held.clone()),
            Row::Next(_) => None,
        };
        let Some(held) = held else {
            tx.rollback().await?;
            return Ok(false);
        };
        if held.session_id() != session.session_id || sequence <= held.sequence() {
            tx.rollback().await?;
            return Ok(false);
        }
        let mode = || SaveMode::Advance {
            resume_url: self.resume_policy.normalize(&session.resume_url),
            updated_at_ms: session.updated_at_ms,
        };
        let save = CheckedSave::from_held(&held, &session.session_id, sequence);
        let written = match save.apply(&mut tx, &self.guild_id, mode()).await? {
            SaveOutcome::Written(next) => Some(next),
            _ => match self.checkpoint(held.place(), &mut tx).await? {
                Some(found)
                    if found.session_id() == session.session_id
                        && found.sequence() < sequence
                        && held.same_mark(found.mark()) =>
                {
                    let fallback = held.trust().on_mismatch();
                    let reloaded = Held::read(held.place(), held.own(), found, fallback);
                    let retry = CheckedSave::from_held(&reloaded, &session.session_id, sequence);
                    match retry.apply(&mut tx, &self.guild_id, mode()).await? {
                        SaveOutcome::Written(next) => Some(next),
                        _ => None,
                    }
                }
                _ => None,
            },
        };
        let Some(next) = written else {
            tx.rollback().await?;
            return Ok(false);
        };
        tx.commit().await?;
        *row = Row::Held(next);
        Ok(true)
    }

    /// Snapshot the expected gateway session record without opening a database
    /// transaction. Callers fold `hold_erasure_lock_in` and `record_vouches_in`
    /// into each side write's own transaction so no extra hold round trip runs
    /// per dispatch.
    pub async fn record_guard(&self) -> two_bot_core::privacy::GatewayRecordGuard {
        let row = self.writer.lock().await;
        let expected = match &*row {
            Row::Held(before) | Row::Next(Some(before)) => {
                Some(two_bot_core::privacy::ExpectedRecord {
                    session_id: before.session_id().to_owned(),
                    mark: before.mark().map(str::to_owned),
                    own: before.own(),
                })
            }
            Row::Next(None) | Row::Unread => None,
        };
        two_bot_core::privacy::GatewayRecordGuard {
            guild_id: self.guild_id.clone(),
            shard_id: self.shard_id,
            stride: OLDER,
            expected,
        }
    }

    /// Hold off `erase_member`, to write rows that do not wait for the save of the position.
    /// An error if the record changed from outside since the last save: such rows may be
    /// about somebody who was erased since. Write them in this transaction, or commit them
    /// before it ends. A deletion that a member asked for does not wait for this and does
    /// not show here (#3880).
    pub async fn hold_record(&self) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
        let pool = self.refresh_pool.as_ref().unwrap_or(&self.pool);
        // No save of this process may change the mark between the two reads.
        let row = self.writer.lock().await;
        let mut tx = pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        crate::member_erasure::hold_off(&mut tx, &self.guild_id).await?;
        let unchanged = match &*row {
            Row::Held(before) | Row::Next(Some(before)) => self.vouches(before, &mut tx).await?,
            Row::Next(None) | Row::Unread => {
                sqlx::query_scalar(
                    "SELECT NOT EXISTS (SELECT FROM gateway_sessions
                         WHERE guild_id = $1 AND shard_id = $2 AND verified_checkpoint IS NULL)",
                )
                .bind(&self.guild_id)
                .bind(self.shard_id)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        if unchanged {
            Ok(tx)
        } else {
            Err(record_changed())
        }
    }

    /// Whether the row shows that the record did not change from outside since `held`. The
    /// row of another bot can have moved on. A later start marks a row that it does not
    /// trust.
    async fn vouches(&self, held: &Held, tx: &mut PgConnection) -> Result<bool, sqlx::Error> {
        let found: Option<(i64, Option<String>)> = sqlx::query_as(
            "SELECT seq, verified_checkpoint FROM gateway_sessions
             WHERE guild_id = $1 AND shard_id % $3 = $2 AND session_id = $4",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .bind(held.session_id())
        .fetch_optional(tx)
        .await?;
        Ok(found.is_some_and(|(sequence, stored)| {
            if held.same_mark(stored.as_deref()) {
                return true;
            }
            if held.own() {
                return false;
            }
            let image = RowImage::from_db(held.session_id().to_owned(), sequence, stored);
            let other = Held::read(held.place(), false, image, MismatchTrust::Replay(0));
            !other.replays()
        }))
    }

    /// The bot may have missed member events. The next commit ends the proof of
    /// every stay that it recorded before.
    pub async fn unverify(&self) -> Result<(), sqlx::Error> {
        let mut row = self.writer.lock().await;
        let (place, own) = match &*row {
            Row::Unread => (self.shard_id, true),
            Row::Held(held) if held.trust() == Trust::Whole => (held.place(), held.own()),
            // The first save of a new row ends the proofs from before too.
            Row::Held(_) | Row::Next(_) => return Ok(()),
        };
        let mut tx = self.pool.begin().await?;
        let Some(found) = self.checkpoint(place, &mut tx).await? else {
            return Ok(());
        };
        if row.held().is_some_and(|held| held.image() != &found) {
            return Ok(());
        }
        let Some(save) = CheckedSave::for_unverify(place, own, found) else {
            return Ok(());
        };
        let mode = SaveMode::MarkOnly;
        let outcome = save.apply(&mut tx, &self.guild_id, mode).await?;
        let SaveOutcome::Written(next) = outcome else {
            return Ok(());
        };
        mark_gateway_started(&mut tx).await?;
        tx.commit().await?;
        *row = Row::Held(next);
        Ok(())
    }

    /// The row at `place`, locked until `tx` ends.
    async fn checkpoint(
        &self,
        place: i32,
        tx: &mut PgConnection,
    ) -> Result<Option<RowImage>, sqlx::Error> {
        let found: Option<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT session_id, seq, verified_checkpoint FROM gateway_sessions
             WHERE guild_id = $1 AND shard_id = $2 FOR UPDATE",
        )
        .bind(&self.guild_id)
        .bind(place)
        .fetch_optional(tx)
        .await?;
        Ok(found.map(|(id, seq, mark)| RowImage::from_db(id, seq, mark)))
    }

    /// Find or make room for the row of a save in `session`, lock it, and compare its
    /// stored position with its mark. Call with the shard's lock held, so that nobody
    /// moves the row before the commit.
    ///
    /// Discord can refuse to resume the session of the bot before this one. That bot may
    /// still run, and Discord still sends it messages that no other bot gets. So its row
    /// stays, and it can go on saving. An erasure, a restore and an import withdraw the
    /// trust from every row of the server, so both bots notice them.
    async fn place_for(
        &self,
        row: &Row,
        tx: &mut PgConnection,
        session: &GatewaySession,
    ) -> Result<(ComparedSlot, Turn), sqlx::Error> {
        if row.begins(&session.session_id, self.shard_id) {
            self.make_room(row, tx, session).await?;
            return Ok((ComparedSlot::empty(self.shard_id), Turn::Newest));
        }
        let (place, found, fallback) = match row {
            Row::Unread => match self.checkpoint(self.shard_id, tx).await? {
                Some(found) => (self.shard_id, found, MismatchTrust::Gap),
                None => return Ok((ComparedSlot::empty(self.shard_id), Turn::Newest)),
            },
            Row::Held(held) => match self.checkpoint(held.place(), tx).await? {
                Some(found) if held.same_slot(&found) => {
                    (held.place(), found, held.trust().on_mismatch())
                }
                _ => {
                    let moved: Option<(i32, i64)> = sqlx::query_as(
                        "SELECT shard_id, seq FROM gateway_sessions
                         WHERE guild_id = $1 AND shard_id > $2 AND shard_id % $3 = $2
                           AND session_id = $4 AND verified_checkpoint = $5 FOR UPDATE",
                    )
                    .bind(&self.guild_id)
                    .bind(self.shard_id)
                    .bind(OLDER)
                    .bind(held.session_id())
                    .bind(held.mark())
                    .fetch_optional(&mut *tx)
                    .await?;
                    let (place, sequence) = moved.ok_or_else(record_changed)?;
                    let found = RowImage::from_db(
                        held.session_id().to_owned(),
                        sequence,
                        held.mark().map(str::to_owned),
                    );
                    (place, found, held.trust().on_mismatch())
                }
            },
            Row::Next(_) => return Ok((ComparedSlot::empty(self.shard_id), Turn::Newest)),
        };
        let turn = if place == self.shard_id {
            Turn::Newest
        } else {
            // Only the newest bot goes on saving joins and leaves. If it has ended, this one
            // has to start again and take over its session, and gets what that one missed.
            let has_list_since_ms = self
                .newest_has_list_since(tx, session.updated_at_ms.saturating_sub(NEWEST_SILENT_MS))
                .await?
                .ok_or_else(record_changed)?;
            Turn::Older {
                place,
                has_list_since_ms,
            }
        };
        Ok((
            ComparedSlot::from_locked(place, found, &session.session_id, fallback),
            turn,
        ))
    }

    /// Lock the rows of all bots of this shard until `tx` ends.
    async fn lock_rows(&self, tx: &mut PgConnection) -> Result<(), sqlx::Error> {
        sqlx::query(
            "SELECT FROM gateway_sessions
             WHERE guild_id = $1 AND shard_id % $3 = $2 ORDER BY shard_id FOR UPDATE",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .execute(tx)
        .await?;
        Ok(())
    }

    /// Free the number of the shard for a new row. The row there stays under a higher
    /// number if its bot can still run.
    async fn make_room(
        &self,
        row: &Row,
        tx: &mut PgConnection,
        session: &GatewaySession,
    ) -> Result<(), sqlx::Error> {
        self.lock_rows(tx).await?;
        if let Row::Held(before) | Row::Next(Some(before)) = row {
            if !self.vouches(before, tx).await? {
                return Err(record_changed());
            }
            if before.own() || before.session_id() == session.session_id {
                sqlx::query(
                    "DELETE FROM gateway_sessions
                     WHERE guild_id = $1 AND shard_id % $3 = $2 AND session_id = $4",
                )
                .bind(&self.guild_id)
                .bind(self.shard_id)
                .bind(OLDER)
                .bind(before.session_id())
                .execute(&mut *tx)
                .await?;
            }
        }
        let ended_before = session.updated_at_ms.saturating_sub(SESSION_MAX_AGE_MS);
        if let Some(found) = self.checkpoint(self.shard_id, tx).await? {
            let there = Held::read(self.shard_id, false, found, MismatchTrust::Replay(0));
            if !there.replays() {
                sqlx::query(
                    "UPDATE gateway_sessions SET shard_id = (
                         SELECT max(shard_id) + $3 FROM gateway_sessions
                         WHERE guild_id = $1 AND shard_id % $3 = $2)
                     WHERE guild_id = $1 AND shard_id = $2",
                )
                .bind(&self.guild_id)
                .bind(self.shard_id)
                .bind(OLDER)
                .execute(&mut *tx)
                .await?;
            }
        }
        sqlx::query(
            "DELETE FROM gateway_sessions
             WHERE guild_id = $1 AND (shard_id = $2 OR shard_id > $2 AND shard_id % $3 = $2
                 AND updated_at < to_timestamp($4::double precision / 1000))",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .bind(ended_before)
        .execute(tx)
        .await?;
        Ok(())
    }

    /// Call every 5 seconds. While an older bot may still run, show it, and its next start,
    /// that this one does too. Its row goes once Discord could no longer resume its session.
    pub async fn mind_older_bots(&self, now_ms: i64) -> Result<(), sqlx::Error> {
        let row = self.writer.lock().await;
        let (Row::Held(held) | Row::Next(Some(held))) = &*row else {
            return Ok(());
        };
        if !held.own() || held.place() != self.shard_id {
            return Ok(());
        }
        sqlx::query(
            "WITH ended AS (
                 DELETE FROM gateway_sessions
                 WHERE guild_id = $1 AND shard_id > $2 AND shard_id % $3 = $2
                   AND (verified_checkpoint IS NULL
                        OR updated_at < to_timestamp($5::double precision / 1000))
             )
             UPDATE gateway_sessions
             SET updated_at = GREATEST(updated_at, to_timestamp($4::double precision / 1000))
             WHERE guild_id = $1 AND shard_id = $2 AND verified_checkpoint = $6
               AND EXISTS (SELECT FROM gateway_sessions AS older
                   WHERE older.guild_id = $1 AND older.shard_id > $2 AND older.shard_id % $3 = $2)",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .bind(now_ms)
        .bind(now_ms.saturating_sub(SESSION_MAX_AGE_MS))
        .bind(held.mark())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Moves a live session's checkpoint stamp forward (never its sequence,
    /// which may trail reception) so a quiet guild still RESUMEs after a
    /// restart. Runs on the refresh pool, so it never holds the writer's
    /// connection; server-side timeouts bound how long it can hold the row;
    /// COMMIT is sent only before `deadline`. The whole refresh is bound by
    /// `deadline`, and a future dropped or timed out at any point discards its
    /// connection (an internal guard detaches it) so a COMMIT SQLx had buffered
    /// is never flushed late. [`TouchError::commit_unknown`] marks a failure
    /// once COMMIT may have reached the server.
    pub async fn touch(
        &self,
        session: &GatewaySession,
        deadline: std::time::Instant,
    ) -> Result<bool, TouchError> {
        let sequence = i64::try_from(session.sequence)
            .map_err(|e| TouchError::before_commit(sqlx::Error::Decode(Box::new(e))))?;
        let commit_sent = std::sync::atomic::AtomicBool::new(false);
        let deadline_at = tokio::time::Instant::from_std(deadline);
        match tokio::time::timeout_at(
            deadline_at,
            self.touch_row(session, sequence, deadline, &commit_sent),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => Err(TouchError {
                error: sqlx::Error::Protocol("refresh past its deadline".into()),
                commit_unknown: commit_sent.load(std::sync::atomic::Ordering::Acquire),
            }),
        }
    }

    async fn touch_row(
        &self,
        session: &GatewaySession,
        sequence: i64,
        deadline: std::time::Instant,
        commit_sent: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, TouchError> {
        let pool = self.refresh_pool.as_ref().unwrap_or(&self.pool);
        let mut held = DiscardUnlessReleased(Some(
            pool.acquire().await.map_err(TouchError::before_commit)?,
        ));
        let touched = {
            let mut tx = sqlx::Connection::begin(held.connection())
                .await
                .map_err(TouchError::before_commit)?;
            sqlx::query(
                "SELECT set_config('lock_timeout', '500ms', true),
                        set_config('statement_timeout', '1s', true),
                        set_config('idle_in_transaction_session_timeout', '2s', true)",
            )
            .execute(&mut *tx)
            .await
            .map_err(TouchError::before_commit)?;
            let touched = sqlx::query(
                "UPDATE gateway_sessions SET updated_at = to_timestamp($5::double precision / 1000)
                 WHERE guild_id = $1 AND shard_id % $6 = $2 AND session_id = $3 AND seq <= $4
                   AND updated_at < to_timestamp($5::double precision / 1000)",
            )
            .bind(&self.guild_id)
            .bind(self.shard_id)
            .bind(&session.session_id)
            .bind(sequence)
            .bind(session.updated_at_ms)
            .bind(OLDER)
            .execute(&mut *tx)
            .await
            .map_err(TouchError::before_commit)?
            .rows_affected();
            if std::time::Instant::now() >= deadline {
                tx.rollback().await.map_err(TouchError::before_commit)?;
                held.release();
                return Err(TouchError::before_commit(sqlx::Error::Protocol(
                    "refresh past its deadline".into(),
                )));
            }
            commit_sent.store(true, std::sync::atomic::Ordering::Release);
            tx.commit().await.map_err(|error| TouchError {
                error,
                commit_unknown: true,
            })?;
            touched
        };
        held.release();
        Ok(touched == 1)
    }

    async fn read(
        &self,
        place: i32,
        connection: &mut PgConnection,
    ) -> Result<Option<GatewaySession>, sqlx::Error> {
        let row: Option<(String, i64, String, i64)> = sqlx::query_as(
            "SELECT session_id, seq, resume_url, floor(extract(epoch FROM updated_at) * 1000)::bigint
             FROM gateway_sessions WHERE guild_id = $1 AND shard_id = $2",
        ).bind(&self.guild_id).bind(place).fetch_optional(connection).await?;
        row.map(|(session_id, sequence, resume_url, updated_at_ms)| {
            Ok(GatewaySession {
                session_id,
                sequence: u64::try_from(sequence).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
                resume_url,
                updated_at_ms,
            })
        })
        .transpose()
    }

    /// The `shard_id` of the row that a start goes on with, or `None` to look again in a
    /// second. `seen` is for the next look. `tx` locks the rows, so that no save can move
    /// them until the start has read its row.
    ///
    /// An older bot can end before it has saved everything, for example because the
    /// database did not answer. Discord sends the rest again, but only in the session of
    /// that bot. So if the newest bot runs on without it, this start takes the older
    /// session. To see that, it waits until the newest bot refreshes its row, or did not
    /// for 15 seconds.
    async fn place_for_boot(
        &self,
        tx: &mut PgConnection,
        seen: &mut Option<String>,
    ) -> Result<Option<i32>, sqlx::Error> {
        self.lock_rows(tx).await?;
        let now_ms = two_bot_core::funnel::now_millis_for_test();
        let found: Option<(i32, String)> = sqlx::query_as(
            "SELECT older.shard_id, concat_ws(' ', newest.session_id, newest.seq, newest.updated_at)
             FROM gateway_sessions AS older
             JOIN gateway_sessions AS newest
               ON newest.guild_id = older.guild_id AND newest.shard_id = $2
             WHERE older.guild_id = $1 AND older.shard_id > $2 AND older.shard_id % $3 = $2
               AND older.resume_url <> '' AND older.verified_checkpoint IS NOT NULL
               AND older.updated_at >= to_timestamp($4::double precision / 1000)
               AND newest.updated_at >= to_timestamp($5::double precision / 1000)
             ORDER BY older.updated_at DESC, older.shard_id LIMIT 1",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .bind(now_ms.saturating_sub(SESSION_MAX_AGE_MS))
        .bind(now_ms.saturating_sub(NEWEST_SILENT_AT_START_MS))
        .fetch_optional(tx)
        .await?;
        let Some((older, newest)) = found else {
            return Ok(Some(self.shard_id));
        };
        let runs = *seen.get_or_insert_with(|| newest.clone()) != newest;
        Ok(runs.then_some(older))
    }

    /// Boot read: one transaction locks this key's pending directive
    /// (`FOR UPDATE`), reads the checkpoint and consumes the directive. A
    /// concurrent boot read waits on the row lock, then re-checks
    /// `consumed_at IS NULL` and finds nothing armed. Of the checkpoint, only
    /// `verified_checkpoint` changes, so that this process notices whether somebody
    /// else changes the record from now on. Whether to clear the checkpoint stays
    /// the caller's boot policy.
    ///
    /// Next to another bot this can take 15 seconds, see `place_for_boot`.
    pub async fn load_for_boot(
        &self,
    ) -> Result<(Option<GatewaySession>, BootDirective), sqlx::Error> {
        let mut row = self.writer.lock().await;
        let mut seen = None;
        let (mut tx, place) = loop {
            let mut tx = self.pool.begin().await?;
            if let Some(place) = self.place_for_boot(&mut tx, &mut seen).await? {
                break (tx, place);
            }
            tx.rollback().await?;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        };
        let armed: Option<i32> = sqlx::query_scalar(
            "SELECT shard_id FROM gateway_boot_directives
             WHERE guild_id = $1 AND shard_id = $2 AND consumed_at IS NULL FOR UPDATE",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .fetch_optional(&mut *tx)
        .await?;
        let found = self.checkpoint(place, &mut tx).await?;
        let start = RandomState::new().hash_one(());
        let loaded = match found {
            Some(found) => match CheckedSave::for_boot(place, found, start) {
                BootMark::Unchanged(held) => Some(held),
                BootMark::Update(save) => {
                    let mode = SaveMode::MarkOnly;
                    let outcome = save.apply(&mut tx, &self.guild_id, mode).await?;
                    let SaveOutcome::Written(held) = outcome else {
                        return Err(record_changed());
                    };
                    Some(held)
                }
            },
            None => None,
        };
        let saved = self.read(place, &mut tx).await?;
        let directive = if armed.is_some() {
            sqlx::query(
                "UPDATE gateway_boot_directives SET consumed_at = now()
                 WHERE guild_id = $1 AND shard_id = $2 AND consumed_at IS NULL",
            )
            .bind(&self.guild_id)
            .bind(self.shard_id)
            .execute(&mut *tx)
            .await?;
            BootDirective::ForceIdentify
        } else {
            BootDirective::None
        };
        mark_gateway_started(&mut tx).await?;
        tx.commit().await?;
        *row = loaded.map_or(Row::Next(None), Row::Held);
        Ok((saved, directive))
    }

    /// The limit, if what Discord sends again may be older than the record. An event
    /// that names anybody else may then be from before their erasure.
    pub async fn limits_replay_to(&self) -> Result<Option<ReplayLimit>, sqlx::Error> {
        let row = self.writer.lock().await;
        if !row.held().is_some_and(Held::replays) {
            return Ok(None);
        }
        let (on_record, music_owners): (Vec<String>, Vec<String>) = sqlx::query_as(
            "SELECT ARRAY(SELECT member_id FROM members WHERE guild_id = $1),
                    ARRAY(SELECT member_user_id FROM music_favorites WHERE guild_id = $1
                          UNION SELECT member_user_id FROM music_member_settings
                                WHERE guild_id = $1
                          UNION SELECT owner_user_id FROM music_playlists WHERE guild_id = $1
                          UNION SELECT requester_user_id FROM music_play_history
                                WHERE guild_id = $1 AND requester_user_id IS NOT NULL)",
        )
        .bind(&self.guild_id)
        .fetch_one(&self.pool)
        .await?;
        let erased_at: Vec<(String, i64)> = sqlx::query_as(
            "SELECT m.member_id, floor(extract(epoch FROM f.erased_at) * 1000)::bigint
             FROM members AS m
             JOIN steam_member_erasure_fences AS f
               ON f.guild_id = m.guild_id
              AND f.member_key = sha256(convert_to(m.guild_id || ':' || m.member_id, 'UTF8'))
             WHERE m.guild_id = $1",
        )
        .bind(&self.guild_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(Some(ReplayLimit {
            on_record: on_record.into_iter().collect(),
            music_owners: music_owners.into_iter().collect(),
            erased_at: erased_at.into_iter().collect(),
        }))
    }

    /// Arms the next boot of this key to IDENTIFY whatever the checkpoint's
    /// age. A pending directive is kept as it is; a consumed one is re-armed.
    /// Never deletes or rewrites the `gateway_sessions` row.
    pub async fn arm_force_identify(&self, reason: &str) -> Result<ArmOutcome, sqlx::Error> {
        let armed = sqlx::query(
            "INSERT INTO gateway_boot_directives (guild_id, shard_id, armed_at, reason)
             VALUES ($1, $2, now(), $3)
             ON CONFLICT (guild_id, shard_id) DO UPDATE SET
             armed_at = EXCLUDED.armed_at, reason = EXCLUDED.reason, consumed_at = NULL
             WHERE gateway_boot_directives.consumed_at IS NOT NULL",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(reason)
        .execute(&self.pool)
        .await?;
        Ok(if armed.rows_affected() == 1 {
            ArmOutcome::Armed
        } else {
            ArmOutcome::AlreadyArmed
        })
    }

    /// Read-only: the directive row for this key, armed or consumed.
    pub async fn force_identify_status(&self) -> Result<Option<ForceIdentifyStatus>, sqlx::Error> {
        let row: Option<(i64, String, Option<i64>)> = sqlx::query_as(
            "SELECT floor(extract(epoch FROM armed_at) * 1000)::bigint, reason,
                    floor(extract(epoch FROM consumed_at) * 1000)::bigint
             FROM gateway_boot_directives WHERE guild_id = $1 AND shard_id = $2",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(armed_at_ms, reason, consumed_at_ms)| ForceIdentifyStatus {
                armed_at_ms,
                reason,
                consumed_at_ms,
            },
        ))
    }

    /// The bot does not go on with the saved session, and its next save begins another one.
    /// The row stays until then. Without it, that save could not tell whether the record
    /// changed in between, and the bot before this one, which may still run, could not save
    /// any more. Only the address goes, so that no start tries to resume the session.
    pub async fn clear(&self) -> Result<(), sqlx::Error> {
        self.leave_session(false).await
    }

    /// Discord refused to resume the session, or ended it. If another bot saved it, that one
    /// may still run, and only its next start can get what it does not save. So the address
    /// stays then. It also stays if another bot resumed the session and has saved in it since.
    pub async fn session_ended(&self) -> Result<(), sqlx::Error> {
        self.leave_session(true).await
    }

    async fn leave_session(&self, by_discord: bool) -> Result<(), sqlx::Error> {
        let mut row = self.writer.lock().await;
        let mut tx = self.pool.begin().await?;
        let held = match &*row {
            Row::Unread => self
                .checkpoint(self.shard_id, &mut tx)
                .await?
                .map(|found| Held::read(self.shard_id, true, found, MismatchTrust::Gap)),
            Row::Held(held) => Some(held.clone()),
            Row::Next(_) => None,
        };
        let Some(held) = held else {
            mark_gateway_started(&mut tx).await?;
            tx.commit().await?;
            if let Row::Unread = *row {
                *row = Row::Next(None);
            }
            return Ok(());
        };
        // The new time shows a rollback import that a bot ran here.
        sqlx::query(
            "UPDATE gateway_sessions
             SET resume_url = CASE WHEN $5 AND (NOT $6 OR verified_checkpoint <> $7)
                                   THEN resume_url ELSE '' END,
                 updated_at = GREATEST(updated_at, statement_timestamp())
             WHERE guild_id = $1 AND shard_id % $3 = $2 AND session_id = $4",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(OLDER)
        .bind(held.session_id())
        .bind(by_discord)
        .bind(held.own())
        .bind(held.mark())
        .execute(&mut *tx)
        .await?;
        mark_gateway_started(&mut tx).await?;
        tx.commit().await?;
        *row = Row::Next(Some(held));
        Ok(())
    }

    /// Never advances the checkpoint ahead of effects. A crash before commit
    /// rolls both back; a crash after commit resumes beyond this dispatch.
    pub async fn commit_dispatch(
        &self,
        session: &GatewaySession,
        batch: FunnelBatch,
    ) -> Result<DispatchAction, sqlx::Error> {
        self.commit_dispatch_with_job(session, batch, None)
            .await
            .map(|(action, _)| action)
    }

    /// The captured pre-pipeline state becomes durable in the same transaction
    /// as the S3 facts and checkpoint. Restart recovery does not depend on cache.
    pub async fn commit_dispatch_with_job(
        &self,
        session: &GatewaySession,
        batch: FunnelBatch,
        job: Option<GatewayJob>,
    ) -> Result<(DispatchAction, Option<i64>), sqlx::Error> {
        self.commit_dispatch_with_capture(session, batch, job, None)
            .await
    }

    pub async fn commit_activity(
        &self,
        session: &GatewaySession,
        activity: Vec<crate::guild_dispatch_capture::ActivityRow>,
    ) -> Result<(), sqlx::Error> {
        self.commit_dispatch_with_capture(
            session,
            FunnelBatch::default(),
            None,
            Some(GatewayCapture {
                activity,
                ..Default::default()
            }),
        )
        .await
        .map(|_| ())
    }

    pub async fn commit_dispatch_with_capture(
        &self,
        session: &GatewaySession,
        batch: FunnelBatch,
        job: Option<GatewayJob>,
        capture: Option<GatewayCapture>,
    ) -> Result<(DispatchAction, Option<i64>), sqlx::Error> {
        self.commit_dispatch_with_captures(session, batch, job, capture, &[])
            .await
    }

    pub async fn commit_dispatch_with_captures(
        &self,
        session: &GatewaySession,
        batch: FunnelBatch,
        job: Option<GatewayJob>,
        capture: Option<GatewayCapture>,
        lifecycle: &[LifecycleCapture],
    ) -> Result<(DispatchAction, Option<i64>), sqlx::Error> {
        self.commit_dispatch_with_music_departure(session, batch, job, capture, lifecycle, None)
            .await
    }

    pub async fn commit_dispatch_with_music_departure(
        &self,
        session: &GatewaySession,
        mut batch: FunnelBatch,
        mut job: Option<GatewayJob>,
        mut capture: Option<GatewayCapture>,
        mut lifecycle: &[LifecycleCapture],
        music_departure: Option<MusicDeparture>,
    ) -> Result<(DispatchAction, Option<i64>), sqlx::Error> {
        // Only the batch writes a vote's answer. A direct row would lose it and
        // could keep the batched row out by taking its delivery key.
        let is_vote = crate::guild_dispatch_capture::is_activity;
        if capture.as_ref().is_some_and(|row| {
            is_vote(row.event_type) || row.extra.as_ref().is_some_and(|extra| extra.is_activity())
        }) || lifecycle.iter().any(|row| is_vote(row.event_type))
        {
            return Err(sqlx::Error::InvalidArgument(
                "gateway poll vote must use the activity batch; checkpoint unchanged".into(),
            ));
        }
        if job.is_none()
            && capture.is_none()
            && lifecycle.is_empty()
            && music_departure.is_none()
            && FunnelDispatch::compatible(&batch)
            && !two_bots::is_shared(&batch)
        {
            let outcomes = self
                .commit_funnel_group(vec![FunnelDispatch {
                    session: session.clone(),
                    batch,
                }])
                .await?;
            return outcomes
                .into_iter()
                .next()
                .map(|action| (action, None))
                .ok_or_else(|| {
                    sqlx::Error::Protocol("gateway checkpoint acknowledgement missing".into())
                });
        }
        let mut row = self.writer.lock().await;
        let sequence =
            i64::try_from(session.sequence).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        let mut tx = self.pool.begin().await?;
        if capture
            .as_ref()
            .is_some_and(|row| row.extra.is_some() || !row.activity.is_empty())
        {
            crate::privacy::lock_analytics_settings(&mut tx, &self.guild_id).await?;
        }
        let writes_event_store = capture.is_some() || !lifecycle.is_empty();
        let mut music_purge = if let Some(departure) = music_departure {
            if departure.guild.to_string() != self.guild_id {
                return Err(sqlx::Error::InvalidArgument(
                    "gateway music departure belongs to another guild".into(),
                ));
            }
            let prefix = if writes_event_store {
                "LOCK TABLE event_store, events, invite_snapshots IN ROW EXCLUSIVE MODE"
            } else {
                "LOCK TABLE events, invite_snapshots IN ROW EXCLUSIVE MODE"
            };
            sqlx::query(prefix).execute(&mut *tx).await?;
            DeparturePurge::prepare(&mut tx, departure.fence)
                .await?
                .map(|purge| (purge, departure.member))
        } else {
            None
        };
        self.lock_funnel_checkpoint(&mut tx, writes_event_store)
            .await?;
        let (slot, turn) = self.place_for(&row, &mut tx, session).await?;
        let (place, older) = (turn.place(self.shard_id), turn != Turn::Newest);
        let share = self.share(&mut tx, turn, session, &mut batch).await?;
        if older {
            if let Some(capture) = &mut capture {
                capture.activity.clear();
            }
        }
        if share == Share::Rest {
            job = job.filter(|job| job.payload.starts_with(INTERACTION));
            // Rows of other dispatches can wait in it.
            capture = capture.map(|capture| GatewayCapture {
                activity: capture.activity,
                ..Default::default()
            });
            lifecycle = &[];
            music_purge = None;
        }
        #[derive(sqlx::FromRow)]
        struct DispatchState {
            duplicate: bool,
            left_in: Option<i64>,
            session_id: Option<String>,
            seq: Option<i64>,
            suppressed_members: Vec<String>,
            presence_enabled: Option<bool>,
            activity_enabled: Option<bool>,
            voice_enabled: Option<bool>,
        }
        let leave = batch
            .events
            .iter()
            .find(|event| event.event_type == EventType::MemberLeave);
        let state: DispatchState = sqlx::query_as(
            "WITH checkpoint AS (
                SELECT prior.session_id, prior.seq,
                       COALESCE(prior.session_id = $3 AND prior.seq >= $4, false) AS duplicate
                FROM (SELECT 1) AS singleton
                LEFT JOIN gateway_sessions prior ON prior.guild_id = $1 AND prior.shard_id = $2
             )
             SELECT duplicate, checkpoint.session_id, checkpoint.seq,
                    (SELECT max(e.id) FROM events e JOIN members m USING (guild_id, member_id)
                     WHERE guild_id = $1 AND member_id = $5 AND e.event_type = 'member_leave'
                       AND m.left_at IS NOT NULL AND NOT m.is_bot
                       AND e.occurred_at >= to_timestamp($6::double precision / 1000)
                                            - $7 * interval '1 second') AS left_in,
                    CASE WHEN duplicate THEN '{}'::text[] ELSE ARRAY(
                        SELECT member_id FROM privacy_opt_outs WHERE guild_id = $1
                    ) END AS suppressed_members,
                    s.presence_enabled, s.activity_enabled, s.voice_enabled
             FROM checkpoint
             LEFT JOIN guild_analytics_settings s ON s.guild_id = $1 AND NOT duplicate",
        )
        .bind(&self.guild_id)
        .bind(place)
        .bind(&session.session_id)
        .bind(sequence)
        .bind(
            leave
                .and_then(|leave| leave.member_id)
                .map(|id| id.to_string()),
        )
        .bind(session.updated_at_ms)
        .bind(event_identity::REDELIVERY_WINDOW_SECONDS)
        .fetch_one(&mut *tx)
        .await?;
        if state.duplicate {
            tx.rollback().await?;
            return Ok((DispatchAction::Duplicate, None));
        }
        let trust = slot.trust();
        let cleared = if trust != Trust::Whole && !older {
            Some(clear_stay_proofs(&mut tx, &self.guild_id).await?)
        } else {
            None
        };
        let mut kept = self.stretch.lock().await;
        let mut stretch = match kept.take().filter(|_| trust == Trust::Whole) {
            Some(stretch) => stretch,
            None => Stretch {
                since: session.sequence,
                votes_since: session.sequence,
                after_event: sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM events")
                    .fetch_one(&mut *tx)
                    .await?,
            },
        };
        if batch.is_server_list {
            self.note_list(&mut tx, session).await?;
        }
        // The newest bot can have saved what happened to the member later.
        let known = match batch.events.iter().find(|event| is_membership(event)) {
            Some(event) if older => {
                self.known_membership(&mut tx, event, batch.left_stay_ms)
                    .await?
            }
            _ => None,
        };
        // A member who is back since is in another stay.
        let is_back = known.as_ref().is_some_and(|known| known.joined_later);
        let ended = match leave.filter(|_| !is_back) {
            Some(leave) => Some(end_stay(&mut tx, &self.guild_id, leave).await?),
            None => None,
        };
        if share == Share::Whole && state.left_in.is_some_and(|id| id > stretch.after_event) {
            // Joining again clears `left_at`, so this is the same leave. The first one ended
            // the proven stay, so only its goodbye is sent, and that needs `left_at` unchanged.
            // No join of a bot is stored, so all its leaves count.
            batch
                .events
                .retain(|event| event.event_type != EventType::MemberLeave);
        }
        if let Some((purge, member)) = music_purge {
            purge
                .apply(&mut tx, &self.guild_id, &member.to_string())
                .await?;
        }
        let suppressed: HashSet<String> = state.suppressed_members.into_iter().collect();
        let (presence_on, activity_on, voice_on) = match (
            state.presence_enabled,
            state.activity_enabled,
            state.voice_enabled,
        ) {
            (Some(presence), Some(activity), Some(voice)) => (presence, activity, voice),
            _ => (true, true, true),
        };
        let family_off = |event_type: &str| match category_of_event(event_type) {
            Some(AnalyticsCategory::Presence) => !presence_on,
            Some(AnalyticsCategory::Activity) => !activity_on,
            Some(AnalyticsCategory::Voice) => !voice_on,
            None => false,
        };
        if let Some(row) = capture
            .as_mut()
            .filter(|row| activity_on && !row.activity.is_empty())
        {
            let saved_sequence = state
                .seq
                .map(u64::try_from)
                .transpose()
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            crate::guild_dispatch_capture::insert_activity(
                &mut tx,
                &self.guild_id,
                std::mem::take(&mut row.activity),
                state.session_id.as_deref().zip(saved_sequence),
                &mut stretch.votes_since,
            )
            .await?;
        }
        if let Some(capture) = capture.filter(|row| {
            if row.extra.is_none() && row.event_type.is_empty() {
                return false;
            }
            if row.extra.as_ref().is_some_and(|extra| extra.is_voice()) {
                return voice_on;
            }
            row.event_type == CAPTURE_AUDIT
                || (activity_on
                    && row
                        .user_id
                        .as_ref()
                        .is_none_or(|id| !suppressed.contains(id)))
        }) {
            capture
                .insert(&mut tx, &self.guild_id, session, stretch.since, &suppressed)
                .await?;
        }
        if activity_on && !lifecycle.is_empty() {
            insert_lifecycle(&mut tx, &self.guild_id, session, lifecycle, stretch.since).await?;
        }
        self.settle_message_milestones(&mut tx, [&mut batch])
            .await?;
        for (guild_id, member_id) in batch.bots {
            if guild_id.to_string() != self.guild_id {
                return Err(sqlx::Error::InvalidArgument(
                    "gateway bot belongs to another guild".into(),
                ));
            }
            if suppressed.contains(&member_id.to_string()) {
                continue;
            }
            sqlx::query(
                "INSERT INTO members (guild_id, member_id, is_bot) VALUES ($1, $2, TRUE)
                 ON CONFLICT (guild_id, member_id) DO UPDATE SET is_bot = TRUE",
            )
            .bind(&self.guild_id)
            .bind(member_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        for snapshot in batch.snapshots {
            let guild_id = match &snapshot {
                SnapshotWrite::StoreAll(guild_id, _)
                | SnapshotWrite::DeleteMissing(guild_id, _) => *guild_id,
            };
            if guild_id.to_string() != self.guild_id {
                return Err(sqlx::Error::InvalidArgument(
                    "gateway snapshot belongs to another guild".into(),
                ));
            }
            match snapshot {
                SnapshotWrite::StoreAll(_, states) => {
                    for state in states {
                        let inviter = state
                            .inviter_id
                            .map(|id| id.to_string())
                            .filter(|id| !suppressed.contains(id.as_str()));
                        let saturated = two_bot_core::invites::saturate_invite_uses(state.uses);
                        if saturated != state.uses {
                            tracing::warn!(
                                guild_id = %self.guild_id,
                                code = %state.code,
                                "invite uses saturated at i32::MAX",
                            );
                        }
                        let uses = saturated as i32;
                        sqlx::query(
                            "INSERT INTO invite_snapshots (guild_id, code, uses, inviter_id, channel_id, updated_at)
                             VALUES ($1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000))
                             ON CONFLICT (guild_id, code) DO UPDATE SET uses = EXCLUDED.uses,
                             inviter_id = EXCLUDED.inviter_id, channel_id = EXCLUDED.channel_id, updated_at = EXCLUDED.updated_at",
                        ).bind(&self.guild_id).bind(state.code)
                            .bind(uses)
                            .bind(inviter)
                            .bind(state.channel_id.map(|id| id.to_string()))
                            .bind(session.updated_at_ms).execute(&mut *tx).await?;
                    }
                }
                SnapshotWrite::DeleteMissing(_, live) => {
                    sqlx::query(
                        "DELETE FROM invite_snapshots WHERE guild_id = $1 AND code <> ALL($2)",
                    )
                    .bind(&self.guild_id)
                    .bind(live.into_iter().collect::<Vec<_>>())
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        let mut events = batch.events;
        self.keep_one_row_per_half(&mut tx, session, &mut [&mut events])
            .await?;
        for event in events {
            if event.guild_id.to_string() != self.guild_id {
                return Err(sqlx::Error::InvalidArgument(
                    "gateway batch belongs to another guild".into(),
                ));
            }
            let mut metadata = event.metadata.as_ref().map(serde_json::Value::to_string);
            if event.event_type == EventType::MemberJoin {
                if let Some(inviter) = metadata
                    .as_deref()
                    .and_then(|blob| inviter_in_metadata(Some(blob)))
                {
                    if suppressed.contains(inviter.as_str()) {
                        metadata = scrubbed_member_join_metadata(metadata.as_deref(), &inviter);
                    }
                }
            }
            let write = FunnelWrite {
                guild_id: event.guild_id.to_string(),
                member_id: event.member_id.map(|id| id.to_string()),
                event_type: event.event_type.as_str().to_owned(),
                occurred_at: event.occurred_at.clone(),
                source: event.source.clone(),
                metadata,
            };
            if write
                .member_id
                .as_deref()
                .is_some_and(|member| suppressed.contains(member))
                || family_off(&write.event_type)
            {
                continue;
            }
            if insert_event(&mut tx, &event, &write).await?
                && batch.discord_join.as_ref().is_some_and(|(member, at)| {
                    event.event_type == EventType::MemberJoin
                        && event.member_id == Some(*member)
                        && event.occurred_at == *at
                        && !matches!(trust, Trust::Replay(_))
                })
            {
                // After the new time, because that unsets the column.
                sqlx::query(
                    "UPDATE members SET stay_proven = TRUE
                     WHERE guild_id = $1 AND member_id = $2",
                )
                .bind(&self.guild_id)
                .bind(&write.member_id)
                .execute(&mut *tx)
                .await?;
            }
        }
        if let Some(known) = known {
            self.keep_later_membership(&mut tx, &known).await?;
        }
        let job_id = if let Some(job) = job {
            // An archive holds no jobs. Restored in place, it takes the checkpoint
            // back, and Discord sends events again whose jobs are still there.
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO gateway_onboarding_jobs
                 (guild_id, shard_id, session_id, seq, occurred_at_ms, payload)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (guild_id, shard_id, session_id, seq) DO NOTHING RETURNING id",
            )
            .bind(&self.guild_id)
            .bind(self.shard_id)
            .bind(&session.session_id)
            .bind(sequence)
            .bind(job.occurred_at_ms)
            .bind(with_proof(&mut tx, &self.guild_id, job.payload, ended).await?)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        for touch in batch.activity {
            if touch.guild_id.to_string() != self.guild_id {
                return Err(sqlx::Error::InvalidArgument(
                    "gateway activity belongs to another guild".into(),
                ));
            }
            if suppressed.contains(touch.member_id.to_string().as_str()) {
                continue;
            }
            let touch_off = match touch.family {
                AnalyticsCategory::Presence => !presence_on,
                AnalyticsCategory::Activity => !activity_on,
                AnalyticsCategory::Voice => !voice_on,
            };
            if touch_off {
                continue;
            }
            sqlx::query(
                "INSERT INTO members (guild_id, member_id, last_active_at) VALUES ($1, $2, $3::timestamptz)
                 ON CONFLICT (guild_id, member_id) DO UPDATE SET last_active_at = EXCLUDED.last_active_at
                 WHERE members.last_active_at IS NULL OR members.last_active_at < EXCLUDED.last_active_at",
            ).bind(&self.guild_id).bind(touch.member_id.to_string()).bind(&touch.at).execute(&mut *tx).await?;
        }
        for snapshot in batch.invite_snapshots {
            if snapshot.guild_id.to_string() != self.guild_id {
                return Err(sqlx::Error::InvalidArgument(
                    "gateway invite snapshot belongs to another guild".into(),
                ));
            }
            let mut live_codes = Vec::with_capacity(snapshot.states.len());
            for state in snapshot.states {
                let saturated = two_bot_core::invites::saturate_invite_uses(state.uses);
                if saturated != state.uses {
                    tracing::warn!(
                        guild_id = %self.guild_id,
                        code = %state.code,
                        "invite uses saturated at i32::MAX",
                    );
                }
                let uses = saturated as i32;
                let inviter = state
                    .inviter_id
                    .map(|id| id.to_string())
                    .filter(|id| !suppressed.contains(id.as_str()));
                sqlx::query(
                    "INSERT INTO invite_snapshots (guild_id, code, uses, inviter_id, channel_id, updated_at)
                     VALUES ($1, $2, $3, $4, $5, $6::timestamptz)
                     ON CONFLICT (guild_id, code) DO UPDATE SET
                     uses = EXCLUDED.uses, inviter_id = EXCLUDED.inviter_id,
                     channel_id = EXCLUDED.channel_id, updated_at = EXCLUDED.updated_at",
                )
                .bind(&self.guild_id)
                .bind(&state.code)
                .bind(uses)
                .bind(inviter)
                .bind(state.channel_id.map(|id| id.to_string()))
                .bind(&snapshot.observed_at)
                .execute(&mut *tx)
                .await?;
                live_codes.push(state.code);
            }
            if snapshot.replace_all {
                sqlx::query(
                    "DELETE FROM invite_snapshots WHERE guild_id = $1 AND NOT (code = ANY($2))",
                )
                .bind(&self.guild_id)
                .bind(&live_codes)
                .execute(&mut *tx)
                .await?;
            }
        }
        let save = CheckedSave::from_slot(&slot, cleared.as_ref(), &session.session_id, sequence);
        let mode = SaveMode::FullCommit {
            resume_url: self.resume_policy.normalize(&session.resume_url),
            updated_at_ms: session.updated_at_ms,
        };
        let SaveOutcome::Written(next) = save.apply(&mut tx, &self.guild_id, mode).await? else {
            tx.rollback().await?;
            return Err(record_changed());
        };
        mark_gateway_started(&mut tx).await?;
        tx.commit().await?;
        *row = Row::Held(next);
        *kept = Some(stretch);
        Ok((DispatchAction::Apply, job_id))
    }

    /// A single shard owner calls this once at boot, never while its workers run.
    /// Running rows survived a process interruption; retry at most three times.
    /// A message that was on its way may have arrived, so it is closed instead,
    /// and a welcome counts as sent for the rest of that stay.
    pub async fn recover_onboarding_jobs(&self) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        // Before the queue, in the order a deletion takes them.
        sqlx::query("LOCK TABLE events, privacy_opt_outs IN ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        let uncertain: Vec<(i64, String, i64)> = sqlx::query_as(
            "SELECT id, payload, occurred_at_ms
             FROM gateway_onboarding_jobs
             WHERE guild_id = $1 AND shard_id = $2 AND state = 'running'
               AND starts_with(payload, $3 || '\"Welcome\":')",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(SENDING)
        .fetch_all(&mut *tx)
        .await?;
        for (job_id, payload, occurred_at_ms) in uncertain {
            let Some(welcome) = MarkedWelcome::parse(&payload, occurred_at_ms) else {
                tracing::warn!(
                    job_id,
                    "marked welcome payload unreadable; no receipt recorded"
                );
                continue;
            };
            let known =
                queued_member(&mut *tx, job_id, &self.guild_id, welcome.member_id()).await?;
            if let Some(receipt) = welcome.receipt_for(known.stay_record()) {
                record_unconfirmed(&mut tx, &self.guild_id, receipt).await?;
            }
        }
        let recovered: Vec<(i64, String)> = sqlx::query_as(
            "UPDATE gateway_onboarding_jobs SET
             state = CASE WHEN starts_with(payload, $3) THEN 'interrupted'
                 WHEN attempts >= 3 THEN 'failed' ELSE 'pending' END,
             payload = CASE WHEN NOT starts_with(payload, $3) THEN payload END
             WHERE guild_id = $1 AND shard_id = $2 AND state = 'running'
             RETURNING id, state",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(SENDING)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        for (job_id, state) in recovered {
            if state == "interrupted" {
                tracing::warn!(job_id, "onboarding message outcome unknown; not sent again");
            }
        }
        let failed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM gateway_onboarding_jobs
             WHERE guild_id = $1 AND shard_id = $2 AND state = 'failed')",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .fetch_one(&self.pool)
        .await?;
        if failed {
            return Err(sqlx::Error::InvalidArgument(
                "onboarding delivery attempt limit reached; recovery requires corrected cause"
                    .into(),
            ));
        }
        Ok(())
    }

    pub async fn claim_onboarding_job(&self) -> Result<Option<ClaimedGatewayJob>, sqlx::Error> {
        self.claim_onboarding(false).await
    }

    /// Like [`Self::claim_onboarding_job`], but leaves welcomes and goodbyes.
    pub async fn claim_onboarding_interaction(
        &self,
    ) -> Result<Option<ClaimedGatewayJob>, sqlx::Error> {
        self.claim_onboarding(true).await
    }

    async fn claim_onboarding(
        &self,
        interactions_only: bool,
    ) -> Result<Option<ClaimedGatewayJob>, sqlx::Error> {
        // Two bots that run at once leave each other's clicks alone, and the newest one
        // takes everything else.
        let own = {
            let row = self.writer.lock().await;
            row.held()
                .filter(|held| held.place() != self.shard_id)
                .map(|held| held.session_id().to_owned())
        };
        let row: Option<(i64, String, i64)> = sqlx::query_as(
            "UPDATE gateway_onboarding_jobs SET state = 'running', attempts = attempts + 1
             WHERE id = (SELECT id FROM gateway_onboarding_jobs AS job
                 WHERE guild_id = $1 AND shard_id = $2 AND state = 'pending' AND attempts < 3
                 AND (NOT $3 OR starts_with(payload, $4))
                 AND CASE WHEN $5::text IS NOT NULL THEN session_id = $5
                     ELSE NOT (starts_with(payload, $4) AND EXISTS (
                         SELECT FROM gateway_sessions AS older
                         WHERE older.guild_id = $1 AND older.shard_id > $2
                           AND older.shard_id % $6 = $2 AND older.session_id = job.session_id)) END
                 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED)
             RETURNING id, payload, occurred_at_ms",
        )
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(interactions_only)
        .bind(INTERACTION)
        .bind(own)
        .bind(OLDER)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id, payload, occurred_at_ms)| ClaimedGatewayJob {
            id,
            payload,
            occurred_at_ms,
        }))
    }

    /// Give back a job whose message was put off before it could leave. That
    /// attempt does not count. A marked job keeps its claim.
    pub async fn release_onboarding_job(&self, id: i64) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE gateway_onboarding_jobs SET state = 'pending', attempts = attempts - 1
             WHERE id = $1 AND state = 'running' AND NOT starts_with(payload, $2)",
        )
        .bind(id)
        .bind(SENDING)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Retain only a delivery receipt on terminal outcomes. In particular, a
    /// token-free interrupted-interaction receipt is not a successful reply.
    /// A row that is gone was erased with its member and needs no receipt.
    pub async fn finish_onboarding_job(
        &self,
        id: i64,
        interrupted: bool,
    ) -> Result<(), sqlx::Error> {
        let result = sqlx::query(
            "UPDATE gateway_onboarding_jobs SET state = $4, payload = NULL
             WHERE id = $1 AND guild_id = $2 AND shard_id = $3 AND state = 'running'",
        )
        .bind(id)
        .bind(&self.guild_id)
        .bind(self.shard_id)
        .bind(if interrupted {
            "interrupted"
        } else {
            "completed"
        })
        .execute(&self.pool)
        .await?;
        let kept = result.rows_affected() == 0
            && sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM gateway_onboarding_jobs WHERE id = $1)",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        if kept {
            return Err(sqlx::Error::InvalidArgument(
                "onboarding delivery receipt missing".into(),
            ));
        }
        Ok(())
    }

    pub async fn invite_snapshots(&self) -> Result<Vec<two_bot_core::InviteState>, sqlx::Error> {
        let rows: Vec<(String, i32, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT code, uses, inviter_id, channel_id FROM invite_snapshots WHERE guild_id = $1",
        )
        .bind(&self.guild_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(code, uses, inviter_id, channel_id)| {
                Ok(two_bot_core::InviteState {
                    code,
                    uses: u64::try_from(uses).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
                    inviter_id: inviter_id
                        .map(|id| id.parse())
                        .transpose()
                        .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
                    channel_id: channel_id
                        .map(|id| id.parse())
                        .transpose()
                        .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
                    max_uses: 0,
                    temporary: false,
                })
            })
            .collect()
    }

    /// Whether this store's last committed checkpoint sits in the newest bot's slot.
    pub async fn saved_as_newest(&self) -> bool {
        self.writer
            .lock()
            .await
            .held()
            .is_some_and(|held| held.place() == self.shard_id)
    }

    /// The room of each member whose last saved voice row is a start. After a restart the
    /// cache is empty, and the frames Discord held back name only the new room. It can be an
    /// old room. The process before can have had a list with the member elsewhere, and no row
    /// says so.
    ///
    /// Also the last rows that were saved with the checkpoint of this start. `community_facts`
    /// can be ahead of it, so the last of those that has its row in `events` counts. There are
    /// none if the checkpoint changed since, because then a later event can be stored already.
    ///
    /// A start can do without this, so it gives up after `within`. The gateway has one
    /// connection. A read that was given up could hold it past the first checkpoint, so
    /// that connection is dropped and the pool opens another.
    pub async fn open_voice_rooms(
        &self,
        within: std::time::Duration,
    ) -> Result<SavedRooms, sqlx::Error> {
        let deadline = tokio::time::Instant::now() + within;
        let checkpoint = {
            let row = self.writer.lock().await;
            row.held()
                .filter(|held| !held.replays())
                .and_then(|held| held.mark().map(str::to_owned))
        };
        let mut connection = tokio::time::timeout_at(deadline, self.pool.acquire())
            .await
            .map_err(|_| sqlx::Error::PoolTimedOut)??;
        let read = async {
            let rooms: Vec<(String, String)> = sqlx::query_as(
                "SELECT member_id, substr(source, 9) FROM (
               SELECT DISTINCT ON (member_id) member_id, source, event_type FROM events
               WHERE guild_id = $1 AND member_id IS NOT NULL
                 AND event_type IN ('voice_session_start', 'voice_session_end')
                 AND occurred_at > now() - interval '24 hours'
               ORDER BY member_id, occurred_at DESC, id DESC) last
             WHERE event_type = 'voice_session_start' AND source LIKE 'channel:%'",
            )
            .bind(&self.guild_id)
            .fetch_all(&mut *connection)
            .await?;
            let rows: Option<(i64, i64)> = sqlx::query_as(
                "WITH recent AS MATERIALIZED (
                   SELECT id, concat_ws(':', guild_id, actor_id, CASE event_type
                     WHEN 'voice_session_started' THEN 'voice_session_start'
                     ELSE 'voice_session_end' END, occurred_at, source) AS in_events
                   FROM community_facts
                   WHERE guild_id = $1
                     AND event_type IN ('voice_session_started', 'voice_session_ended')
                     AND occurred_at > to_char((now() - interval '24 hours') AT TIME ZONE 'UTC',
                                               'YYYY-MM-DD\"T\"HH24:MI:SS'))
                 SELECT coalesce((SELECT max(id) FROM events), 0), coalesce((
                   SELECT max(id) FROM recent WHERE EXISTS (
                     SELECT FROM events WHERE idempotency_key = in_events)), 0)
                 FROM gateway_sessions
                 WHERE guild_id = $1 AND shard_id = $2 AND verified_checkpoint = $3",
            )
            .bind(&self.guild_id)
            .bind(self.shard_id)
            .bind(checkpoint)
            .fetch_optional(&mut *connection)
            .await?;
            Ok::<_, sqlx::Error>((rooms, rows))
        };
        let Ok(read) = tokio::time::timeout_at(deadline, read).await else {
            drop(connection.detach());
            return Err(sqlx::Error::Io(std::io::ErrorKind::TimedOut.into()));
        };
        let (rooms, rows) = read?;
        let rooms = rooms.into_iter();
        Ok(SavedRooms {
            rooms: rooms
                .filter_map(|(member, room)| Some((member.parse().ok()?, room.parse().ok()?)))
                .collect(),
            rows: rows.map_or_else(LastRows::default, |(events, community_facts)| LastRows {
                events,
                community_facts,
            }),
        })
    }

    /// An ID is given before its row can be read. So a smaller one is from a frame that some
    /// process had by now, even if its commit is still to come.
    pub async fn last_rows(&self) -> Result<LastRows, sqlx::Error> {
        let (events, community_facts) = sqlx::query_as(
            "SELECT coalesce((SELECT max(id) FROM events), 0),
                    coalesce((SELECT max(id) FROM community_facts), 0)",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(LastRows {
            events,
            community_facts,
        })
    }

    /// The only durable read models the S3 funnel needs on a cold resume.
    /// Repeatable events and open voice durations are deliberately not restored.
    pub async fn milestones(&self) -> Result<Vec<FunnelEvent>, sqlx::Error> {
        let rows: Vec<MilestoneRow> = sqlx::query_as(
            "SELECT event_type, member_id, occurred_at, source, metadata FROM events
             WHERE guild_id = $1 AND member_id IS NOT NULL AND event_type IN
             ('first_message', 'second_message', 'third_message', 'first_voice_session')",
        )
        .bind(&self.guild_id)
        .fetch_all(&self.pool)
        .await?;
        let guild_id = self.guild_id.parse().map_err(decode_error)?;
        rows.into_iter()
            .map(|row| milestone_event(guild_id, row))
            .collect()
    }
}

/// Insert an event, with its projection and journal entry. False if it has a row.
async fn insert_event(
    tx: &mut Transaction<'_, Postgres>,
    event: &FunnelEvent,
    write: &FunnelWrite,
) -> Result<bool, sqlx::Error> {
    let inserted: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
         VALUES ($1, $2, $3, $4::timestamptz, $5, $6, $7)
         ON CONFLICT (idempotency_key) DO NOTHING RETURNING id",
    ).bind(&write.event_type).bind(&write.member_id).bind(&write.guild_id)
        .bind(&write.occurred_at).bind(&write.source).bind(&write.metadata)
        .bind(idempotency_key(event)).fetch_optional(&mut **tx).await?;
    if let Some((event_row_id,)) = inserted {
        project_event(tx, write).await?;
        let entry = two_bot_store::journal::JournalEntry {
            table_name: "events".to_owned(),
            row_identity: event_row_id.to_string(),
            op: two_bot_store::journal::JournalOp::Insert,
            pre_image: None,
        };
        sqlx::query("SAVEPOINT gateway_journal")
            .execute(&mut **tx)
            .await?;
        match two_bot_store::journal::record_in(tx, &entry).await {
            Ok(_) => {
                sqlx::query("RELEASE SAVEPOINT gateway_journal")
                    .execute(&mut **tx)
                    .await?;
            }
            Err(journal_error) => {
                sqlx::query("ROLLBACK TO SAVEPOINT gateway_journal")
                    .execute(&mut **tx)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT gateway_journal")
                    .execute(&mut **tx)
                    .await?;
                tracing::warn!(
                    table = "events",
                    row_identity = %entry.row_identity,
                    error = %journal_error,
                    "rollback_journal record failed; primary gateway batch write kept",
                );
            }
        }
    }
    Ok(inserted.is_some())
}

/// Type, member, time, source and metadata of a stored milestone.
type MilestoneRow = (String, String, time::OffsetDateTime, String, Option<String>);

fn milestone_event(
    guild_id: Snowflake,
    (kind, member, at, source, metadata): MilestoneRow,
) -> Result<FunnelEvent, sqlx::Error> {
    Ok(FunnelEvent {
        guild_id,
        member_id: Some(member.parse().map_err(decode_error)?),
        event_type: serde_json::from_value(serde_json::Value::String(kind))
            .map_err(decode_error)?,
        occurred_at: format_iso_millis((at.unix_timestamp_nanos() / 1_000_000) as i64),
        source,
        metadata: metadata
            .map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(decode_error)?,
        dedupe_token: None,
    })
}

fn decode_error(error: impl std::error::Error + Send + Sync + 'static) -> sqlx::Error {
    sqlx::Error::Decode(Box::new(error))
}
